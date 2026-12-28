//! Multi-vCPU WHP execution loop. All vCPUs share `Mutex<Board>` directly so
//! secondary processors handle PIO, MMIO, virtqueue kicks, and APIC EOIs
//! without interrupting CPU 0.
use crate::{
    CursorUpdate, DisplayState, Exit, Input, devices::Board, gpu::Rect, lock, machine::Machine,
    mmio, pci::Pci, question::NoPicture, topology,
};
use anyhow::{Context, Result, bail, ensure};
use std::{
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::Receiver,
    },
    thread,
    time::{Duration, Instant},
};
use whp::{
    ExitReason, Processor, Register64 as R, Register128, RegisterName, RegisterValue,
    abi::{WHV_VP_EXIT_CONTEXT, WHV_X64_IO_PORT_ACCESS_CONTEXT, WHvTranslateGvaFlagValidateWrite},
    get_registers,
};

/// When the next frame may be shown. Deadlines follow each other at a fixed
/// distance, so frames that arrive slightly unevenly do not add up to a delay
/// that would lose one of them.
struct Pace(Instant);
impl Pace {
    const EARLY: Duration = Duration::from_millis(2);

    fn due(&self, now: Instant) -> bool {
        now + Self::EARLY >= self.0
    }

    fn shown(&mut self, now: Instant, interval: Duration) {
        // Start again after a pause, or after a frame that could not wait.
        let on_time = self.due(now) && now < self.0 + interval;
        self.0 = if on_time { self.0 } else { now } + interval;
    }
}

// Wake the other threads even on early return or unwind.
struct Signal<'a>(&'a AtomicBool);
impl Drop for Signal<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

#[allow(clippy::too_many_arguments)]
pub fn run(
    m: &Machine,
    board: Board,
    input: &Receiver<Input>,
    display: &DisplayState,
    present: &mut impl FnMut(u32, u32, Option<Rect>, &mut Vec<u8>),
    present_cursor: &mut impl FnMut(CursorUpdate),
    ready: &mut impl FnMut(),
) -> Result<(Exit, Board)> {
    let board = Mutex::new(board);
    let partition = m.partition.as_ref();
    let cpus = m.cpus;
    let stop = &AtomicBool::new(false);
    let joined = &AtomicBool::new(false);
    let result = thread::scope(|timers| {
        // Tick devices even while WHP is waiting in HLT. Repeat cancellation
        // until each worker has left WHP, covering a stop racing with run().
        thread::Builder::new()
            .name("bluevm-tick".into())
            .spawn_scoped(timers, || {
                while !joined.load(Ordering::Acquire) {
                    thread::sleep(Duration::from_millis(1));
                    let count = if stop.load(Ordering::Acquire) {
                        cpus
                    } else {
                        1
                    };
                    for id in 0..count {
                        let _ = partition.vp(id).cancel_run();
                    }
                }
            })?;
        let _joined = Signal(joined);
        thread::scope(|scope| {
            let mut workers = Vec::new();
            let stopping = Signal(stop);
            for id in 1..cpus {
                let board_ref = &board;
                let worker = thread::Builder::new()
                    .name(format!("bluevm-cpu-{id}"))
                    .spawn_scoped(scope, move || {
                        let _exited = Signal(stop);
                        let res = secondary(m, id, board_ref, stop)
                            .with_context(|| format!("vCPU {id} failed"));
                        let _ = partition.vp(0).cancel_run();
                        res
                    })
                    .with_context(|| format!("start vCPU {id} of {cpus}"))?;
                workers.push(worker);
            }
            ready();
            let result = primary(m, &board, input, display, present, present_cursor, stop);
            drop(stopping);
            for worker in workers {
                worker
                    .join()
                    .map_err(|_| anyhow::anyhow!("secondary vCPU panicked"))??;
            }
            result.context("vCPU 0 failed")
        })
    });
    let mut board = board.into_inner().expect("board mutex poisoned");
    let mut exit = result?;
    if matches!(exit, Exit::Suspended | Exit::Snapshot | Exit::Trim) {
        // Another vCPU can still have powered off or reset the machine.
        exit = board.exit.take().unwrap_or(exit);
    }
    Ok((exit, board))
}

fn secondary(m: &Machine, id: u32, board: &Mutex<Board>, stop: &AtomicBool) -> Result<()> {
    // WHP holds APs in startup suspend until Linux sends INIT/SIPI.
    let vp = m.partition.vp(id);
    let mut runner = vp.runner();
    while !stop.load(Ordering::Acquire) {
        wake(&vp, m)?;
        let exit = runner.run()?;
        if emulate(&vp, m, board, exit, stop)? {
            stop.store(true, Ordering::Release);
            let _ = m.partition.vp(0).cancel_run();
            break;
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn primary(
    m: &Machine,
    board: &Mutex<Board>,
    rx: &Receiver<Input>,
    display: &DisplayState,
    present: &mut impl FnMut(u32, u32, Option<Rect>, &mut Vec<u8>),
    present_cursor: &mut impl FnMut(CursorUpdate),
    stop: &AtomicBool,
) -> Result<Exit> {
    let vp = m.partition.vp(0);
    let mut runner = vp.runner();
    let mut pace = Pace(Instant::now());
    let mut frame = Vec::new();
    let mut visible = false;
    let mut requested = false;
    // Since when the guest has had no picture.
    let mut dark = None;
    // An earlier run may have stopped while waiting for an interrupt window.
    vp.set_register(R::DeliverabilityNotifications, 0)?;
    while !stop.load(Ordering::Acquire) {
        let active = display.visible.load(Ordering::Relaxed);
        let now = Instant::now();
        let mut pending_frame: Option<(u32, u32, Option<Rect>)> = None;
        let mut pending_cursor: Option<CursorUpdate> = None;
        // Where that frame is, unless it comes from the virtio display.
        let mut picture = None;
        let pending_pic_irq: Option<u8>;
        {
            let mut b = board.lock().unwrap();
            for input in rx.try_iter().take(64) {
                b.input(input);
            }
            if let Some(exit) = b.exit {
                return Ok(exit);
            }
            let tablet_ready = b.pci.tablet.ready();
            if display.tablet_ready.load(Ordering::Relaxed) != tablet_ready {
                display.tablet_ready.store(tablet_ready, Ordering::Release);
            }
            let gpu_active = b.pci.gpu.as_ref().is_some_and(|g| g.activated());
            if display.gpu_ready.load(Ordering::Relaxed) != gpu_active {
                display.gpu_ready.store(gpu_active, Ordering::Release);
            }
            let clip_active = b.pci.serial.ready();
            if display.clipboard_ready.load(Ordering::Relaxed) != clip_active {
                display
                    .clipboard_ready
                    .store(clip_active, Ordering::Release);
            }
            if let Some(report) = b.pci.serial.take_reclaim() {
                *display.reclaim.lock().unwrap() = report;
            }
            if let Some(report) = b.memory_report.take() {
                *lock(&display.memory) = report;
            }
            b.pci.sync_clipboard(active);
            pending_pic_irq = b.poll(&m.ram);

            if let Some(gpu) = b.pci.gpu.as_mut()
                && gpu.activated()
            {
                let interval = if active {
                    Duration::from_nanos(1_000_000_000 / 60)
                } else {
                    Duration::from_secs(1)
                };
                if gpu.is_dirty()
                    && (gpu.size_changed() || (active && !visible) || pace.due(now))
                    && let Some((w, h, changed)) = gpu.take_frame(&mut frame)
                {
                    pace.shown(now, interval);
                    pending_frame = Some((w, h, Some(changed)));
                }
                pending_cursor = gpu.take_cursor();
                if dark.take().is_some() {
                    *lock(&display.no_picture) = NoPicture::Fine;
                }
            } else {
                let interval = if active {
                    Duration::from_nanos(1_000_000_000 / 30)
                } else {
                    Duration::from_secs(1)
                };
                if (active && !visible) || pace.due(now) {
                    pace.shown(now, interval);
                    if b.pci.gpu.is_some() && b.pci.video.is_none() {
                        let since = *dark.get_or_insert(now);
                        *lock(&display.no_picture) = b.line.explain(since, now);
                    }
                    let mode = m.ram.display;
                    picture = match &b.pci.video {
                        Some(video) => video.picture(),
                        None => Some(mode.picture()),
                    };
                    let size = picture.map_or((mode.width, mode.height), |p| (p.width, p.height));
                    pending_frame = Some((size.0 as u32, size.1 as u32, None));
                }
            }
        }
        visible = active;

        if let Some((w, h, changed)) = pending_frame {
            if let Some(picture) = picture {
                m.ram.frame(picture, &mut frame);
            } else if changed.is_none() {
                blank(&mut frame, w as usize * h as usize);
            }
            tracing::trace!(visible = active, width = w, height = h, "presenting frame");
            present(w, h, changed, &mut frame);
        }
        if let Some(cursor) = pending_cursor {
            present_cursor(cursor);
        }

        if let Some(irq) = pending_pic_irq
            && !requested
        {
            let (flags, state, pending, event) = get_registers!(
                vp,
                [
                    R::Rflags,
                    R::InterruptState,
                    R::PendingInterruption,
                    Register128::PendingEvent
                ]
            )?;
            if flags & 512 != 0 && state & 1 == 0 && pending & 1 == 0 && event & 1 == 0 {
                let vector = board.lock().unwrap().ack(irq);
                // WHP local APIC mode takes legacy PIC vectors as ExtInt (type 5).
                let ev = 1 | (5 << 1) | (u128::from(vector) << 8);
                vp.set_registers(
                    &[
                        Register128::PendingEvent.as_abi(),
                        R::InternalActivityState.as_abi(),
                    ],
                    &[ev.as_abi(), 0u64.as_abi()],
                )?;
            } else {
                vp.set_register(R::DeliverabilityNotifications, 2)?;
                requested = true;
            }
        }

        wake(&vp, m)?;
        let exit = runner.run()?;
        match exit.reason {
            ExitReason::InterruptWindow(_) => {
                vp.set_register(R::DeliverabilityNotifications, 0)?;
                requested = false;
            }
            _ => {
                if emulate(&vp, m, board, exit, stop)? {
                    return Ok(board.lock().unwrap().exit.unwrap_or(Exit::Off));
                }
            }
        }
    }
    Ok(board.lock().unwrap().exit.unwrap_or(Exit::Off))
}

/// A black picture. This is not part of the generic function that needs it,
/// because the debug runner would compile it without optimization and then take
/// longer for a picture than there is until the next one.
fn blank(frame: &mut Vec<u8>, pixels: usize) {
    frame.clear();
    frame.extend(std::iter::repeat_n([0, 0, 0, 255], pixels).flatten());
}

/// End the sleep of a vCPU that has an interrupt pending. The hypervisor does
/// so by itself, but not for a Hyper-V timer that expires while the vCPU is not
/// running, such as between two calls of `run`. Windows would then stand still
/// until the next input.
fn wake(vp: &Processor<'_>, m: &Machine) -> Result<()> {
    /// `HLT`, which only ends if interrupts are on.
    const HALTED: u64 = 1 << 1;
    /// Windows read the register `HV_X64_MSR_GUEST_IDLE`.
    const IDLE: u64 = 1 << 2;
    const INTERRUPTS_ON: u64 = 1 << 9;
    if !matches!(m.platform, topology::Platform::HyperV(_)) {
        return Ok(());
    }
    let (activity, flags) = get_registers!(vp, [R::InternalActivityState, R::Rflags])?;
    if activity & IDLE != 0 || activity & HALTED != 0 && flags & INTERRUPTS_ON != 0 {
        let apic = vp.get_apic()?;
        let word = |at: usize| u32::from_le_bytes(apic[at..at + 4].try_into().unwrap());
        // Requested interrupts, 32 in each part. The upper half of a vector is
        // its priority, and it must exceed that of the current task.
        let highest = (0..8u32)
            .rev()
            .find_map(|i| match word(0x200 + i as usize * 16) {
                0 => None,
                bits => Some(i * 32 + bits.ilog2()),
            });
        if highest.is_some_and(|vector| vector >> 4 > word(0x80) >> 4 & 0xf) {
            vp.set_register(R::InternalActivityState, activity & !(HALTED | IDLE))?;
        }
    }
    Ok(())
}

/// `rep insb`, with which UEFI firmware reads its configuration. Handles one
/// page and leaves the rest to the next exit.
fn read_string(
    vp: &Processor<'_>,
    m: &Machine,
    board: &Mutex<Board>,
    context: &WHV_VP_EXIT_CONTEXT,
    io: &WHV_X64_IO_PORT_ACCESS_CONTEXT,
    next: u64,
) -> Result<()> {
    let a = io.AccessInfo;
    let long_mode = context.ExecutionState.EferLma() && context.Cs.Attributes & (1 << 13) != 0;
    let backwards = context.Rflags & (1 << 10) != 0;
    let gva = io.Rdi;
    let count = if a.RepPrefix() { io.Rcx } else { 1 };
    let mut buffer = [0; 4096];
    let len = count.min(4096 - gva % 4096);
    let data = &mut buffer[..len as usize];
    ensure!(
        a.AccessSize() == 1
            && !a.IsWrite()
            && long_mode
            && !backwards
            && board.lock().unwrap().read_string(io.PortNumber, data),
        "unsupported I/O instruction on {:#x}",
        io.PortNumber
    );
    if len > 0 {
        let gpa = vp
            .translate_gva(gva, WHvTranslateGvaFlagValidateWrite)?
            .map_err(|code| anyhow::anyhow!("no memory at {gva:#x}: {code:?}"))?;
        m.ram.put(gpa, data)?;
    }
    vp.set_register(R::Rdi, gva + len)?;
    if a.RepPrefix() {
        vp.set_register(R::Rcx, count - len)?;
    }
    if len == count {
        vp.set_register(R::Rip, next)?;
    }
    Ok(())
}

fn emulate(
    vp: &Processor<'_>,
    m: &Machine,
    board: &Mutex<Board>,
    exit: whp::Exit<'_>,
    stop: &AtomicBool,
) -> Result<bool> {
    let context = exit.vp_context;
    let next = context.Rip.wrapping_add(context.InstructionLength().into());
    match exit.reason {
        ExitReason::IoPortAccess(io) => {
            let a = io.AccessInfo;
            if a.StringOp() {
                read_string(vp, m, board, context, io, next)?;
                return Ok(false);
            }
            ensure!(
                matches!(a.AccessSize(), 1 | 2 | 4),
                "unsupported I/O instruction on {:#x}",
                io.PortNumber
            );
            let mask = (1u64 << (8 * a.AccessSize())) - 1;
            let write = a.IsWrite().then_some((io.Rax & mask) as u32);
            let (val, exiting) = {
                let mut b = board.lock().unwrap();
                let val = b.io(&m.ram, io.PortNumber, a.AccessSize(), write)?;
                if a.IsWrite()
                    && Pci::is_config(io.PortNumber)
                    && let Some(mappings) = b.mappings()
                {
                    m.remap(mappings)?;
                }
                (val, b.exit.is_some())
            };
            if !a.IsWrite() {
                let high = if a.AccessSize() == 4 {
                    0
                } else {
                    io.Rax & !mask
                };
                vp.set_register(R::Rax, high | (u64::from(val) & mask))?;
            }
            vp.set_register(R::Rip, next)?;
            if exiting {
                stop.store(true, Ordering::Release);
                return Ok(true);
            }
        }
        ExitReason::MemoryAccess(mem) => {
            mmio::emulate(vp, &m.ram, context, mem, |gpa, data, write| {
                let mut board = board.lock().unwrap();
                board.mmio(&m.ram, gpa, data, write)?;
                match board.mappings() {
                    Some(mappings) if write => m.remap(mappings),
                    _ => Ok(()),
                }
            })?;
            if board.lock().unwrap().exit.is_some() {
                stop.store(true, Ordering::Release);
                return Ok(true);
            }
        }
        ExitReason::ApicEoi(eoi) => {
            // WHP has already advanced RIP past the APIC EOI write.
            board.lock().unwrap().eoi(eoi.InterruptVector);
        }
        ExitReason::Cpuid(info) => topology::emulate(vp, m.cpus, m.platform, info, next)?,
        ExitReason::MsrAccess(info) => topology::emulate_msr(vp, info, next)?,
        ExitReason::Canceled | ExitReason::Halt => (),
        other => bail!("guest stopped at {:#x}: {other:?}", context.Rip),
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// When each drawn frame reaches the console, in milliseconds. The vCPU
    /// looks once per millisecond, and a newer frame replaces an older one.
    fn show(drawn: &[f64]) -> Vec<(usize, f64)> {
        let start = Instant::now() + Duration::from_secs(1);
        let at = |ms: f64| start + Duration::from_secs_f64(ms / 1000.);
        let interval = Duration::from_nanos(1_000_000_000 / 60);
        let mut pace = Pace(start);
        let mut shown = Vec::new();
        let mut last = None;
        for ms in 0..drawn.last().unwrap().ceil() as u32 + 40 {
            let ms = f64::from(ms);
            let newest = drawn.iter().rposition(|&t| t <= ms);
            if newest != last && pace.due(at(ms)) {
                pace.shown(at(ms), interval);
                shown.push((newest.unwrap(), ms));
                last = newest;
            }
        }
        shown
    }

    #[test]
    fn frames_at_60_hz_are_neither_lost_nor_bunched() {
        const PERIOD: f64 = 1000. / 60.;
        // Up to 1.5 ms early or late, in no particular order.
        let jitter = |i: usize| ((i * 7919) % 31) as f64 / 10. - 1.5;
        for phase in [2., 5.3, 9.9, 16.] {
            let drawn: Vec<f64> = (0..600)
                .map(|i| i as f64 * PERIOD + phase + jitter(i))
                .collect();
            let shown = show(&drawn);
            assert!(shown.iter().map(|s| s.0).eq(0..600), "phase {phase}");
            for (i, pair) in shown.windows(2).enumerate() {
                let gap = pair[1].1 - pair[0].1;
                assert!((12. ..=21.).contains(&gap), "frame {i}: {gap} ms");
            }
        }
    }

    #[test]
    fn faster_guests_are_limited_and_a_pause_causes_no_burst() {
        let fast: Vec<f64> = (0..1440).map(|i| f64::from(i) * 1000. / 144.).collect();
        let shown = show(&fast);
        assert!((598..=602).contains(&shown.len()), "{}", shown.len());
        assert!(shown.windows(2).all(|w| w[1].1 - w[0].1 >= 15.));

        // One frame, a second of nothing, then as fast as the guest can.
        let burst: Vec<f64> = std::iter::once(0.)
            .chain((0..100).map(|i| 1000. + f64::from(i)))
            .collect();
        let shown = show(&burst);
        assert_eq!(shown[1].1, 1000.);
        assert!(shown[1..].windows(2).all(|w| w[1].1 - w[0].1 >= 14.));
        assert!(shown.len() <= 9, "{shown:?}");
    }

    #[test]
    fn a_frame_that_cannot_wait_starts_a_new_interval() {
        let second = Duration::from_secs(1);
        let now = Instant::now() + second;
        // The console was closed, and its next frame was a second away.
        let mut pace = Pace(now + second);
        assert!(!pace.due(now));
        pace.shown(now, second / 60);
        assert!(!pace.due(now + second / 100));
        assert!(pace.due(now + second / 60));
    }
}
