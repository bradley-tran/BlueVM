//! Single-processor Windows Hypervisor Platform backend.
mod block;
mod boot;
mod devices;
mod machine;
mod net;
mod pci;
mod queue;
use anyhow::{Context, Result, bail, ensure};
use bluevm_core::{LOG, Lease, verified_iso};
use devices::Board;
use machine::Machine;
pub use machine::{HEIGHT, WIDTH, doctor, smoke_test};
pub use net::NetworkSession;
use std::{
    fs::File,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::Receiver,
    },
    time::{Duration, Instant},
};
use whp::{ExitReason, Register64 as R};

#[derive(Debug, Copy, Clone)]
pub enum Input {
    Key(u8),
    Mouse(i16, i16, u8),
    Shutdown,
    Force,
}
#[derive(Debug, Copy, Clone, PartialEq)]
pub enum Exit {
    Off,
    Reboot,
}

pub fn run(
    lease: &mut Lease,
    network: &NetworkSession,
    rx: &Receiver<Input>,
    mut present: impl FnMut(Vec<u8>),
    ready: impl FnOnce(),
) -> Result<Exit> {
    let mut disk = lease.disk()?;
    let (boot, iso) = if let Some(b) = boot::installed(&mut disk)? {
        if !lease.vm.installed {
            lease.vm.installed = true;
            lease.save()?;
        }
        (b, None)
    } else {
        ensure!(
            !lease.vm.installed,
            "cannot find installed Debian root. Refusing to boot the installer over an installed disk"
        );
        let mut f = verified_iso(&lease.vm.iso)?;
        (boot::live(&mut f)?, Some(f))
    };
    let pci = pci::Pci::new(disk, iso, network.adapter()?)?;
    let serial = File::options()
        .create(true)
        .append(true)
        .open(lease.dir.join(LOG))?;
    let mut board = Board::new(pci, serial);
    let machine = Machine::new(lease.vm.memory_mib)?;
    boot::load(&machine, &boot)?;
    drop(boot);
    tracing::info!(id=%lease.vm.id,installed=lease.vm.installed,"starting vCPU");
    ready();
    let done = AtomicBool::new(false);
    let result = std::thread::scope(|scope| {
        let partition = &machine.partition;
        scope.spawn(|| {
            while !done.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(1));
                let _ = partition.vp(0).cancel_run();
            }
        });
        struct Finish<'a>(&'a AtomicBool);
        impl Drop for Finish<'_> {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Release)
            }
        }
        let _finish = Finish(&done);
        execute(&machine, &mut board, rx, &mut present)
    });
    board.pci.flush().context("flush system disk")?;
    result
}
fn execute(
    m: &Machine,
    b: &mut Board,
    rx: &Receiver<Input>,
    present: &mut impl FnMut(Vec<u8>),
) -> Result<Exit> {
    let vp = m.partition.vp(0);
    let mut runner = vp.runner();
    let mut last = Instant::now();
    let mut requested = false;
    let mut halted = false;
    loop {
        for input in rx.try_iter().take(64) {
            b.input(input)
        }
        if let Some(exit) = b.exit {
            return Ok(exit);
        }
        if last.elapsed() >= Duration::from_millis(50) {
            present(m.ram.frame());
            last = Instant::now()
        }
        if let Some(irq) = b.next(&m.ram)? {
            if !requested {
                if vp.get_register(R::Rflags)? & 512 != 0
                    && vp.get_register(R::InterruptState)? & 1 == 0
                    && vp.get_register(R::PendingInterruption)? & 1 == 0
                {
                    vp.set_register(R::PendingInterruption, 1 | (u64::from(b.ack(irq)) << 16))?;
                    halted = false;
                } else {
                    vp.set_register(R::DeliverabilityNotifications, 2)?;
                    requested = true;
                }
            }
        } else if halted {
            std::thread::sleep(Duration::from_micros(500));
            continue;
        }
        let exit = runner.run()?;
        let context = exit.vp_context;
        match exit.reason {
            ExitReason::IoPortAccess(io) => {
                let a = io.AccessInfo;
                ensure!(
                    !a.StringOp() && matches!(a.AccessSize(), 1 | 2 | 4),
                    "unsupported I/O instruction on {:#x}",
                    io.PortNumber
                );
                let mask = (1u64 << (8 * a.AccessSize())) - 1;
                let val = b.io(
                    &m.ram,
                    io.PortNumber,
                    a.AccessSize(),
                    a.IsWrite().then_some((io.Rax & mask) as u32),
                )?;
                if !a.IsWrite() {
                    let high = if a.AccessSize() == 4 {
                        0
                    } else {
                        io.Rax & !mask
                    };
                    vp.set_register(R::Rax, high | (u64::from(val) & mask))?;
                }
                vp.set_register(
                    R::Rip,
                    context.Rip.wrapping_add(context.InstructionLength().into()),
                )?;
            }
            ExitReason::Halt => {
                halted = true;
            }
            ExitReason::InterruptWindow(_) => {
                vp.set_register(R::DeliverabilityNotifications, 0)?;
                requested = false;
                halted = false;
            }
            ExitReason::Canceled => (),
            other => bail!("guest stopped at {:#x}: {other:?}", context.Rip),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    #[ignore = "requires WHP and BLUEVM_TEST_ISO"]
    fn live_boot() -> Result<()> {
        check_boot(bluevm_core::Network::offline())
    }
    #[test]
    #[ignore = "requires WHP and BLUEVM_TEST_ISO"]
    fn live_boot_nat() -> Result<()> {
        check_boot(bluevm_core::Network::default())
    }
    fn check_boot(config: bluevm_core::Network) -> Result<()> {
        let expect_nic = config.mode == bluevm_core::NetworkMode::Nat;
        let iso = std::env::var_os("BLUEVM_TEST_ISO").context("BLUEVM_TEST_ISO")?;
        let root = tempfile::tempdir()?;
        let lib = bluevm_core::Library::at(root.path().to_owned())?;
        let vm = lib.create("Live".into(), iso.into(), 4096, 32, config)?;
        let mut lease = lib.acquire(vm.id)?;
        let (tx, rx) = std::sync::mpsc::channel();
        let mut has_pixels = false;
        let mut check = Instant::now();
        let start = Instant::now();
        let log = lease.dir.join(LOG);
        let network = NetworkSession::new(&lease.vm)?;
        let result = run(
            &mut lease,
            &network,
            &rx,
            |data| {
                if check.elapsed() < Duration::from_millis(500) {
                    return;
                }
                check = Instant::now();
                has_pixels |= data.as_chunks::<4>().0.iter().any(|p| p[..3] != [0; 3]);
                let output = std::fs::read_to_string(&log).unwrap_or_default();
                if output.contains("systemd[1]:")
                    || output.contains("Kernel panic")
                    || start.elapsed().as_secs() >= 180
                {
                    tx.send(Input::Force).unwrap();
                }
            },
            || {},
        )?;
        assert_eq!(result, Exit::Off);
        let output = std::fs::read_to_string(log)?;
        ensure!(
            has_pixels
                && output.contains("Run /init")
                && output.contains("[vda]")
                && output.contains("[vdb]")
                && output.contains("virtio_net") == expect_nic
                && output.contains("[1af4:1000]") == expect_nic
                && output.contains("systemd[1]:")
                && !output.contains("Kernel panic"),
            "Debian live boot failed. Guest serial output follows\n{output}"
        );
        Ok(())
    }
}
