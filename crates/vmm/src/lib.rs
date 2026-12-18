//! Windows Hypervisor Platform backend.
mod block;
mod boot;
mod cpu;
mod devices;
mod machine;
mod net;
mod pci;
mod queue;
mod topology;
use anyhow::{Context, Result, ensure};
use bluevm_core::{LOG, Lease, verified_iso};
use devices::Board;
use machine::Machine;
pub use machine::{HEIGHT, WIDTH, doctor, smoke_test};
pub use net::NetworkSession;
use std::{fs::File, sync::mpsc::Receiver};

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
    let machine = Machine::new(lease.vm.memory_mib, lease.vm.cpus)?;
    boot::load(&machine, &boot)?;
    drop(boot);
    tracing::info!(id=%lease.vm.id,installed=lease.vm.installed,cpus=machine.cpus,"starting VM");
    let result = cpu::run(&machine, &mut board, rx, &mut present, ready);
    board.pci.flush().context("flush system disk")?;
    result
}

#[cfg(test)]
mod tests;
