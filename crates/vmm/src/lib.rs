//! Windows Hypervisor Platform backend.
// OpenSSL comes without the debug information that its objects name.
#![cfg_attr(test, allow(linker_messages))]
mod agent;
mod ahci;
mod audio;
mod block;
mod boot;
mod bsd_http;
mod cdrom;
mod clipboard;
mod cpu;
mod devices;
mod disc;
mod files;
mod firmware;
mod flash;
mod fs;
mod function;
mod fwcfg;
mod gpu;
mod guest;
mod hda;
mod ide;
mod ioapic;
mod keys;
mod machine;
mod memory;
mod mmio;
mod net;
mod pages;
mod partition;
mod pci;
mod q35;
mod question;
mod record;
mod rng;
mod scsi;
mod serial;
mod setup_cd;
mod share;
mod share_fs;
mod sound;
mod state;
mod storage;
mod suspend;
mod switch;
mod tables;
mod tablet;
mod topology;
mod tpm;
mod udp;
mod vcpu;
mod vdagent;
mod vga;
mod video;
mod virtio;
mod volume;
pub use agent::Reclaim;
use anyhow::{Context, Result, anyhow, bail, ensure};
pub use audio::AudioSession;
use bluevm_core::{
    Desktop, Disk, DisplayMode, ERROR, Edit, Firmware, InstallerId, InventoryError, LOG, Lease,
    NETWORK_NEEDS_STOP, Security, Vm, secret::Key, windows::Patch,
};
pub use clipboard::ClipboardSession;
use devices::Board;
pub use disc::DiscSession;
use disc::Tray;
pub use files::FileSession;
use fs::Fs;
pub use gpu::Rect;
pub use guest::GuestSession;
use ioapic::WhpInterruptSink;
use machine::Machine;
pub use machine::{doctor, hyper_v_features, smoke_test};
use memory::Memory;
pub use memory::MemoryReclaim;
pub use net::NetworkSession;
pub use pages::in_use as memory_in_use;
use pci::Drives;
pub use question::NoPicture;
pub use record::{Microphone, MicrophoneState};
pub use share::ShareSession;
use std::{
    fs::File,
    path::Path,
    sync::{
        Arc, Mutex, MutexGuard, PoisonError, TryLockError,
        atomic::{AtomicBool, AtomicU32, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, SyncSender, sync_channel},
    },
    time::{Duration, Instant},
};
use suspend::{Origin, Saver};
use topology::Platform;

/// Shared between the console and the boot CPU. Only the boot CPU reads guest memory.
pub struct DisplayState {
    pub visible: AtomicBool,
    pub tablet_ready: AtomicBool,
    pub gpu_ready: AtomicBool,
    pub clipboard_ready: AtomicBool,
    /// DPI of the monitor with the console, for the next boot of the guest.
    pub dpi: AtomicU32,
    /// Percentage of the state already written, plus one. Zero if the VM is
    /// not being suspended.
    pub suspending: AtomicU32,
    pub reclaim: Mutex<Reclaim>,
    pub memory: Mutex<MemoryReclaim>,
    pub snapshot: Mutex<LiveSnapshot>,
    pub no_picture: Mutex<NoPicture>,
}
impl Default for DisplayState {
    fn default() -> Self {
        Self {
            visible: true.into(),
            tablet_ready: false.into(),
            gpu_ready: false.into(),
            clipboard_ready: false.into(),
            dpi: 96.into(),
            suspending: 0.into(),
            reclaim: Default::default(),
            memory: Default::default(),
            snapshot: Default::default(),
            no_picture: Default::default(),
        }
    }
}
impl DisplayState {
    /// The guest that had to do these can no longer do them.
    pub fn cancel_requests(&self) {
        const REASON: &str = "The guest stopped or restarted first";
        if let state @ Reclaim::Running = &mut *lock(&self.reclaim) {
            *state = Reclaim::Failed(REASON.into());
        }
        if let state @ MemoryReclaim::Running = &mut *lock(&self.memory) {
            *state = MemoryReclaim::Failed(REASON.into());
        }
        self.cancel_snapshot(REASON);
    }

    fn cancel_snapshot(&self, reason: &str) {
        let mut state = lock(&self.snapshot);
        if state.is_pending() {
            *state = LiveSnapshot::Failed(reason.into());
        }
    }
}

/// A snapshot of the running VM, from the request to the result.
#[derive(Debug, Clone, Default, PartialEq)]
pub enum LiveSnapshot {
    #[default]
    Idle,
    /// Its name. The guest does not know yet.
    Requested(String),
    /// Percentage of the memory already written. The guest does not run.
    Saving(u32),
    Done,
    Failed(String),
}

impl LiveSnapshot {
    pub fn is_pending(&self) -> bool {
        matches!(self, Self::Requested(_) | Self::Saving(_))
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
    Mouse(i16, i16, u8, i8),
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
        /// DPI of the monitor that shows the guest.
        dpi: u32,
    },
    Shutdown,
    Suspend,
    /// Take the snapshot in `DisplayState::snapshot` and continue.
    Snapshot,
    Force,
    /// Free the disk space that the guest does not use. The answer is in
    /// `DisplayState::reclaim`.
    Reclaim,
    /// Return memory that the guest can do without to Windows. The answer is in
    /// `DisplayState::memory`.
    ReclaimMemory,
}
#[derive(Debug, Copy, Clone, PartialEq)]
pub enum Exit {
    Off,
    Reboot,
    Suspended,
    /// This and the next are only used inside `run`, which then continues.
    Snapshot,
    /// Return memory to Windows that only contains zeros.
    Trim,
}

/// Why the guest starts to run.
#[derive(Debug, Copy, Clone, PartialEq)]
pub enum Started {
    /// It booted or resumed.
    New,
    /// It could not be suspended.
    NotSuspended,
    /// A snapshot was taken, or failed.
    Snapshot,
    /// It only stood still for a moment.
    Paused,
}

/// Host resources that outlive a guest reboot.
struct Sessions<'a> {
    network: &'a NetworkSession,
    audio: &'a AudioSession,
    shares: &'a ShareSession,
    discs: &'a DiscSession,
    /// Gets the discs that the guest ejects.
    ejected: mpsc::Sender<u64>,
    clipboard: &'a ClipboardSession,
    display: &'a DisplayState,
}

impl Sessions<'_> {
    fn dpi(&self, vm: &Vm) -> u32 {
        match vm.display {
            DisplayMode::Gpu => self.display.dpi.load(Ordering::Acquire),
            // The console already enlarges this picture.
            DisplayMode::Framebuffer => 96,
        }
    }

    /// The DVD drive with its present disc, for an installed guest.
    fn tray(&self, lease: &Lease, machine: &Machine) -> Tray {
        let wake = Self::wake(machine);
        let (tray, note) = self.discs.tray(&lease.vm, self.ejected.clone(), wake);
        if let Some(note) = note {
            let _ = std::fs::write(lease.dir.join(ERROR), note);
        }
        tray
    }

    /// Lets a device's thread interrupt the boot CPU, which handles it.
    fn wake(machine: &Machine) -> Arc<dyn Fn() + Send + Sync> {
        let weak_partition = Arc::downgrade(&machine.partition);
        let boot_thread = std::thread::current();
        Arc::new(move || {
            if let Some(p) = weak_partition.upgrade() {
                let _ = p.vp(0).cancel_run();
            }
            boot_thread.unpark();
        })
    }

    fn board(
        &self,
        lease: &Lease,
        machine: &Machine,
        disk: Disk,
        drives: Drives,
        shares: Option<Fs>,
    ) -> Result<Board> {
        let wake = Self::wake(machine);
        let sink = Arc::new(WhpInterruptSink(machine.partition.clone()));
        let gpu = (lease.vm.display == DisplayMode::Gpu).then(|| {
            let replug = lease.vm.desktop() == Some(Desktop::Kde);
            let gpu = gpu::Gpu::new(lease.vm.resolution, self.dpi(&lease.vm), replug);
            match lease.vm.windows.is_some() || lease.vm.bsd || lease.vm.firmware() == Firmware::Bios {
                true => gpu.with_framebuffer(),
                false => gpu,
            }
        });
        // Windows, legacy IDE (e.g. ReactOS), and BSD guests have no driver for virtio sound.
        let output = self.audio.output()?;
        let input = self.audio.input()?;
        let (sound, hda) = if lease.vm.uses_hda() {
            (None, output.map(|output| hda::Hda::new(output, input)))
        } else {
            (output.map(|output| sound::Sound::new(output, input)), None)
        };
        let serial = if lease.vm.ide {
            None
        } else {
            Some(self.clipboard.device(wake.clone())?)
        };
        let mut pci = pci::Pci::new(
            disk,
            drives,
            self.network.adapter(wake.clone())?,
            sound,
            shares,
            gpu,
            serial,
            machine.cpus,
            wake,
        )?;
        pci.hda = hda;
        let local_time = lease.vm.windows.is_some();
        if local_time && let Some(serial) = &mut pci.serial {
            serial.clock_is_local();
        }
        let serial = File::options()
            .create(true)
            .append(true)
            .open(lease.dir.join(LOG))?;
        let mut board = Board::new(pci, serial, sink);
        board.local_time = local_time;
        Ok(board)
    }

    /// Returns memory to Windows. Every guest that boots has this device except IDE VMs.
    fn memory(&self, vm: &Vm, machine: &Machine) -> Result<Option<Memory>> {
        if vm.ide {
            return Ok(None);
        }
        let wake = Self::wake(machine);
        Memory::new(&machine.ram, vm.windows.is_some(), wake).map(Some)
    }

    /// Give the board of a VM with UEFI or BIOS firmware the rest of its devices.
    fn use_firmware(
        &self,
        vm: &Vm,
        board: &mut Board,
        machine: &Machine,
        firmware: firmware::Firmware,
    ) {
        let video = match vm.firmware() {
            Firmware::Bios => Some(video::Video::new_vga(vm.resolution)),
            Firmware::Uefi
                if vm.display == DisplayMode::Framebuffer || vm.windows.is_some() || vm.bsd =>
            {
                Some(video::Video::new(vm.resolution))
            }
            _ => None,
        };
        board.use_firmware(firmware, video, &machine.ram, machine.cpus);
    }
}

fn boot(lease: &mut Lease, sessions: &Sessions) -> Result<(Machine, Board, Origin)> {
    if lease.vm.firmware() != Firmware::Direct {
        return boot_firmware(lease, sessions);
    }
    let disk = Arc::new(lease.disk()?);
    if lease.vm.expand {
        partition::restore(&disk)?;
    }
    let from_disc = sessions.discs.take_start();
    let system = match from_disc {
        true => boot::Installed::System(boot::live(&start_disc(lease)?, InstallerId::Other)?),
        false => boot::installed(&disk, lease.vm.installer_id)?,
    };
    let (boot, iso) = match system {
        boot::Installed::System(boot) if from_disc => (boot, None),
        boot::Installed::System(mut b) => {
            set_installed(lease)?;
            if lease.vm.expand && expand(lease, &disk, Ok(&b.args))? {
                b.args
                    .push_str(" systemd.wants=systemd-growfs-root.service");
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
                        "{reason} BlueVM started the installer again. Complete the installation. If you encrypt the disk, /boot has to stay unencrypted."
                    ),
                );
            }
            let f = lease.vm.open_iso(&lease.vm.iso)?;
            (boot::live(&f, lease.vm.installer_id)?, Some(f))
        }
    };
    #[cfg(test)]
    let boot = boot::Boot {
        args: tests::ARGS.with_borrow(|more| format!("{} {more}", boot.args)),
        ..boot
    };
    let disk = Arc::into_inner(disk).context("boot reader still holds the disk")?;
    let origin = Origin {
        host: vcpu::Host::current()?,
        iso: iso.is_some(),
        drivers: false,
    };
    let machine = Machine::new(lease.vm.memory_mib, lease.vm.cpus, lease.vm.resolution)?;
    let shares = sessions.shares.device(Sessions::wake(&machine))?;
    let drives = match iso {
        Some(_) => {
            sessions.discs.no_device();
            Drives::Virtio(iso)
        }
        None => Drives::VirtioAndTray(sessions.tray(lease, &machine)),
    };
    let mut board = sessions.board(lease, &machine, disk, drives, Some(shares))?;
    board.pci.memory = sessions.memory(&lease.vm, &machine)?;
    boot::load(&machine, &boot, lease.vm.display, sessions.dpi(&lease.vm))?;
    Ok((machine, board, origin))
}

/// Open the disc that the VM should start from this time.
fn start_disc(lease: &Lease) -> Result<File> {
    let disc = lease.vm.disc.as_deref();
    bluevm_core::open_disc(disc.context("there is no disc in the DVD drive")?)
}

/// The installation is complete, and notes about earlier attempts are obsolete.
fn set_installed(lease: &mut Lease) -> Result<()> {
    let _ = std::fs::remove_file(lease.dir.join(ERROR));
    if !lease.vm.installed {
        lease.vm.installed = true;
        lease.save()?;
    }
    Ok(())
}

/// What is in the DVD drives of a Windows guest.
fn discs(
    iso: Option<File>,
    drivers: Option<File>,
    security: Security,
    uefi: bool,
) -> Result<Vec<(File, Vec<Patch>)>> {
    let mut discs = Vec::new();
    if let Some(iso) = iso {
        let patches = if uefi {
            disc::patches(&iso)
        } else {
            Vec::new()
        };
        discs.push((iso, patches));
    }
    if let Some(drivers) = drivers {
        discs.push((drivers, Vec::new()));
        discs.push((setup_cd::file(!security.is_complete())?, Vec::new()));
    }
    Ok(discs)
}

/// The firmware (UEFI or legacy BIOS) starts the system on the disk. Without
/// one it starts the ISO, which is only attached until then.
fn boot_firmware(lease: &mut Lease, sessions: &Sessions) -> Result<(Machine, Board, Origin)> {
    let fw = lease.vm.firmware();
    let is_bios = fw == Firmware::Bios;
    let vars = (!is_bios)
        .then(|| lease.vars().context("the VM has no UEFI variables"))
        .transpose()?;
    let tpm = lease.tpm();
    let disk = Arc::new(lease.disk()?);
    if lease.vm.expand {
        partition::restore(&disk)?;
    }
    if !lease.vm.installed {
        // An unfinished installation can leave anything behind.
        let found = if is_bios {
            boot::has_bios_loader(&disk, lease.vm.windows.is_some())
        } else {
            boot::has_efi_loader(&disk)
        };
        match found {
            Ok(true) => set_installed(lease)?,
            Ok(false) => (),
            Err(error) => tracing::warn!("starting the installer: {error:#}"),
        }
    }
    let installed = lease.vm.installed;
    let from_disc = sessions.discs.take_start();
    if from_disc {
        start_disc(lease)?;
    }
    let mut grow = false;
    if installed {
        let _ = std::fs::remove_file(lease.dir.join(ERROR));
        if lease.vm.expand && !from_disc {
            let args = match boot::installed(&disk, lease.vm.installer_id) {
                Ok(boot::Installed::System(boot)) => Ok(boot.args),
                Ok(boot::Installed::Missing(_)) | Err(_) => Err(anyhow!(
                    "it cannot read the boot menu that names this partition"
                )),
            };
            grow = expand(lease, &disk, args.as_deref().map_err(|e| anyhow!("{e:#}")))?;
        }
    }
    let disk = Arc::into_inner(disk).context("boot reader still holds the disk")?;
    let iso = (!installed)
        .then(|| lease.vm.open_iso(&lease.vm.iso))
        .transpose()?;
    if let Some(vars) = &vars {
        if firmware::prepare(vars)? && installed {
            let note = "The file with the UEFI variables of this VM was missing or damaged, so BlueVM created a new one. If the guest does not start, press Esc when the VM starts and choose its boot loader under EFI Firmware Setup, Boot Maintenance Manager, Boot From File.";
            tracing::warn!("{note}");
            let _ = std::fs::write(lease.dir.join(ERROR), note);
        }
        prepare_variables(lease, vars)?;
    }
    let drivers = match &lease.vm.windows {
        Some(windows) if !windows.ready => match bluevm_core::open_drivers(&windows.drivers) {
            Ok(file) => Some(file),
            Err(error) if !installed => return Err(error),
            Err(error) => {
                tracing::warn!("starting without the Windows drivers: {error:#}");
                None
            }
        },
        _ => None,
    };
    let origin = Origin {
        host: vcpu::Host::current()?,
        iso: iso.is_some(),
        drivers: drivers.is_some(),
    };
    let platform = match &lease.vm.windows {
        None => Platform::Firmware(origin.host.clocks()),
        Some(_) => Platform::HyperV(hyper_v_features()?),
    };
    let vm = &lease.vm;
    let machine =
        Machine::with_features(vm.memory_mib, vm.cpus, vm.resolution, None, platform, fw)?;
    let mut tray = installed.then(|| sessions.tray(lease, &machine));
    match &mut tray {
        Some(tray) if from_disc && vm.windows.is_some() && !is_bios => {
            if let Some(disc) = &mut tray.disc {
                disc.patches = disc::patches(&disc.file);
            }
        }
        Some(_) => (),
        None => sessions.discs.no_device(),
    }
    let use_cdrom = is_bios
        || vm.bsd
        || iso.as_ref().is_some_and(|f| {
            !bluevm_core::iso::Iso::open(f)
                .and_then(|i| i.has_efi_partition())
                .unwrap_or(true)
        });
    let drives = match (&vm.windows, tray) {
        (None, tray) if vm.ide => Drives::Ide {
            iso: if tray.is_none() {
                iso.map(|f| (vm.iso.clone(), f))
            } else {
                None
            },
            tray,
            installing: !installed,
        },
        (None, Some(tray)) => Drives::VirtioAndTray(tray),
        (None, None) if use_cdrom => {
            Drives::VirtioAndIso(vm.iso.clone(), iso.context("missing installer ISO")?)
        }
        (None, None) => Drives::Virtio(iso),
        (Some(_), tray) => Drives::Sata {
            tray,
            dvds: discs(iso, drivers, vm.security(), !is_bios)?,
            installing: !installed,
        },
    };
    let shares = if vm.ide {
        sessions.shares.no_device();
        None
    } else {
        Some(sessions.shares.device(Sessions::wake(&machine))?)
    };
    let mut board = sessions.board(lease, &machine, disk, drives, shares)?;
    board.pci.memory = sessions.memory(vm, &machine)?;
    let id = vm.windows.is_some().then(|| vm.id.to_bytes_le());
    let strings = if vm.windows.is_some() || vm.bsd {
        Vec::new()
    } else {
        firmware::credentials(sessions.dpi(vm), grow)
    };
    #[cfg(test)]
    let strings = [strings, tests::STRINGS.with_borrow(Clone::clone)].concat();
    let firmware = match vars {
        Some(vars) => {
            firmware::Firmware::start(&machine, &vars, tpm.as_deref(), id, from_disc, &strings)?
        }
        None => firmware::Firmware::start_bios(
            &machine,
            id,
            vm.ide,
            vm.display == DisplayMode::Gpu,
            from_disc,
            &strings,
        )?,
    };
    sessions.use_firmware(vm, &mut board, &machine, firmware);
    machine.remap(board.mappings().unwrap_or_default())?;
    Ok((machine, board, origin))
}

/// Tidy the variables, and turn Secure Boot on or off as the VM's settings say.
fn prepare_variables(lease: &Lease, vars: &Path) -> Result<()> {
    let on = lease.vm.security().secure_boot;
    let mut contents = std::fs::read(vars).context("read the UEFI variables")?;
    let tidied = keys::tidy(&mut contents).unwrap_or(false);
    match keys::switch(&mut contents, on, lease.vm.windows.is_some()) {
        Ok(switched) if switched || tidied => lease.replace_vars(&contents),
        Ok(_) => Ok(()),
        // Without Secure Boot, the firmware can do with them what it wants.
        Err(error) if !on => {
            tracing::warn!("cannot read the UEFI variables: {error:#}");
            Ok(())
        }
        Err(error) => Err(error.context("cannot turn on Secure Boot in the UEFI variables")),
    }
}

/// The menu of the firmware can also turn Secure Boot on or off. The settings
/// show what is true after the VM has stopped.
fn note_secure_boot(lease: &mut Lease) -> Result<()> {
    let Some(vars) = lease.vars() else {
        return Ok(());
    };
    let security = Security {
        secure_boot: keys::is_on(&std::fs::read(vars)?)?,
        ..lease.vm.security()
    };
    lease.set_security(security)
}

/// Let the guest's root use the whole disk after the disk has grown. Returns
/// whether the guest has to extend its file system, which it has in use.
fn expand(lease: &mut Lease, disk: &Disk, args: Result<&str>) -> Result<bool> {
    use partition::Plan;
    let size = format!("The virtual disk now has {} GiB", lease.vm.disk_gib);
    let plan = args.and_then(|args| partition::plan(disk, args));
    if matches!(plan, Ok(Plan::Done) | Err(_)) {
        lease.vm.expand = false;
        lease.save()?;
    }
    let grow = matches!(plan, Ok(Plan::Change(_) | Plan::Guest));
    let note = match plan {
        Ok(Plan::Done) => return Ok(grow),
        Ok(Plan::Change(steps)) => {
            tracing::info!("extending the root partition");
            steps.iter().try_for_each(|step| step.apply(disk))?;
            return Ok(grow);
        }
        Ok(Plan::Guest) => format!(
            "{size} and its root partition was extended, but the guest did not extend its file system. BlueVM has asked it again. If df -h / still shows the old size, run this in the guest: sudo /usr/lib/systemd/systemd-growfs /"
        ),
        Ok(Plan::Hibernated) => format!(
            "{size}, but the guest is hibernated. BlueVM extends the root partition once the guest has been shut down completely."
        ),
        Err(reason) => format!(
            "{size}, but BlueVM did not extend the root partition: {reason:#}. The new space is at the end of the disk. Extend the partition and its file system inside the guest."
        ),
    };
    tracing::warn!("{note}");
    let _ = std::fs::write(lease.dir.join(ERROR), note);
    Ok(grow)
}

fn resume(
    lease: &mut Lease,
    sessions: &Sessions,
    reader: state::Reader<suspend::Saved>,
) -> Result<(Machine, Board, Origin)> {
    let iso = reader
        .state()
        .iso()
        .then(|| lease.vm.open_iso(&lease.vm.iso))
        .transpose()?;
    let drivers = match &lease.vm.windows {
        Some(windows) if reader.state().drivers() => {
            Some(bluevm_core::open_drivers(&windows.drivers)?)
        }
        _ => None,
    };
    let host = reader.state().host();
    let fw = lease.vm.firmware();
    let vars = lease.vars();
    let mut machine = Machine::with_features(
        lease.vm.memory_mib,
        lease.vm.cpus,
        lease.vm.resolution,
        host.pinned(&vcpu::Host::current()?),
        match (reader.state().hyper_v(), fw) {
            (Some(features), _) => Platform::HyperV(features),
            (None, Firmware::Uefi | Firmware::Bios) => Platform::Firmware(host.clocks()),
            (None, Firmware::Direct) => Platform::Direct,
        },
        fw,
    )?;
    machine.partition.suspend_time()?;
    let (saved, blobs) = reader.load(machine.image())?;
    let firmware = match fw {
        Firmware::Uefi => Some(firmware::Firmware::resume(
            &machine.ram,
            &vars.context("the VM has no UEFI variables")?,
            lease.tpm().as_deref(),
        )?),
        Firmware::Bios => Some(firmware::Firmware::resume_bios()),
        Firmware::Direct => None,
    };
    // Opening a disk can already change its file, so this comes last.
    let disk = lease.disk()?;
    let result = (|| {
        // A running guest cannot get another device.
        let shares = if saved.has_shares() {
            Some(sessions.shares.device(Sessions::wake(&machine))?)
        } else {
            sessions.shares.no_device();
            None
        };
        let ide_iso = lease.vm.ide && saved.iso();
        let scsi_iso = lease.vm.windows.is_none()
            && !lease.vm.ide
            && saved.iso()
            && (fw == Firmware::Bios || saved.has_dvd());
        let tray =
            (!scsi_iso && !ide_iso && saved.has_tray()).then(|| sessions.tray(lease, &machine));
        if tray.is_none() {
            sessions.discs.no_device();
        }
        let drives = match (&lease.vm.windows, tray) {
            (None, tray) if lease.vm.ide => Drives::Ide {
                iso: if ide_iso {
                    Some((
                        lease.vm.iso.clone(),
                        iso.context("missing IDE installer ISO")?,
                    ))
                } else {
                    None
                },
                tray,
                installing: ide_iso,
            },
            (None, Some(tray)) => Drives::VirtioAndTray(tray),
            (None, None) if scsi_iso => {
                Drives::VirtioAndIso(lease.vm.iso.clone(), iso.context("missing installer ISO")?)
            }
            (None, None) => Drives::Virtio(iso),
            (Some(_), tray) => Drives::Sata {
                tray,
                installing: iso.is_some(),
                dvds: discs(iso, drivers, lease.vm.security(), fw == Firmware::Uefi)?,
            },
        };
        let mut board = sessions.board(lease, &machine, disk, drives, shares)?;
        if saved.has_memory() {
            board.pci.memory = sessions.memory(&lease.vm, &machine)?;
        }
        if let Some(firmware) = firmware {
            sessions.use_firmware(&lease.vm, &mut board, &machine, firmware);
        }
        let origin = suspend::restore(&machine, &mut board, lease, saved, blobs)?;
        Ok((board, origin))
    })();
    match result {
        Ok((board, origin)) => Ok((machine, board, origin)),
        Err(error) => {
            // The guest did not run, so its state still fits this disk.
            if lease.vm.suspended.is_some() {
                lease.renew_suspended()?;
            }
            Err(error)
        }
    }
}

/// A panic in one request must not take the VM or its suspend with it.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// How long a change waits for each part of the running VM.
const EDIT_TIME: Duration = Duration::from_secs(10);

/// Send a message to a device's thread and wait for its answer. Returns nothing
/// if the thread has ended, because the guest stops or restarts.
fn ask<T, R>(
    worker: &async_channel::Sender<T>,
    message: impl FnOnce(SyncSender<R>) -> T,
) -> Result<Option<R>> {
    let started = Instant::now();
    let (reply, answer) = sync_channel(1);
    let mut message = message(reply);
    while let Err(error) = worker.try_send(message) {
        message = match error {
            async_channel::TrySendError::Closed(_) => return Ok(None),
            async_channel::TrySendError::Full(message) => message,
        };
        ensure!(started.elapsed() < EDIT_TIME, "no answer in time");
        std::thread::sleep(Duration::from_millis(5));
    }
    match answer.recv_timeout(EDIT_TIME.saturating_sub(started.elapsed())) {
        Ok(answer) => Ok(Some(answer)),
        Err(RecvTimeoutError::Disconnected) => Ok(None),
        Err(RecvTimeoutError::Timeout) => bail!("no answer in time"),
    }
}

/// Change the VM that `run` works on with the same sessions. Returns a sentence
/// about what the guest does not see yet, if anything.
pub fn edit(
    lease: &Mutex<Lease>,
    network: &NetworkSession,
    shares: &ShareSession,
    discs: &DiscSession,
    edit: Edit,
) -> Result<Option<String>> {
    let started = Instant::now();
    let mut lease = loop {
        match lease.try_lock() {
            Ok(lease) => break lease,
            Err(TryLockError::Poisoned(lease)) => break lease.into_inner(),
            Err(TryLockError::WouldBlock) => (),
        }
        ensure!(
            started.elapsed() < EDIT_TIME,
            "the VM is still starting or being saved. Try again later"
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    if lease.vm.suspended.is_some() {
        return Err(InventoryError::Suspended.into());
    }
    let force = match edit {
        Edit::Disc { force, .. } => Some(force),
        _ => None,
    };
    let vm = lease.vm.edited(edit, &lease.dir)?;
    ensure!(
        (vm.network.mode, &vm.network.joined) == (lease.vm.network.mode, &lease.vm.network.joined),
        NETWORK_NEEDS_STOP
    );
    let ports = network.prepare(&vm.network.forwards)?;
    let folders = shares.prepare(&vm.shares)?;
    let mut disc = None;
    if let Some(force) = force {
        disc = discs.prepare(vm.disc.as_deref())?;
        // The guest can refuse this, so it comes before the configuration.
        discs.eject(force)?;
    }
    lease.commit(vm)?;
    // There is no way back from here, and the next boot gets everything.
    let changes = [
        network.commit(ports),
        shares.commit(folders),
        discs.insert(disc),
    ];
    let errors: Vec<_> = changes
        .into_iter()
        .filter_map(Result::err)
        .map(|error| {
            tracing::warn!(?error, "the guest does not see a change yet");
            format!("{error:#}")
        })
        .collect();
    Ok((!errors.is_empty()).then(|| {
        let reasons = errors.join(", and ");
        format!("The change applies when the guest restarts, because {reasons}.")
    }))
}

fn percent(done: u64, total: u64) -> u32 {
    (done * 100 / total.max(1)) as u32
}

/// `lease` is only locked while the guest does not run, so that `edit` can
/// change the VM.
#[allow(clippy::too_many_arguments)]
pub fn run(
    lease: &Mutex<Lease>,
    network: &NetworkSession,
    audio: &AudioSession,
    shares: &ShareSession,
    discs: &DiscSession,
    clipboard: &ClipboardSession,
    rx: &Receiver<Input>,
    display: &DisplayState,
    present: impl FnMut(u32, u32, Option<Rect>, &mut Vec<u8>),
    present_cursor: impl FnMut(CursorUpdate),
    ready: impl FnMut(Started),
) -> Result<Exit> {
    let (ejected, discs_out) = mpsc::channel();
    let sessions = Sessions {
        network,
        audio,
        shares,
        discs,
        ejected,
        clipboard,
        display,
    };
    std::thread::scope(|scope| {
        scope.spawn(|| discs.note_ejected(lease, discs_out));
        run_guest(lease, sessions, rx, present, present_cursor, ready)
    })
}

fn run_guest(
    lease: &Mutex<Lease>,
    sessions: Sessions,
    rx: &Receiver<Input>,
    mut present: impl FnMut(u32, u32, Option<Rect>, &mut Vec<u8>),
    mut present_cursor: impl FnMut(CursorUpdate),
    mut ready: impl FnMut(Started),
) -> Result<Exit> {
    let display = sessions.display;
    const REFUSED: &str = "cannot resume the VM, which stays suspended";
    let mut guard = lock(lease);
    let saved = suspend::open(&mut guard).context(REFUSED)?;
    let resumed = saved.is_some();
    let (mut machine, mut board, origin) = match saved {
        Some(reader) => resume(&mut guard, &sessions, reader).context(REFUSED)?,
        None => boot(&mut guard, &sessions)?,
    };
    let vm = &guard.vm;
    tracing::info!(id=%vm.id,resumed,installed=vm.installed,firmware=%vm.firmware(),cpus=machine.cpus,display=?vm.display,shares=vm.shares.len(),clipboard=?vm.clipboard,"starting VM");
    drop(guard);
    // Let the console open with the picture and size that the guest left.
    if resumed && let Some(gpu) = board.pci.gpu.as_mut().filter(|g| g.activated()) {
        let mut frame = Vec::new();
        if let Some((w, h, changed)) = gpu.take_frame(&mut frame) {
            display.gpu_ready.store(true, Ordering::Release);
            present(w, h, Some(changed), &mut frame);
        }
    }
    let mut started = Started::New;
    let mut key = None;
    let result = loop {
        if key.is_none() {
            // Without one, a suspend tries it again.
            key = Key::create()
                .inspect_err(|error| tracing::warn!("no key for the memory: {error:#}"))
                .ok();
        }
        let (exit, stopped) = cpu::run(
            &machine,
            board,
            rx,
            display,
            &mut present,
            &mut present_cursor,
            &mut || ready(started),
        )?;
        board = stopped;
        let mut lease = match exit {
            Exit::Suspended | Exit::Snapshot => lock(lease),
            Exit::Off | Exit::Reboot => break exit,
            Exit::Trim => {
                if let Some(memory) = &mut board.pci.memory {
                    memory.trim();
                }
                started = Started::Paused;
                continue;
            }
        };
        let began = Instant::now();
        let wake = Sessions::wake(&machine);
        let saver = Saver {
            machine: &mut machine,
            board: &mut board,
            lease: &mut lease,
            origin: &origin,
            key: &mut key,
            wake,
        };
        if exit == Exit::Snapshot {
            started = Started::Snapshot;
            let request = std::mem::replace(&mut *lock(&display.snapshot), LiveSnapshot::Saving(0));
            let LiveSnapshot::Requested(name) = request else {
                *lock(&display.snapshot) = request;
                continue;
            };
            let progress = |done, total| {
                *lock(&display.snapshot) = LiveSnapshot::Saving(percent(done, total));
            };
            let (result, suspended) = saver.snapshot(name, &progress)?;
            let elapsed = began.elapsed();
            *lock(&display.snapshot) = match result {
                Ok(snapshot) => {
                    tracing::info!(name = snapshot.name, ?elapsed, "saved a snapshot");
                    LiveSnapshot::Done
                }
                Err(error) => {
                    tracing::error!(?error, "could not save a snapshot");
                    LiveSnapshot::Failed(format!("{error:#}"))
                }
            };
            if let Some(error) = suspended {
                tracing::error!(?error, "the VM cannot continue");
                let _ = std::fs::write(
                    lease.dir.join(ERROR),
                    format!(
                        "The VM is suspended, because it could not continue after its memory was saved. {error:#}"
                    ),
                );
                return Ok(Exit::Suspended);
            }
        } else {
            started = Started::NotSuspended;
            display.cancel_snapshot("The VM is being suspended");
            display.suspending.store(1, Ordering::Release);
            let saved = saver.suspend(&|done, total| {
                let percent = percent(done, total);
                display.suspending.store(1 + percent, Ordering::Release);
            })?;
            display.suspending.store(0, Ordering::Release);
            match saved {
                Ok(bytes) => {
                    // An earlier attempt may have failed.
                    let _ = std::fs::remove_file(lease.dir.join(ERROR));
                    tracing::info!(bytes, elapsed=?began.elapsed(), "suspended VM");
                    return Ok(Exit::Suspended);
                }
                Err(error) => {
                    tracing::error!(?error, "could not suspend VM");
                    let _ = std::fs::write(
                        lease.dir.join(ERROR),
                        format!("Could not suspend the VM, so it continues to run. {error:#}"),
                    );
                }
            }
        }
        if let Some(serial) = &mut board.pci.serial {
            serial.continued();
        }
    };
    display.tablet_ready.store(false, Ordering::Release);
    display.gpu_ready.store(false, Ordering::Release);
    display.clipboard_ready.store(false, Ordering::Release);
    *lock(&display.no_picture) = NoPicture::Fine;
    display.cancel_requests();
    let has_tools = board
        .pci
        .serial
        .as_ref()
        .is_some_and(|s| s.agent_answered());
    board.close(&machine.ram)?;
    let mut lease = lock(lease);
    if let Err(error) = note_secure_boot(&mut lease) {
        tracing::warn!("cannot tell whether Secure Boot is on: {error:#}");
    }
    if let Some(windows) = lease.vm.windows.as_mut().filter(|w| has_tools && !w.ready) {
        // It has all drivers, so the next start needs no DVDs.
        windows.ready = true;
        lease.save()?;
    }
    Ok(result)
}

#[cfg(test)]
mod tests;
