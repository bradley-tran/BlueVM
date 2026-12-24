//! Multi-vCPU WHP execution loop. All vCPUs share `Mutex<Board>` directly so
//! secondary processors handle PIO, MMIO, virtqueue kicks, and APIC EOIs
//! without interrupting CPU 0.
use crate::{
    CursorUpdate, DisplayState, Exit, Input, devices::Board, machine::Machine, mmio, topology,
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
    ExitReason, Processor, Register64 as R, Register128, RegisterName, RegisterValue, get_registers,
};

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
    present: &mut impl FnMut(u32, u32, &mut Vec<u8>),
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
    if exit == Exit::Suspended {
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
    present: &mut impl FnMut(u32, u32, &mut Vec<u8>),
    present_cursor: &mut impl FnMut(CursorUpdate),
    stop: &AtomicBool,
) -> Result<Exit> {
    let vp = m.partition.vp(0);
    let mut runner = vp.runner();
    let mut last = Instant::now();
    let mut frame = Vec::new();
    let mut visible = false;
    let mut requested = false;
    // An earlier run may have stopped while waiting for an interrupt window.
    vp.set_register(R::DeliverabilityNotifications, 0)?;
    while !stop.load(Ordering::Acquire) {
        let active = display.visible.load(Ordering::Relaxed);
        let mut pending_frame: Option<(u32, u32)> = None;
        let mut pending_cursor: Option<CursorUpdate> = None;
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
                    && (gpu.size_changed() || (active && !visible) || last.elapsed() >= interval)
                {
                    pending_frame = gpu.take_frame(&mut frame);
                    if pending_frame.is_some() {
                        last = Instant::now();
                    }
                }
                pending_cursor = gpu.take_cursor();
            } else {
                let interval = if active {
                    Duration::from_nanos(1_000_000_000 / 30)
                } else {
                    Duration::from_secs(1)
                };
                if (active && !visible) || last.elapsed() >= interval {
                    last = Instant::now();
                    pending_frame = Some((m.ram.display.width as u32, m.ram.display.height as u32));
                }
            }
        }
        visible = active;

        if let Some((w, h)) = pending_frame {
            if !display.gpu_ready.load(Ordering::Relaxed) {
                m.ram.frame(&mut frame);
            }
            tracing::trace!(visible = active, width = w, height = h, "presenting frame");
            present(w, h, &mut frame);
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
            ensure!(
                !a.StringOp() && matches!(a.AccessSize(), 1 | 2 | 4),
                "unsupported I/O instruction on {:#x}",
                io.PortNumber
            );
            let mask = (1u64 << (8 * a.AccessSize())) - 1;
            let write = a.IsWrite().then_some((io.Rax & mask) as u32);
            let (val, exiting) = {
                let mut b = board.lock().unwrap();
                let val = b.io(&m.ram, io.PortNumber, a.AccessSize(), write)?;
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
                board.lock().unwrap().mmio(gpa, data, write)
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
        ExitReason::Cpuid(info) => topology::emulate(vp, m.cpus, info, next)?,
        ExitReason::Canceled | ExitReason::Halt => (),
        other => bail!("guest stopped at {:#x}: {other:?}", context.Rip),
    }
    Ok(false)
}
