//! Windows Hypervisor Platform backend.
mod audio;
mod block;
mod boot;
mod clipboard;
mod cpu;
mod devices;
mod fs;
mod gpu;
mod ioapic;
mod machine;
mod mmio;
mod net;
mod pci;
mod rng;
mod serial;
mod share;
mod share_fs;
mod sound;
mod tablet;
mod topology;
mod vdagent;
mod virtio;
use anyhow::{Context, Result, ensure};
pub use audio::AudioSession;
use bluevm_core::{DisplayMode, ERROR, LOG, Lease};
pub use clipboard::ClipboardSession;
use devices::Board;
use ioapic::WhpInterruptSink;
use machine::Machine;
pub use machine::{doctor, smoke_test};
pub use net::NetworkSession;
pub use share::ShareSession;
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
    pub gpu_ready: AtomicBool,
    pub clipboard_ready: AtomicBool,
}
impl Default for DisplayState {
    fn default() -> Self {
        Self {
            visible: true.into(),
            tablet_ready: false.into(),
            gpu_ready: false.into(),
            clipboard_ready: false.into(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct CursorShape {
    pub generation: u64,
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct CursorUpdate {
    pub visible: bool,
    pub x: i32,
    pub y: i32,
    pub shape: Option<CursorShape>,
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
    Resize {
        width: u32,
        height: u32,
    },
    Shutdown,
    Force,
}
#[derive(Debug, Copy, Clone, PartialEq)]
pub enum Exit {
    Off,
    Reboot,
}

#[allow(clippy::too_many_arguments)]
pub fn run(
    lease: &mut Lease,
    network: &NetworkSession,
    audio: &AudioSession,
    shares: &ShareSession,
    clipboard: &ClipboardSession,
    rx: &Receiver<Input>,
    display: &DisplayState,
    mut present: impl FnMut(u32, u32, &mut Vec<u8>),
    mut present_cursor: impl FnMut(CursorUpdate),
    ready: impl FnOnce(),
) -> Result<Exit> {
    let disk = Arc::new(lease.disk()?);
    let (boot, iso) = match boot::installed(&disk, lease.vm.installer_id)? {
        boot::Installed::System(b) => {
            // The note from an earlier attempt no longer applies.
            let _ = std::fs::remove_file(lease.dir.join(ERROR));
            if !lease.vm.installed {
                lease.vm.installed = true;
                lease.save()?;
            }
            (b, None)
        }
        boot::Installed::Missing(reason) => {
            ensure!(
                !lease.vm.installed,
                "cannot find installed Linux root. Refusing to boot the installer over an installed disk. {}",
                reason.unwrap_or_default()
            );
            if let Some(reason) = reason {
                tracing::warn!("{reason}");
                let _ = std::fs::write(
                    lease.dir.join(ERROR),
                    format!(
                        "{reason} BlueVM started the installer again. Complete the installation with /boot on an ext4 partition, without encryption or LVM."
                    ),
                );
            }
            let f = lease.vm.open_iso(&lease.vm.iso)?;
            (boot::live(&f, lease.vm.installer_id)?, Some(f))
        }
    };
    let disk = Arc::into_inner(disk).context("boot reader still holds the disk")?;
    let machine = Machine::new(lease.vm.memory_mib, lease.vm.cpus, lease.vm.resolution)?;
    let weak_partition = Arc::downgrade(&machine.partition);
    let boot_thread = std::thread::current();
    let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
        if let Some(p) = weak_partition.upgrade() {
            let _ = p.vp(0).cancel_run();
        }
        boot_thread.unpark();
    });
    let sink = Arc::new(WhpInterruptSink(machine.partition.clone()));
    let gpu = (lease.vm.display == DisplayMode::Gpu).then(|| gpu::Gpu::new(lease.vm.resolution));
    let pci = pci::Pci::new(
        disk,
        iso,
        network.adapter(wake.clone())?,
        audio.device()?,
        shares.device(wake.clone())?,
        gpu,
        clipboard.device(wake.clone())?,
        machine.cpus,
        wake,
    )?;
    let serial = File::options()
        .create(true)
        .append(true)
        .open(lease.dir.join(LOG))?;
    let board = Board::new(pci, serial, sink);
    boot::load(&machine, &boot, lease.vm.display, shares.is_active())?;
    drop(boot);
    tracing::info!(id=%lease.vm.id,installed=lease.vm.installed,cpus=machine.cpus,display=?lease.vm.display,shares=shares.is_active(),clipboard=?lease.vm.clipboard,"starting VM");
    let (result, board) = cpu::run(
        &machine,
        board,
        rx,
        display,
        &mut present,
        &mut present_cursor,
        ready,
    )?;
    display.tablet_ready.store(false, Ordering::Release);
    display.gpu_ready.store(false, Ordering::Release);
    display.clipboard_ready.store(false, Ordering::Release);
    board.pci.close().context("close system disk")?;
    Ok(result)
}

#[cfg(test)]
mod tests;
