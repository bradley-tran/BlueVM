//! The caller runs CPU 0 and owns all devices. Secondary processors run
//! independently, synchronizing with CPU 0 only on port I/O and teardown.
use crate::{CursorUpdate, DisplayState, Exit, Input, devices::Board, machine::Machine, topology};
use anyhow::{Context, Result, bail, ensure};
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, Sender},
    },
    thread,
    time::{Duration, Instant},
};
use whp::{
    ExitReason, Partition, Processor, Register64 as R, Register128, RegisterName, RegisterValue,
    get_registers,
};

struct Port {
    number: u16,
    width: u8,
    write: Option<u32>,
}

struct Request {
    port: Port,
    reply: Sender<u32>,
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
    board: &mut Board,
    input: &Receiver<Input>,
    display: &DisplayState,
    present: &mut impl FnMut(u32, u32, &mut Vec<u8>),
    present_cursor: &mut impl FnMut(CursorUpdate),
    ready: impl FnOnce(),
) -> Result<Exit> {
    let partition = m.partition.as_ref();
    let cpus = m.cpus;
    let stop = &AtomicBool::new(false);
    let joined = &AtomicBool::new(false);
    thread::scope(|timers| {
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
            let (tx, requests) = mpsc::channel();
            let mut workers = Vec::new();
            let stopping = Signal(stop);
            for id in 1..cpus {
                let tx = tx.clone();
                let worker = thread::Builder::new()
                    .name(format!("bluevm-cpu-{id}"))
                    .spawn_scoped(scope, move || {
                        let _exited = Signal(stop);
                        secondary(partition, id, cpus, stop, tx)
                            .with_context(|| format!("vCPU {id} failed"))
                    })
                    .with_context(|| format!("start vCPU {id} of {cpus}"))?;
                workers.push(worker);
            }
            drop(tx);
            ready();
            let result = primary(
                m,
                board,
                input,
                display,
                present,
                present_cursor,
                stop,
                &requests,
            );
            drop(stopping);
            // Also unblock workers waiting for a reply to queued requests.
            drop(requests);
            for worker in workers {
                worker
                    .join()
                    .map_err(|_| anyhow::anyhow!("secondary vCPU panicked"))??;
            }
            result.context("vCPU 0 failed")
        })
    })
}

fn secondary(
    partition: &Partition,
    id: u32,
    cpus: u32,
    stop: &AtomicBool,
    tx: Sender<Request>,
) -> Result<()> {
    // WHP holds APs in startup suspend until Linux sends INIT/SIPI.
    let vp = partition.vp(id);
    let mut runner = vp.runner();
    while !stop.load(Ordering::Acquire) {
        let exit = runner.run()?;
        emulate(&vp, cpus, exit, |port| {
            let (reply, response) = mpsc::channel();
            if tx.send(Request { port, reply }).is_err() {
                return Ok(0);
            }
            partition.vp(0).cancel_run()?;
            // Disconnection means CPU 0 is already shutting down.
            Ok(response.recv().unwrap_or(0))
        })?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn primary(
    m: &Machine,
    b: &mut Board,
    rx: &Receiver<Input>,
    display: &DisplayState,
    present: &mut impl FnMut(u32, u32, &mut Vec<u8>),
    present_cursor: &mut impl FnMut(CursorUpdate),
    stop: &AtomicBool,
    requests: &Receiver<Request>,
) -> Result<Exit> {
    let vp = m.partition.vp(0);
    let mut runner = vp.runner();
    let mut last = Instant::now();
    let mut frame = Vec::new();
    let mut visible = false;
    let mut requested = false;
    let mut halted = false;
    while !stop.load(Ordering::Acquire) {
        for input in rx.try_iter().take(64) {
            b.input(input)
        }
        for req in requests.try_iter().take(64) {
            if b.exit.is_some() {
                break;
            }
            let p = req.port;
            req.reply.send(b.io(&m.ram, p.number, p.width, p.write)?)?;
        }
        if let Some(exit) = b.exit {
            return Ok(exit);
        }
        if display.tablet_ready.load(Ordering::Relaxed) != b.pci.tablet.ready() {
            display
                .tablet_ready
                .store(b.pci.tablet.ready(), Ordering::Release);
        }
        let gpu_active = b.pci.gpu.as_ref().is_some_and(|g| g.activated());
        if display.gpu_ready.load(Ordering::Relaxed) != gpu_active {
            display.gpu_ready.store(gpu_active, Ordering::Release);
        }
        let clip_active = b.pci.serial.as_ref().is_some_and(|s| s.ready());
        if display.clipboard_ready.load(Ordering::Relaxed) != clip_active {
            display
                .clipboard_ready
                .store(clip_active, Ordering::Release);
        }
        let active = display.visible.load(Ordering::Relaxed);
        b.pci.sync_clipboard(active);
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
                && let Some((w, h)) = gpu.take_frame(&mut frame)
            {
                last = Instant::now();
                tracing::trace!(
                    visible = active,
                    width = w,
                    height = h,
                    "presenting virtio-gpu frame"
                );
                present(w, h, &mut frame);
            }
            if let Some(cursor) = gpu.take_cursor() {
                present_cursor(cursor);
            }
        } else {
            let interval = if active {
                Duration::from_nanos(1_000_000_000 / 30)
            } else {
                Duration::from_secs(1)
            };
            if (active && !visible) || last.elapsed() >= interval {
                last = Instant::now();
                tracing::trace!(visible = active, "sampling framebuffer");
                m.ram.frame(&mut frame);
                present(
                    m.ram.display.width as u32,
                    m.ram.display.height as u32,
                    &mut frame,
                );
            }
        }
        visible = active;
        if let Some(irq) = b.next(&m.ram)? {
            if !requested {
                let (flags, state, pending) =
                    get_registers!(vp, [R::Rflags, R::InterruptState, R::PendingInterruption])?;
                if flags & 512 != 0
                    && state & 1 == 0
                    && pending & 1 == 0
                    && (m.cpus == 1 || vp.get_register(Register128::PendingEvent)? & 1 == 0)
                {
                    let vector = b.ack(irq);
                    if m.cpus == 1 {
                        vp.set_register(R::PendingInterruption, 1 | (u64::from(vector) << 16))?;
                    } else {
                        // WHP local APIC mode takes PIC vectors as pending
                        // ExtInt events (type 5). Wake a halted BSP atomically.
                        let event = 1 | (5 << 1) | (u128::from(vector) << 8);
                        vp.set_registers(
                            &[
                                Register128::PendingEvent.as_abi(),
                                R::InternalActivityState.as_abi(),
                            ],
                            &[event.as_abi(), 0u64.as_abi()],
                        )?;
                    }
                    halted = false;
                } else {
                    vp.set_register(R::DeliverabilityNotifications, 2)?;
                    requested = true;
                }
            }
        } else if halted {
            thread::park_timeout(Duration::from_micros(500));
            continue;
        }
        let exit = runner.run()?;
        match exit.reason {
            ExitReason::Halt if m.cpus == 1 => halted = true,
            ExitReason::InterruptWindow(_) => {
                vp.set_register(R::DeliverabilityNotifications, 0)?;
                requested = false;
                halted = false;
            }
            _ => emulate(&vp, m.cpus, exit, |p| {
                b.io(&m.ram, p.number, p.width, p.write)
            })?,
        }
    }
    Ok(Exit::Off)
}

fn emulate(
    vp: &Processor<'_>,
    cpus: u32,
    exit: whp::Exit<'_>,
    io_port: impl FnOnce(Port) -> Result<u32>,
) -> Result<()> {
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
            let val = io_port(Port {
                number: io.PortNumber,
                width: a.AccessSize(),
                write: a.IsWrite().then_some((io.Rax & mask) as u32),
            })?;
            if !a.IsWrite() {
                let high = if a.AccessSize() == 4 {
                    0
                } else {
                    io.Rax & !mask
                };
                vp.set_register(R::Rax, high | (u64::from(val) & mask))?;
            }
            vp.set_register(R::Rip, next)?;
        }
        ExitReason::Cpuid(info) => topology::emulate(vp, cpus, info, next)?,
        ExitReason::Canceled | ExitReason::Halt => (),
        other => bail!("guest stopped at {:#x}: {other:?}", context.Rip),
    }
    Ok(())
}
