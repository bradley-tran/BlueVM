//! Windows Hypervisor Platform backend.
mod audio;
mod block;
mod boot;
mod cpu;
mod devices;
mod machine;
mod net;
mod pci;
mod queue;
mod sound;
mod tablet;
mod topology;
use anyhow::{Context, Result, ensure};
pub use audio::AudioSession;
use bluevm_core::{LOG, Lease, verified_iso};
use devices::Board;
use machine::Machine;
pub use machine::{doctor, smoke_test};
pub use net::NetworkSession;
use std::{
    fs::File,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::Receiver,
    },
};

/// Shared between the console and the boot CPU. Only the boot CPU reads guest memory.
pub struct DisplayState {
    pub visible: AtomicBool,
    pub tablet_ready: AtomicBool,
}
impl Default for DisplayState {
    fn default() -> Self {
        Self {
            visible: true.into(),
            tablet_ready: false.into(),
        }
    }
}

#[derive(Debug, Copy, Clone)]
pub enum Input {
    Key(u8),
    Mouse(i16, i16, u8),
    /// Absolute axes in 0..=32767, L/R/M mask, signed wheel detents.
    Tablet {
        x: u16,
        y: u16,
        buttons: u8,
        wheel: i16,
    },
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
    audio: &AudioSession,
    rx: &Receiver<Input>,
    display: &DisplayState,
    mut present: impl FnMut(&mut Vec<u8>),
    ready: impl FnOnce(),
) -> Result<Exit> {
    let disk = Arc::new(lease.disk()?);
    let (boot, iso) = if let Some(b) = boot::installed(&disk)? {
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
    let disk = Arc::into_inner(disk).context("boot reader still holds the disk")?;
    let pci = pci::Pci::new(disk, iso, network.adapter()?, audio.device()?)?;
    let serial = File::options()
        .create(true)
        .append(true)
        .open(lease.dir.join(LOG))?;
    let mut board = Board::new(pci, serial);
    let machine = Machine::new(lease.vm.memory_mib, lease.vm.cpus, lease.vm.resolution)?;
    boot::load(&machine, &boot)?;
    drop(boot);
    tracing::info!(id=%lease.vm.id,installed=lease.vm.installed,cpus=machine.cpus,"starting VM");
    let result = cpu::run(&machine, &mut board, rx, display, &mut present, ready);
    display.tablet_ready.store(false, Ordering::Release);
    board.pci.close().context("close system disk")?;
    result
}

#[cfg(test)]
mod tests;
