//! Windows Hypervisor Platform backend.
mod agent;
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
mod partition;
mod pci;
mod rng;
mod serial;
mod share;
mod share_fs;
mod sound;
mod state;
mod suspend;
mod tablet;
mod topology;
mod udp;
mod vcpu;
mod vdagent;
mod virtio;
pub use agent::Reclaim;
use anyhow::{Context, Result, bail, ensure};
pub use audio::AudioSession;
use bluevm_core::{Desktop, Disk, DisplayMode, ERROR, Edit, InventoryError, LOG, Lease, Vm};
pub use clipboard::ClipboardSession;
use devices::Board;
use fs::Fs;
pub use gpu::Rect;
use ioapic::WhpInterruptSink;
use machine::Machine;
pub use machine::{doctor, smoke_test};
pub use net::NetworkSession;
pub use share::ShareSession;
use std::{
    fs::File,
    sync::{
        Arc, Mutex, MutexGuard, PoisonError, TryLockError,
        atomic::{AtomicBool, AtomicU32, Ordering},
        mpsc::{Receiver, RecvTimeoutError, SyncSender, sync_channel},
    },
    time::{Duration, Instant},
};
use suspend::Origin;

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
        /// DPI of the monitor that shows the guest.
        dpi: u32,
    },
    Shutdown,
    Suspend,
    Force,
    /// Free the disk space that the guest does not use. The answer is in
    /// `DisplayState::reclaim`.
    Reclaim,
}
#[derive(Debug, Copy, Clone, PartialEq)]
pub enum Exit {
    Off,
    Reboot,
    Suspended,
}

/// Host resources that outlive a guest reboot.
struct Sessions<'a> {
    network: &'a NetworkSession,
    audio: &'a AudioSession,
    shares: &'a ShareSession,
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
        iso: Option<File>,
        shares: Option<Fs>,
    ) -> Result<Board> {
        let wake = Self::wake(machine);
        let sink = Arc::new(WhpInterruptSink(machine.partition.clone()));
        let gpu = (lease.vm.display == DisplayMode::Gpu).then(|| {
            let replug = lease.vm.desktop() == Some(Desktop::Kde);
            gpu::Gpu::new(lease.vm.resolution, self.dpi(&lease.vm), replug)
        });
        let pci = pci::Pci::new(
            disk,
            iso,
            self.network.adapter(wake.clone())?,
            self.audio.device()?,
            shares,
            gpu,
            self.clipboard.device(wake.clone())?,
            machine.cpus,
            wake,
        )?;
        let serial = File::options()
            .create(true)
            .append(true)
            .open(lease.dir.join(LOG))?;
        Ok(Board::new(pci, serial, sink))
    }
}

fn boot(lease: &mut Lease, sessions: &Sessions) -> Result<(Machine, Board, Origin)> {
    let disk = Arc::new(lease.disk()?);
    if lease.vm.expand {
        partition::restore(&disk)?;
    }
    let (boot, iso) = match boot::installed(&disk, lease.vm.installer_id)? {
        boot::Installed::System(mut b) => {
            // The note from an earlier attempt no longer applies.
            let _ = std::fs::remove_file(lease.dir.join(ERROR));
            if !lease.vm.installed {
                lease.vm.installed = true;
                lease.save()?;
            }
            if lease.vm.expand {
                expand(lease, &disk, &mut b.args)?;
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
    #[cfg(test)]
    let boot = boot::Boot {
        args: tests::ARGS.with_borrow(|more| format!("{} {more}", boot.args)),
        ..boot
    };
    let disk = Arc::into_inner(disk).context("boot reader still holds the disk")?;
    let origin = Origin {
        host: vcpu::Host::current()?,
        iso: iso.is_some(),
    };
    let machine = Machine::new(lease.vm.memory_mib, lease.vm.cpus, lease.vm.resolution)?;
    let shares = sessions.shares.device(Sessions::wake(&machine))?;
    let board = sessions.board(lease, &machine, disk, iso, Some(shares))?;
    boot::load(&machine, &boot, lease.vm.display, sessions.dpi(&lease.vm))?;
    Ok((machine, board, origin))
}

/// Let the guest's root use the whole disk after the disk has grown. Kernel
/// arguments ask the guest to extend its file system, which it has in use.
fn expand(lease: &mut Lease, disk: &Disk, args: &mut String) -> Result<()> {
    use partition::Plan;
    let size = format!("The virtual disk now has {} GiB", lease.vm.disk_gib);
    let plan = partition::plan(disk, args);
    if matches!(plan, Ok(Plan::Done) | Err(_)) {
        lease.vm.expand = false;
        lease.save()?;
    }
    if matches!(plan, Ok(Plan::Change(_) | Plan::Guest)) {
        args.push_str(" systemd.wants=systemd-growfs-root.service");
    }
    let note = match plan {
        Ok(Plan::Done) => return Ok(()),
        Ok(Plan::Change(steps)) => {
            tracing::info!("extending the root partition");
            return steps.iter().try_for_each(|step| step.apply(disk));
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
    Ok(())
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
    let host = reader.state().host();
    let mut machine = Machine::with_features(
        lease.vm.memory_mib,
        lease.vm.cpus,
        lease.vm.resolution,
        host.pinned(&vcpu::Host::current()?),
    )?;
    machine.partition.suspend_time()?;
    let (saved, blobs) = reader.load(machine.image())?;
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
        let mut board = sessions.board(lease, &machine, disk, iso, shares)?;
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
            "the VM is still starting or being suspended. Try again later"
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    if lease.vm.suspended.is_some() {
        return Err(InventoryError::Suspended.into());
    }
    let vm = lease.vm.edited(edit, &lease.dir)?;
    ensure!(
        vm.network.mode == lease.vm.network.mode,
        "shut down the VM before you switch its network between NAT and Off"
    );
    let ports = network.prepare(&vm.network.forwards)?;
    let folders = shares.prepare(&vm.shares)?;
    let old = std::mem::replace(&mut lease.vm, vm);
    if let Err(error) = lease.save() {
        lease.vm = old;
        return Err(error);
    }
    // There is no way back from here, and the next boot gets everything.
    let errors: Vec<_> = [network.commit(ports), shares.commit(folders)]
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

/// `lease` is only locked while the guest does not run, so that `edit` can
/// change the VM.
#[allow(clippy::too_many_arguments)]
pub fn run(
    lease: &Mutex<Lease>,
    network: &NetworkSession,
    audio: &AudioSession,
    shares: &ShareSession,
    clipboard: &ClipboardSession,
    rx: &Receiver<Input>,
    display: &DisplayState,
    mut present: impl FnMut(u32, u32, Option<Rect>, &mut Vec<u8>),
    mut present_cursor: impl FnMut(CursorUpdate),
    mut ready: impl FnMut(),
) -> Result<Exit> {
    let sessions = Sessions {
        network,
        audio,
        shares,
        clipboard,
        display,
    };
    const REFUSED: &str = "cannot resume the VM, which stays suspended";
    let mut guard = lock(lease);
    let saved = suspend::open(&mut guard).context(REFUSED)?;
    let resumed = saved.is_some();
    let (mut machine, mut board, origin) = match saved {
        Some(reader) => resume(&mut guard, &sessions, reader).context(REFUSED)?,
        None => boot(&mut guard, &sessions)?,
    };
    let vm = &guard.vm;
    tracing::info!(id=%vm.id,resumed,installed=vm.installed,cpus=machine.cpus,display=?vm.display,shares=vm.shares.len(),clipboard=?vm.clipboard,"starting VM");
    drop(guard);
    // Let the console open with the picture and size that the guest left.
    if resumed && let Some(gpu) = board.pci.gpu.as_mut().filter(|g| g.activated()) {
        let mut frame = Vec::new();
        if let Some((w, h, changed)) = gpu.take_frame(&mut frame) {
            display.gpu_ready.store(true, Ordering::Release);
            present(w, h, Some(changed), &mut frame);
        }
    }
    let result = loop {
        let (exit, stopped) = cpu::run(
            &machine,
            board,
            rx,
            display,
            &mut present,
            &mut present_cursor,
            &mut ready,
        )?;
        board = stopped;
        if exit != Exit::Suspended {
            break exit;
        }
        let started = Instant::now();
        display.suspending.store(1, Ordering::Release);
        let mut lease = lock(lease);
        let saved = suspend::save(&mut machine, &mut board, &lease, &origin, &|done, total| {
            let percent = (done * 100 / total.max(1)) as u32;
            display.suspending.store(1 + percent, Ordering::Release);
        });
        match saved {
            Ok(bytes) => {
                board.pci.close().context("close system disk")?;
                lease.set_suspended(bytes)?;
                // An earlier attempt may have failed.
                let _ = std::fs::remove_file(lease.dir.join(ERROR));
                display.suspending.store(0, Ordering::Release);
                tracing::info!(bytes, elapsed=?started.elapsed(), "suspended VM");
                return Ok(Exit::Suspended);
            }
            Err(error) => {
                tracing::error!(?error, "could not suspend VM");
                let _ = std::fs::write(
                    lease.dir.join(ERROR),
                    format!("Could not suspend the VM, so it continues to run. {error:#}"),
                );
                display.suspending.store(0, Ordering::Release);
                board.pci.serial.correct_clock();
            }
        }
    };
    display.tablet_ready.store(false, Ordering::Release);
    display.gpu_ready.store(false, Ordering::Release);
    display.clipboard_ready.store(false, Ordering::Release);
    if let state @ Reclaim::Running = &mut *display.reclaim.lock().unwrap() {
        *state = Reclaim::Failed("The guest stopped or restarted first".into());
    }
    board.pci.close().context("close system disk")?;
    Ok(result)
}

#[cfg(test)]
mod tests;
