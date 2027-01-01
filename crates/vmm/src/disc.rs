//! The disc in the DVD drive of an installed VM. It can change while the VM
//! runs. The controller only sees messages, because the guest's thread owns it.
use crate::{
    ask, cdrom, lock,
    machine::Ram,
    storage::{AsyncBackend, BlockBackend, FlushPolicy},
};
use anyhow::{Context, Result, bail, ensure};
use async_channel::{Receiver, Sender, bounded};
use bluevm_core::{
    DISC_IN_USE, Disk, Lease, Vm, open_disc,
    windows::{self, Patch},
};
use serde::{Deserialize, Serialize};
use std::{
    fs::File,
    os::windows::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, SyncSender},
    },
    thread,
    time::{Duration, Instant},
};

/// How long the guest has to let go of a disc.
const EJECT_TIME: Duration = Duration::from_secs(4);

static NUMBER: AtomicU64 = AtomicU64::new(1);

/// Tells whether a file is still the disc that the guest knows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscId {
    path: PathBuf,
    size: u64,
    modified: u64,
}

pub struct Disc {
    pub id: DiscId,
    /// Tells the discs of a session apart, even if one comes twice.
    pub number: u64,
    pub file: File,
    pub patches: Vec<Patch>,
}

impl Disc {
    fn open(path: &Path) -> Result<Self> {
        let file = open_disc(path)?;
        let info = file.metadata()?;
        Ok(Self {
            id: DiscId {
                path: path.into(),
                size: info.len(),
                modified: info.last_write_time(),
            },
            number: NUMBER.fetch_add(1, Ordering::Relaxed),
            file,
            patches: Vec::new(),
        })
    }

    pub fn fixed(path: &Path, file: File) -> Result<Self> {
        let info = file.metadata()?;
        Ok(Self {
            id: DiscId {
                path: path.into(),
                size: info.len(),
                modified: info.last_write_time(),
            },
            number: 0,
            file,
            patches: Vec::new(),
        })
    }

    /// A disc whose sectors contain their own number.
    #[cfg(test)]
    pub fn test(number: u64, sectors: u32) -> Self {
        let id = DiscId {
            path: number.to_string().into(),
            size: sectors.into(),
            modified: 0,
        };
        let data: Vec<u8> = (0..sectors)
            .flat_map(|i| [i as u8 ^ number as u8; cdrom::SECTOR])
            .collect();
        let mut file = tempfile::tempfile().unwrap();
        std::io::Write::write_all(&mut file, &data).unwrap();
        Self {
            id,
            number,
            file,
            patches: Vec::new(),
        }
    }
}

/// A drive and both ends of its link.
#[cfg(test)]
pub fn test_tray(disc: Option<Disc>) -> (Tray, Sender<Command>, mpsc::Receiver<u64>) {
    let (sender, commands) = bounded(4);
    let (ejected, ejections) = mpsc::channel();
    let link = Link {
        commands,
        ejected,
        wake: Arc::new(|| ()),
    };
    (Tray { disc, link }, sender, ejections)
}

pub enum Command {
    /// The drive must be empty.
    Insert(Disc, SyncSender<Result<()>>),
    Eject {
        /// Do not wait for the guest.
        force: bool,
        /// Ask the guest to let go of the disc.
        request: bool,
        /// Whether the drive is empty.
        reply: SyncSender<bool>,
    },
}

/// Connects the drive of one boot with the session.
#[derive(Clone)]
pub struct Link {
    pub commands: Receiver<Command>,
    /// Gets the number of a disc that the guest has ejected.
    pub ejected: mpsc::Sender<u64>,
    pub wake: Arc<dyn Fn() + Send + Sync>,
}

/// A drive whose disc can change.
pub struct Tray {
    pub disc: Option<Disc>,
    pub link: Link,
}

/// Holds the drive across guest reboots.
pub struct DiscSession {
    guest: Mutex<Guest>,
    /// The next boot starts from the disc.
    start: AtomicBool,
    /// Number of the disc that is or was last in the drive.
    last: AtomicU64,
}

enum Guest {
    /// The drive of the current boot, if the guest runs.
    Drive(Option<Sender<Command>>),
    /// The guest was suspended by an older version, or it installs its system.
    NoDevice,
}

impl DiscSession {
    /// `start` only applies to the first boot.
    pub fn new(start: bool) -> Self {
        Self {
            guest: Mutex::new(Guest::Drive(None)),
            start: start.into(),
            last: 0.into(),
        }
    }

    /// Whether this boot starts from the disc.
    pub(crate) fn take_start(&self) -> bool {
        self.start.swap(false, Ordering::AcqRel)
    }

    /// The drive for a new boot or a resumed guest. The VM is still useful
    /// without its disc. The second value then says why the drive is empty.
    pub(crate) fn tray(
        &self,
        vm: &Vm,
        ejected: mpsc::Sender<u64>,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> (Tray, Option<String>) {
        let disc = vm.disc.as_deref().map(Disc::open).transpose();
        let (disc, note) = match disc {
            Ok(disc) => (disc, None),
            Err(error) => {
                let note = format!(
                    "The DVD drive is empty, because BlueVM cannot use its disc. {error:#}"
                );
                tracing::warn!("{note}");
                (None, Some(note))
            }
        };
        self.last
            .store(disc.as_ref().map_or(0, |d| d.number), Ordering::Release);
        let (sender, commands) = bounded(4);
        *lock(&self.guest) = Guest::Drive(Some(sender));
        let link = Link {
            commands,
            ejected,
            wake,
        };
        (Tray { disc, link }, note)
    }

    pub(crate) fn no_device(&self) {
        *lock(&self.guest) = Guest::NoDevice;
    }

    /// Find out whether a disc can be used, before anything changes.
    pub(crate) fn prepare(&self, path: Option<&Path>) -> Result<Option<Disc>> {
        path.map(Disc::open).transpose()
    }

    /// Empty the drive. A guest that uses the disc can take a moment.
    pub(crate) fn eject(&self, force: bool) -> Result<()> {
        let drive = match &*lock(&self.guest) {
            Guest::Drive(Some(drive)) => drive.clone(),
            _ => return Ok(()),
        };
        let started = Instant::now();
        let mut request = true;
        loop {
            let empty = ask(&drive, |reply| Command::Eject {
                force,
                request,
                reply,
            });
            // Without an answer the guest restarts, and gets another drive.
            if empty.context("the DVD drive is busy")?.unwrap_or(true) {
                return Ok(());
            }
            request = false;
            ensure!(started.elapsed() < EJECT_TIME, DISC_IN_USE);
            thread::sleep(Duration::from_millis(100));
        }
    }

    /// Put a disc into the empty drive. After an error the next boot of the
    /// guest still gets it.
    pub(crate) fn insert(&self, disc: Option<Disc>) -> Result<()> {
        let Some(disc) = disc else {
            return Ok(());
        };
        let drive = match &*lock(&self.guest) {
            Guest::Drive(None) => return Ok(()),
            Guest::Drive(Some(drive)) => drive.clone(),
            Guest::NoDevice => bail!("the guest started without a DVD drive"),
        };
        self.last.store(disc.number, Ordering::Release);
        ask(&drive, |reply| Command::Insert(disc, reply))
            .context("the DVD drive is busy")?
            .unwrap_or(Ok(()))
    }

    /// Forget the discs that the guest ejects itself, until the guest has
    /// stopped.
    pub(crate) fn note_ejected(&self, lease: &Mutex<Lease>, ejected: mpsc::Receiver<u64>) {
        for number in ejected {
            let mut lease = lock(lease);
            // Somebody can have inserted another one in the meantime.
            if number != self.last.load(Ordering::Acquire) || lease.vm.disc.is_none() {
                continue;
            }
            let mut vm = lease.vm.clone();
            vm.disc = None;
            if let Err(error) = lease.commit(vm) {
                tracing::warn!("cannot save that the drive is empty: {error:#}");
            }
        }
    }
}

/// A drive that takes commands from the host.
pub trait Drive {
    fn tray(&mut self) -> &mut cdrom::Tray;
    fn has_disc(&self) -> bool;
    /// Put a disc into the empty drive. The guest does not know yet.
    fn load(&mut self, disc: Disc, wake: Arc<dyn Fn() + Send + Sync>) -> Result<()>;
    /// Take the disc out. Commands that still wait for data fail.
    fn remove(&mut self, ram: &Ram) -> Result<()>;
}

/// Do what the host asks for. Returns whether commands of the guest can have
/// ended.
pub fn handle<D: Drive>(drive: &mut D, link: fn(&D) -> &Link, ram: &Ram) -> Result<bool> {
    let mut any = false;
    while let Ok(command) = link(drive).commands.try_recv() {
        match command {
            Command::Insert(disc, reply) => {
                let wake = link(drive).wake.clone();
                let loaded = drive.load(disc, wake);
                if loaded.is_ok() {
                    drive.tray().insert();
                }
                let _ = reply.send(loaded);
            }
            Command::Eject {
                force,
                request,
                reply,
            } => {
                let mut removed = Ok(());
                if drive.has_disc() && (force || !drive.tray().locked) {
                    any = true;
                    removed = drive.remove(ram);
                } else if request && drive.has_disc() {
                    drive.tray().request();
                }
                let _ = reply.send(!drive.has_disc());
                removed?;
            }
        }
    }
    Ok(any)
}

/// Number of sectors, and the worker that reads them.
pub fn open_dvd(
    file: File,
    wake: Arc<dyn Fn() + Send + Sync>,
) -> Result<(u32, Box<dyn BlockBackend>)> {
    let disc = Disk::raw(file)?;
    let sectors = disc.capacity() / cdrom::SECTOR as u64;
    let sectors = u32::try_from(sectors).context("ISO too large")?;
    let backend = AsyncBackend::spawn(disc, true, FlushPolicy::Durable, wake)?;
    Ok((sectors, Box::new(backend)))
}

/// Bytes that let a Windows disc start without a key press.
pub(crate) fn patches(file: &File) -> Vec<Patch> {
    windows::boot_without_prompt(file).unwrap_or_else(|error| {
        tracing::warn!("the DVD can ask for a key press: {error:#}");
        Vec::new()
    })
}
