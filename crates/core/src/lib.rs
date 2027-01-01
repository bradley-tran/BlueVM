//! Shared, per-user BlueVM inventory. A file lock, never a saved PID, owns a VM.
mod archive;
pub mod bootcfg;
mod cloning;
pub mod control;
pub use cloning::{CLONE_WARNING, CloneOptions, Progress};
mod disk;
pub use disk::Disk;
mod edit;
pub use edit::{DISC_IN_USE, Edit, Join, NETWORK_NEEDS_STOP};
mod firmware;
pub use firmware::{Firmware, SECURITY_NEEDS_UEFI, Security, TPM_OFF_WARNING, Uefi};
mod grow;
pub use grow::{host_bytes, size_label};
pub mod secret;
mod snapshot;
pub use snapshot::{MAX_DEPTH, SNAPSHOT_WARNING, Snapshot, Storage, validate_snapshot_name};
mod installer;
pub mod iso;
pub mod links;
mod members;
pub use members::{
    ALONE, DOMAIN, GATEWAY, Joined, MEMBERS, Member, SUBNET, mac, members, networks,
    validate_network_name,
};
mod network;
mod pipeline;
mod share;
mod suspend;
mod tpm;
mod transfer;
mod udf;
pub mod windows;
use anyhow::{Context, Result, anyhow, bail, ensure};
pub use installer::{
    Candidate, CustomIso, Detected, INSTALLERS, Installer, InstallerId, NEEDS_BIOS,
    NEEDS_BIOS_ONLY, NEEDS_DIRECT, NEEDS_UEFI, NEEDS_UEFI_FOR_BIOS, UNVERIFIED_WARNING,
    check_start, detect_iso, open_disc, open_drivers,
};
pub use network::{Forward, LAN_NOTE, Network, NetworkMode, PRIVATE_NEEDS_NETWORK, Protocol};
use serde::{Deserialize, Serialize};
pub use share::{
    GUEST_SHARE_ROOT, MAX_SHARES, SHARE_TAG, ShareAccess, SharedFolder, suggest_share_name,
    validate_share_name, validate_shares,
};
use std::{
    fs::{self, File, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
};
pub use suspend::{DISCARD_WARNING, ENCRYPTED_STATE, Memory, Suspended};
pub use tpm::{TPM_MEMORY, TpmFile};
pub use transfer::{EXPORT_NOTE, EXTENSION, ExportFile, Exported, export_warning, free_space};
pub use uuid::Uuid;
pub use windows::Windows;
use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessAffinityMask};
/// Version of the configuration of a VM that uses everything there is.
const NEWEST_VERSION: u32 = 8;
pub const DISK: &str = "disk.raw";
pub const LOG: &str = "serial.log";
pub const ERROR: &str = "last-error.txt";
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Resolution {
    #[default]
    #[serde(rename = "1280x720")]
    Hd,
    #[serde(rename = "1600x900")]
    HdPlus,
    #[serde(rename = "1920x1080")]
    FullHd,
}

impl Resolution {
    pub const ALL: [Self; 3] = [Self::Hd, Self::HdPlus, Self::FullHd];

    pub fn dimensions(self) -> (usize, usize) {
        match self {
            Self::Hd => (1280, 720),
            Self::HdPlus => (1600, 900),
            Self::FullHd => (1920, 1080),
        }
    }
}
impl std::fmt::Display for Resolution {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (width, height) = self.dimensions();
        write!(f, "{width}x{height}")
    }
}
impl std::str::FromStr for Resolution {
    type Err = &'static str;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|r| r.to_string() == s)
            .ok_or("choose 1280x720, 1600x900 or 1920x1080")
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DisplayMode {
    #[default]
    Gpu,
    Framebuffer,
}

impl DisplayMode {
    pub const ALL: [Self; 2] = [Self::Gpu, Self::Framebuffer];
    // v0.1–v0.8 VMs had no virtio-gpu device. Only new v0.9+ VMs default to Gpu.
    pub fn framebuffer() -> Self {
        Self::Framebuffer
    }
}

impl std::fmt::Display for DisplayMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Gpu => "Virtio GPU",
            Self::Framebuffer => "Software framebuffer",
        })
    }
}

impl std::str::FromStr for DisplayMode {
    type Err = &'static str;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "gpu" => Ok(Self::Gpu),
            "framebuffer" => Ok(Self::Framebuffer),
            _ => Err("expected gpu or framebuffer"),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AudioMode {
    #[default]
    On,
    Off,
}

impl AudioMode {
    pub const ALL: [Self; 2] = [Self::On, Self::Off];
    // v0.1–v0.5 VMs had no sound device. Only new v0.6+ VMs default to On.
    pub fn off() -> Self {
        Self::Off
    }
}

impl std::fmt::Display for AudioMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::On => "On",
            Self::Off => "Off",
        })
    }
}

impl std::str::FromStr for AudioMode {
    type Err = &'static str;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "on" => Ok(Self::On),
            "off" => Ok(Self::Off),
            _ => Err("expected on or off"),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ClipboardMode {
    #[default]
    Bidirectional,
    HostToGuest,
    GuestToHost,
    Off,
}

impl ClipboardMode {
    pub const ALL: [Self; 4] = [
        Self::Bidirectional,
        Self::HostToGuest,
        Self::GuestToHost,
        Self::Off,
    ];
    // v0.1–v0.9 VMs had no virtio-serial clipboard device. Only new v0.10+ VMs default to Bidirectional.
    pub fn off() -> Self {
        Self::Off
    }
    pub fn is_enabled(self) -> bool {
        self != Self::Off
    }
    pub fn allows_host_to_guest(self) -> bool {
        matches!(self, Self::Bidirectional | Self::HostToGuest)
    }
    pub fn allows_guest_to_host(self) -> bool {
        matches!(self, Self::Bidirectional | Self::GuestToHost)
    }
}

impl std::fmt::Display for ClipboardMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Bidirectional => "Bidirectional",
            Self::HostToGuest => "Host to guest",
            Self::GuestToHost => "Guest to host",
            Self::Off => "Off",
        })
    }
}

impl std::str::FromStr for ClipboardMode {
    type Err = &'static str;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "bidirectional" => Ok(Self::Bidirectional),
            "host-to-guest" => Ok(Self::HostToGuest),
            "guest-to-host" => Ok(Self::GuestToHost),
            "off" => Ok(Self::Off),
            _ => Err("expected bidirectional, host-to-guest, guest-to-host or off"),
        }
    }
}

const NEEDS_AUDIO: &str = "The microphone needs audio. Turn it on as well.";

/// Creation can omit memory to use the verified installer default. Settings
/// always carry an explicit amount of memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Resources<M = u32> {
    pub cpus: u32,
    pub memory_mib: M,
    pub display: DisplayMode,
    pub resolution: Resolution,
    pub audio: AudioMode,
    /// Missing in snapshots from before v0.26.
    #[serde(default)]
    pub microphone: bool,
    pub clipboard: ClipboardMode,
}

pub const DEFAULT_CPUS: u32 = 2;
pub const MAX_CPUS: u32 = 8;

fn legacy_cpus() -> u32 {
    1
}

pub fn cpu_warning(cpus: u32) -> Option<String> {
    // On Windows available_parallelism can count CPUs outside the affinity
    // mask inherited by the runner. A multi-group process may have no mask.
    let (mut process, mut system) = (0, 0);
    // SAFETY: both outputs are writable and the pseudo-handle is always valid.
    let ok = unsafe { GetProcessAffinityMask(GetCurrentProcess(), &mut process, &mut system) };
    let host = if ok != 0 && process != 0 {
        process.count_ones() as usize
    } else {
        std::thread::available_parallelism().ok()?.get()
    };
    cpu_warning_for(cpus, host)
}

fn cpu_warning_for(cpus: u32, host: usize) -> Option<String> {
    (cpus as usize > host).then(|| {
        let suffix = if host == 1 { "" } else { "s" };
        format!("This VM requests {cpus} vCPUs. BlueVM can use {host} logical processor{suffix} on this host. Performance may suffer.")
    })
}

#[derive(Debug, thiserror::Error)]
pub enum InventoryError {
    #[error("VM is busy or running")]
    Busy,
    #[error("no VM named {0}")]
    Missing(String),
    #[error("a VM named {0} already exists")]
    Duplicate(String),
    #[error("the VM is suspended. Resume it and shut it down, or discard its saved state first")]
    Suspended,
    #[error("canceled")]
    Canceled,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Vm {
    pub version: u32,
    pub id: Uuid,
    pub name: String,
    #[serde(default = "legacy_cpus")]
    pub cpus: u32,
    pub memory_mib: u32,
    #[serde(default = "DisplayMode::framebuffer")]
    pub display: DisplayMode,
    #[serde(default)]
    pub resolution: Resolution,
    #[serde(default = "AudioMode::off")]
    pub audio: AudioMode,
    /// Whether the guest can record from the host's microphone.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub microphone: bool,
    #[serde(default = "ClipboardMode::off")]
    pub clipboard: ClipboardMode,
    pub disk_gib: u32,
    pub iso: PathBuf,
    #[serde(default)]
    pub installer_id: InstallerId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_iso: Option<CustomIso>,
    pub installed: bool,
    /// Without this, BlueVM starts the kernel itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uefi: Option<Uefi>,
    /// Start with legacy BIOS firmware (SeaBIOS).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub bios: bool,
    /// Use legacy PCI-IDE (PIIX3) drives instead of virtio-blk/scsi (BIOS only).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ide: bool,
    /// BSD guest (FreeBSD/GhostBSD, OpenBSD, NetBSD): uses HD Audio, Bochs framebuffer,
    /// and a `virtio-scsi` installer CD-ROM.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub bsd: bool,
    /// Without this, the guest is Linux.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub windows: Option<Windows>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub storage: Option<Storage>,
    #[serde(default = "Network::offline")]
    pub network: Network,
    #[serde(default)]
    pub shares: Vec<SharedFolder>,
    /// The ISO in the DVD drive of an installed VM.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disc: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suspended: Option<Suspended>,
    /// The guest has not yet used all of its enlarged disk.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub expand: bool,
    /// Start the VM again after the next sign-in if the end of the session
    /// suspended it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub resume_after_sign_in: bool,
}
pub fn validate_name(name: &str) -> Result<()> {
    ensure!(!name.is_empty(), "Enter a VM name.");
    ensure!(name.len() <= 64, "Choose a shorter name (up to 64 bytes).");
    ensure!(
        name.trim() == name
            && !name.chars().any(char::is_control)
            && !name.starts_with('-')
            && name.parse::<Uuid>().is_err(),
        "Avoid leading dashes, surrounding spaces, control characters and UUIDs."
    );
    Ok(())
}

/// A desktop that needs special care when the console changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Desktop {
    Gnome,
    Kde,
}
impl Vm {
    /// The desktop of the installation image, unless it needs no special care.
    /// Images outside the catalog only have their volume label to tell.
    pub fn desktop(&self) -> Option<Desktop> {
        let label = match (self.installer_id, &self.custom_iso) {
            (InstallerId::Ubuntu | InstallerId::Fedora, _) => return Some(Desktop::Gnome),
            (_, Some(custom)) => custom.label.to_lowercase(),
            _ => return None,
        };
        // Debian Live only names the desktop as in `d-live 13.8.0 kd amd64`.
        let has = |names: &[&str]| names.iter().any(|name| label.contains(name));
        if has(&["kde", "plasma", "kubuntu", "neon", " kd "]) {
            Some(Desktop::Kde)
        } else if has(&["gnome", "fedora-ws", " gn "]) || label.starts_with("ubuntu ") {
            Some(Desktop::Gnome)
        } else {
            None
        }
    }
    pub fn guest_name(&self) -> &str {
        match (self.installer_id.image(), &self.custom_iso) {
            (Some(image), _) => image.name,
            (None, Some(custom)) => &custom.label,
            (None, None) => "Linux",
        }
    }
    /// Why the guest can need more than this VM has.
    pub fn resource_warning(&self) -> Option<&'static str> {
        let (cpus, memory, disk) = (self.cpus, self.memory_mib, self.disk_gib);
        match self.windows {
            Some(_) if self.guest_name() == "Windows 11" => windows::warning(cpus, memory, disk),
            Some(_) => None,
            None => self.installer_id.warning(cpus, memory, disk),
        }
    }
    /// What to do before installing from an unverified image.
    pub fn image_warning(&self) -> Option<&'static str> {
        (self.custom_iso.is_some() && !self.installed).then_some(match self.windows {
            Some(_) => windows::IMAGE_WARNING,
            None => UNVERIFIED_WARNING,
        })
    }
    /// The microphone is a part of the sound device.
    pub fn has_microphone(&self) -> bool {
        self.microphone && self.audio == AudioMode::On
    }
    /// Whether this guest uses Intel HD Audio (`8086:293e`) instead of virtio-sound.
    pub fn uses_hda(&self) -> bool {
        self.windows.is_some() || self.ide || self.bsd
    }
    pub fn resources(&self) -> Resources {
        Resources {
            cpus: self.cpus,
            memory_mib: self.memory_mib,
            display: self.display,
            resolution: self.resolution,
            audio: self.audio,
            microphone: self.microphone,
            clipboard: self.clipboard,
        }
    }
    fn set_resources(&mut self, resources: Resources) {
        Resources {
            cpus: self.cpus,
            memory_mib: self.memory_mib,
            display: self.display,
            resolution: self.resolution,
            audio: self.audio,
            microphone: self.microphone,
            clipboard: self.clipboard,
        } = resources;
    }
    /// Open an ISO after checking that it is this VM's installation image.
    pub fn open_iso(&self, path: &Path) -> Result<File> {
        installer::open_iso(path, self.installer_id, self.custom_iso.as_ref())
    }
    /// The oldest configuration version with everything that this VM uses.
    fn needed_version(&self) -> u32 {
        let mut security = self
            .snapshots()
            .iter()
            .filter_map(|s| s.uefi)
            .chain(self.uefi)
            .map(|uefi| uefi.security());
        match (self.uefi, &self.storage) {
            _ if self.bios || self.bsd => NEWEST_VERSION,
            // An older version would give a private VM access to the internet.
            _ if self.uses_networks() => 7,
            (_, Some(storage)) if storage.origin.is_some() => 6,
            _ if security.any(|security| security != Security::default()) => 5,
            _ if self.windows.is_some() => 4,
            (Some(_), _) => 3,
            (None, Some(_)) => 2,
            (None, None) => 1,
        }
    }
    fn validate(&self) -> Result<()> {
        // Older versions of BlueVM must not start a VM without its firmware.
        ensure!(
            self.version == self.needed_version(),
            "unsupported VM configuration version or missing storage metadata"
        );
        if let Some(storage) = &self.storage {
            ensure!(self.installed, "snapshots of a VM without a system");
            storage.validate(self.uefi.as_ref())?;
        }
        ensure!(!self.microphone || self.has_microphone(), NEEDS_AUDIO);
        ensure!(
            (self.installer_id == InstallerId::Other) == self.custom_iso.is_some(),
            "missing or unexpected installation image details"
        );
        ensure!(
            !(self.uefi.is_some() && self.bios),
            "a VM cannot have both UEFI and BIOS firmware"
        );
        ensure!(
            !self.ide || self.bios,
            "IDE drives need legacy BIOS firmware"
        );
        ensure!(
            !self.ide || self.windows.is_none(),
            "Windows guests use SATA, not IDE"
        );
        ensure!(
            !self.bsd || self.firmware() != Firmware::Direct,
            "BSD guests need UEFI or BIOS firmware"
        );
        ensure!(
            !(self.bsd && self.windows.is_some()),
            "a VM cannot be both Windows and BSD"
        );
        ensure!(
            self.windows.is_none()
                || self.firmware() != Firmware::Direct && self.custom_iso.is_some(),
            windows::NEEDS_FIRMWARE
        );
        self.network.validate()?;
        validate_shares(&self.shares)?;
        validate_name(&self.name)?;
        ensure!(
            (1..=MAX_CPUS).contains(&self.cpus),
            "choose 1–{MAX_CPUS} vCPUs"
        );
        ensure!(
            (2048..=16384).contains(&self.memory_mib),
            "memory must be 2048–16384 MiB"
        );
        ensure!(
            (16..=1024).contains(&self.disk_gib),
            "disk must be 16–1024 GiB"
        );
        Ok(())
    }
}

#[derive(Clone, Debug)]
pub struct Library(PathBuf);

/// All VMs, by name.
#[derive(Clone, Debug, Default)]
pub struct Inventory {
    pub vms: Vec<Vm>,
    pub unreadable: Vec<Unreadable>,
}

/// New settings for a VM that does not run. Everything else stays the same.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Changes {
    pub cpus: Option<u32>,
    pub memory_mib: Option<u32>,
    pub display: Option<DisplayMode>,
    pub resolution: Option<Resolution>,
    pub audio: Option<AudioMode>,
    /// Without audio, it is off.
    pub microphone: Option<bool>,
    pub clipboard: Option<ClipboardMode>,
    pub disk_gib: Option<u32>,
    pub tpm: Option<bool>,
    pub secure_boot: Option<bool>,
}

/// A VM that this version of BlueVM leaves alone, because a newer one has
/// changed it or its configuration is damaged.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Unreadable {
    pub id: Uuid,
    /// Unless even that is lost.
    pub name: Option<String>,
    pub reason: String,
}

impl Unreadable {
    fn new(id: Uuid, config: &Path, error: &anyhow::Error) -> Self {
        /// What all versions have in common.
        #[derive(Deserialize)]
        struct Basics {
            name: Option<String>,
            version: Option<u32>,
        }
        let basics = fs::read(config)
            .ok()
            .and_then(|config| serde_json::from_slice::<Basics>(&config).ok());
        let version = basics.as_ref().and_then(|b| b.version);
        let reason = if version > Some(NEWEST_VERSION) {
            "A newer version of BlueVM has changed this VM. Use that version for it.".into()
        } else {
            format!("BlueVM cannot read the configuration of this VM: {error:#}.")
        };
        Self {
            id,
            name: basics.and_then(|b| b.name),
            reason,
        }
    }

    /// The name, or something to tell the VM apart.
    pub fn label(&self) -> String {
        self.name.clone().unwrap_or_else(|| self.id.to_string())
    }
}

fn lock(path: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)?;
    file.try_lock().map_err(|e| match e {
        std::fs::TryLockError::WouldBlock => anyhow::Error::from(InventoryError::Busy),
        std::fs::TryLockError::Error(e) => e.into(),
    })?;
    Ok(file)
}
pub struct Lease {
    pub vm: Vm,
    pub dir: PathBuf,
    _guard: File,
}
impl Lease {
    pub fn disk(&self) -> Result<Disk> {
        self.open_disk(self.vm.active(), true, true)
    }
    pub fn save(&self) -> Result<()> {
        self.vm.validate()?;
        let joined = self.vm.network.joined.as_ref();
        ensure!(
            joined.is_none_or(|joined| joined.address.is_some()),
            "the VM has no address in its network"
        );
        let temp = self.dir.join("vm.tmp");
        // A stale staging file can survive interruption. Never truncate
        // through a link when preparing a new generation.
        if temp.try_exists()? {
            disk::regular(&temp)?;
            fs::remove_file(&temp)?;
        }
        let mut f = File::create_new(&temp)?;
        serde_json::to_writer_pretty(&mut f, &self.vm)?;
        f.flush()?;
        f.sync_all()?;
        drop(f);
        // Another program, such as a virus scanner, may read it for a moment.
        let target = self.dir.join("vm.json");
        for _ in 0..10 {
            if fs::rename(&temp, &target).is_ok() {
                return Ok(());
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        fs::rename(temp, target).context("save vm.json")
    }
    /// Save another configuration and return the old one, which stays in place
    /// after an error.
    fn replace(&mut self, vm: Vm) -> Result<Vm> {
        let library = Library(self.dir.parent().context("no library")?.into());
        let mut vm = vm;
        // Two VMs must not take the same name or address at the same time.
        let (name, joined) = (&self.vm.name, &self.vm.network.joined);
        let _names = (vm.name != *name || vm.network.joined != *joined)
            .then(|| -> Result<_> {
                let guard = library.lock()?;
                library.check_new_name(&vm)?;
                library.assign_address(&mut vm, Some(&self.vm))?;
                Ok(guard)
            })
            .transpose()?;
        let old = std::mem::replace(&mut self.vm, vm);
        if let Err(error) = self.save() {
            self.vm = old;
            return Err(error);
        }
        Ok(old)
    }
    /// Delete the files that only an older configuration needed. Anything else
    /// could be left over from an interruption, so never look for such files.
    fn remove_unused(&self, old: &Vm) {
        for name in old.files().difference(&self.vm.files()) {
            if let Err(error) = fs::remove_file(self.dir.join(name)) {
                tracing::warn!(%name, %error, "unused file retained");
            }
        }
    }
    /// Save another configuration, and then delete what nothing needs any more.
    pub fn commit(&mut self, vm: Vm) -> Result<()> {
        let old = self.replace(vm)?;
        self.remove_unused(&old);
        Ok(())
    }
}
impl Library {
    /// Keep others from taking a name or an address. They only need it for a
    /// moment.
    fn lock(&self) -> Result<File> {
        let path = self.0.join("inventory.lock");
        for _ in 0..100 {
            match lock(&path) {
                Err(e) if e.is::<InventoryError>() => {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                result => return result,
            }
        }
        lock(&path)
    }
    /// Wait until no other VM loads its memory, and keep others waiting until
    /// the file is closed. Several at once would only slow each other down.
    pub fn wait_for_turn(&self) -> Result<File> {
        let file = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(self.0.join("resume.lock"))?;
        file.lock()?;
        Ok(file)
    }
    /// The turn to return memory to Windows, unless another VM has it. It ends
    /// when the file is closed.
    pub fn try_memory_turn(&self) -> Result<Option<File>> {
        match lock(&self.0.join("memory.lock")) {
            Ok(file) => Ok(Some(file)),
            Err(e) if e.is::<InventoryError>() => Ok(None),
            Err(e) => Err(e),
        }
    }
    pub fn open() -> Result<Self> {
        let root = match std::env::var_os("BLUEVM_HOME") {
            Some(path) => PathBuf::from(path),
            None => {
                PathBuf::from(std::env::var_os("LOCALAPPDATA").context("missing LOCALAPPDATA")?)
                    .join("BlueVM")
            }
        };
        Self::at(root.join("VMs"))
    }
    pub fn at(root: PathBuf) -> Result<Self> {
        fs::create_dir_all(&root)?;
        Ok(Self(root))
    }
    pub fn dir(&self, id: Uuid) -> PathBuf {
        self.0.join(id.to_string())
    }
    pub fn get(&self, id: Uuid) -> Result<Vm> {
        let dir = self.dir(id);
        ensure!(fs::symlink_metadata(&dir)?.is_dir(), "invalid VM directory");
        let vm: Vm =
            serde_json::from_reader(File::open(dir.join("vm.json"))?).context("invalid vm.json")?;
        ensure!(id == vm.id, "mismatched VM identity");
        vm.validate()?;
        Ok(vm)
    }
    /// A VM that cannot be read does not affect the others.
    pub fn list(&self) -> Result<Inventory> {
        let mut found = Inventory::default();
        for e in fs::read_dir(&self.0)? {
            let e = e?;
            if e.file_type()?.is_dir()
                && let Ok(id) = e.file_name().to_string_lossy().parse()
                && let config = e.path().join("vm.json")
                && config.exists()
            {
                match self.get(id) {
                    Ok(vm) => found.vms.push(vm),
                    // It was deleted in the meantime.
                    Err(_) if !config.exists() => (),
                    Err(error) => found.unreadable.push(Unreadable::new(id, &config, &error)),
                }
            }
        }
        found.vms.sort_by_key(|vm| vm.name.to_lowercase());
        found.unreadable.sort_by_key(|vm| vm.label().to_lowercase());
        Ok(found)
    }
    pub fn find(&self, name: &str) -> Result<Vm> {
        let id = name.parse::<Uuid>().ok();
        let found = self.list()?;
        let matches = |other: &str| other.to_lowercase() == name.to_lowercase();
        if let Some(vm) = found
            .vms
            .into_iter()
            .find(|vm| Some(vm.id) == id || matches(&vm.name))
        {
            return Ok(vm);
        }
        let unreadable = found
            .unreadable
            .into_iter()
            .find(|vm| Some(vm.id) == id || vm.name.as_deref().is_some_and(matches));
        Err(match unreadable {
            Some(vm) => anyhow!("{}: {}", vm.label(), vm.reason),
            None => InventoryError::Missing(name.to_owned()).into(),
        })
    }
    pub fn acquire(&self, id: Uuid) -> Result<Lease> {
        let dir = self.dir(id);
        let guard = lock(&dir.join("run.lock"))?;
        Ok(Lease {
            vm: self.get(id)?,
            dir,
            _guard: guard,
        })
    }
    pub fn busy(&self, id: Uuid) -> bool {
        lock(&self.dir(id).join("run.lock")).is_err()
    }
    #[allow(clippy::too_many_arguments)]
    pub fn create(
        &self,
        name: String,
        iso: PathBuf,
        drivers: Option<PathBuf>,
        allow_unverified: bool,
        firmware: Firmware,
        tpm: Option<bool>,
        secure_boot: Option<bool>,
        ide: bool,
        resources: Resources<impl Into<Option<u32>>>,
        disk_gib: u32,
        network: Network,
        shares: Vec<SharedFolder>,
    ) -> Result<Vm> {
        let id = Uuid::new_v4();
        let vm_dir = self.dir(id);
        validate_shares(&shares)?;
        let shares = share::resolve_all(shares, &vm_dir)?;
        let iso = iso.canonicalize().context("locate installation ISO")?;
        let identified = installer::identify_iso(&iso, allow_unverified, firmware)?;
        let (installer_id, custom_iso, is_windows) = (
            identified.installer_id,
            identified.custom_iso,
            identified.windows,
        );
        let windows = match (is_windows, drivers) {
            (false, None) => None,
            (false, Some(_)) => bail!("Only Windows guests need the drivers."),
            (true, None) => bail!(windows::NEEDS_DRIVERS),
            (true, Some(drivers)) => {
                installer::open_drivers(&drivers)?;
                Some(Windows::new(drivers.canonicalize()?))
            }
        };
        if ide {
            ensure!(
                firmware == Firmware::Bios,
                "IDE drives need legacy BIOS firmware"
            );
            ensure!(windows.is_none(), "Windows guests use SATA, not IDE");
        }
        let mut vm = Vm {
            version: 1,
            id,
            name,
            cpus: resources.cpus,
            memory_mib: resources
                .memory_mib
                .into()
                .unwrap_or(identified.default_memory_mib),
            display: resources.display,
            resolution: resources.resolution,
            audio: resources.audio,
            microphone: resources.microphone,
            clipboard: resources.clipboard,
            disk_gib,
            iso,
            installer_id,
            custom_iso,
            installed: false,
            uefi: firmware::choose(firmware, is_windows, tpm, secure_boot)?,
            bios: firmware == Firmware::Bios,
            ide,
            bsd: identified.bsd,
            windows,
            storage: None,
            network,
            shares,
            disc: None,
            suspended: None,
            expand: false,
            resume_after_sign_in: false,
        };
        vm.version = vm.needed_version();
        vm.validate()?;
        self.insert(vm)
    }
    /// Hold `inventory.lock` until the VM has its name.
    fn check_new_name(&self, vm: &Vm) -> Result<()> {
        let found = self.list()?;
        let readable = found.vms.iter().map(|v| (v.id, v.name.as_str()));
        // Another version of BlueVM would have two VMs with the same name.
        let unreadable = found
            .unreadable
            .iter()
            .filter_map(|v| Some((v.id, v.name.as_deref()?)));
        if readable
            .chain(unreadable)
            .any(|(id, name)| id != vm.id && name.to_lowercase() == vm.name.to_lowercase())
        {
            return Err(InventoryError::Duplicate(vm.name.clone()).into());
        }
        Ok(())
    }
    fn insert(&self, mut vm: Vm) -> Result<Vm> {
        let _guard = self.lock()?;
        self.check_new_name(&vm)?;
        self.assign_address(&mut vm, None)?;
        let dir = self.dir(vm.id);
        fs::create_dir(&dir)?;
        let result = (|| -> Result<()> {
            Disk::create_sparse(&dir, vm.disk_gib)?;
            if let Some(uefi) = &vm.uefi {
                uefi.create(&dir)?;
            }
            Lease {
                vm: vm.clone(),
                dir: dir.clone(),
                _guard: lock(&dir.join("run.lock"))?,
            }
            .save()
        })();
        if let Err(e) = result {
            let _ = fs::remove_dir_all(dir);
            return Err(e);
        }
        Ok(vm)
    }
    pub fn set_resources(&self, id: Uuid, changes: Changes) -> Result<Vm> {
        ensure!(
            changes != Changes::default(),
            "specify CPU count, memory, disk size, display, resolution, audio, microphone, clipboard, TPM or Secure Boot"
        );
        let mut lease = self.edit(id)?;
        let mut security = lease.vm.security();
        security.tpm = changes.tpm.unwrap_or(security.tpm);
        security.secure_boot = changes.secure_boot.unwrap_or(security.secure_boot);
        lease.check_security(security)?;
        let now = lease.vm.resources();
        let audio = changes.audio.unwrap_or(now.audio);
        lease.vm.set_resources(Resources {
            cpus: changes.cpus.unwrap_or(now.cpus),
            memory_mib: changes.memory_mib.unwrap_or(now.memory_mib),
            display: changes.display.unwrap_or(now.display),
            resolution: changes.resolution.unwrap_or(now.resolution),
            audio,
            microphone: changes
                .microphone
                .unwrap_or(now.microphone && audio == AudioMode::On),
            clipboard: changes.clipboard.unwrap_or(now.clipboard),
        });
        lease.grow(changes.disk_gib.unwrap_or(lease.vm.disk_gib))?;
        lease.set_security(security)?;
        Ok(lease.vm)
    }
    #[allow(clippy::too_many_arguments)]
    pub fn settings(
        &self,
        id: Uuid,
        resources: Resources,
        security: Security,
        disk_gib: u32,
        iso: Option<PathBuf>,
        drivers: Option<PathBuf>,
        network: Network,
        shares: Vec<SharedFolder>,
    ) -> Result<()> {
        let mut lease = self.edit(id)?;
        lease.check_security(security)?;
        validate_shares(&shares)?;
        let shares = share::resolve_all(shares, &lease.dir)?;
        let mut vm = lease.vm.clone();
        vm.network = network;
        // Until the VM is saved below.
        let _guard = (vm.network.joined != lease.vm.network.joined)
            .then(|| self.lock())
            .transpose()?;
        self.assign_address(&mut vm, Some(&lease.vm))?;
        vm.version = vm.needed_version();
        vm.shares = shares;
        lease.vm = vm;
        lease.vm.set_resources(resources);
        if let Some(path) = iso {
            let path = path.canonicalize()?;
            ensure!(
                !lease.vm.installed,
                "cannot replace the ISO of an installed VM"
            );
            lease.vm.open_iso(&path)?;
            lease.vm.iso = path;
        }
        if let Some(path) = drivers {
            installer::open_drivers(&path)?;
            let windows = lease.vm.windows.as_mut();
            windows
                .context("only Windows guests need the drivers")?
                .drivers = path.canonicalize()?;
        }
        lease.grow(disk_gib)?;
        lease.set_security(security)
    }
    pub fn delete(&self, id: Uuid) -> Result<()> {
        let _guard = self.lock()?;
        let lease = self.acquire(id)?;
        let dir = &lease.dir;
        const OWNED: &[&str] = &[
            DISK,
            LOG,
            ERROR,
            "vm.json",
            "vm.tmp",
            "run.lock",
            "runner.log",
            suspend::STATE,
            suspend::STATE_TEMP,
            suspend::RESUMED,
            firmware::VARS_TEMP,
        ];
        lease.check_layers()?;
        let files = lease.vm.files();
        for entry in fs::read_dir(dir)? {
            let e = entry?;
            let name = e.file_name();
            let name = name.to_string_lossy();
            if disk::regular(&e.path()).is_err()
                || !(OWNED.contains(&name.as_ref()) || files.contains(name.as_ref()))
            {
                bail!("unexpected file in VM folder, keeping all data")
            }
        }
        let dest = self.0.join(format!(".deleting-{id}"));
        // Hide the definition before releasing the handle. Windows cannot
        // rename a directory while its lock file is still open.
        let dir = dir.clone();
        fs::rename(dir.join("vm.json"), dir.join("vm.tmp"))?;
        drop(lease);
        if let Err(e) = fs::rename(&dir, &dest) {
            fs::rename(dir.join("vm.tmp"), dir.join("vm.json"))?;
            return Err(e.into());
        }
        fs::remove_dir_all(dest)?;
        Ok(())
    }
}
pub fn log_to(
    writer: impl for<'a> tracing_subscriber::fmt::MakeWriter<'a> + Send + Sync + 'static,
) {
    let _ = tracing_subscriber::fmt()
        .with_writer(writer)
        .with_ansi(false)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "bluevm=info".into()),
        )
        .try_init();
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn oversubscription_is_advisory() {
        assert!(cpu_warning_for(8, 8).is_none());
        assert!(cpu_warning_for(2, 8).is_none());
        assert!(cpu_warning_for(8, 4).unwrap().contains("8 vCPUs"));
    }
    pub(crate) fn sample() -> Vm {
        Vm {
            version: 1,
            id: Uuid::new_v4(),
            name: "Test".into(),
            cpus: DEFAULT_CPUS,
            memory_mib: 4096,
            display: DisplayMode::default(),
            resolution: Resolution::FullHd,
            audio: AudioMode::default(),
            microphone: false,
            clipboard: ClipboardMode::default(),
            disk_gib: 32,
            installer_id: InstallerId::Debian,
            custom_iso: None,
            iso: "missing.iso".into(),
            installed: false,
            uefi: None,
            bios: false,
            ide: false,
            bsd: false,
            windows: None,
            storage: None,
            network: Network::default(),
            shares: Vec::new(),
            disc: None,
            suspended: None,
            expand: false,
            resume_after_sign_in: false,
        }
    }
    #[test]
    fn unreadable_vms_leave_the_others_alone() -> Result<()> {
        let root = tempfile::tempdir()?;
        let lib = Library::at(root.path().to_owned())?;
        let add = |name: &str| {
            let mut vm = sample();
            vm.name = name.into();
            lib.insert(vm).map(|vm| vm.id)
        };
        let [good, newer, damaged, empty] =
            [add("Good")?, add("Newer")?, add("Damaged")?, add("Empty")?];
        let config = |id| lib.dir(id).join("vm.json");
        let mut json: serde_json::Value = serde_json::from_slice(&fs::read(config(newer))?)?;
        json["version"] = (NEWEST_VERSION + 1).into();
        json["firmware"] = "unknown".into();
        json["cpus"] = "another type".into();
        let json = serde_json::to_vec(&json)?;
        fs::write(config(newer), &json)?;
        let text = fs::read_to_string(config(damaged))?.replace("memory_mib", "memory");
        fs::write(config(damaged), text)?;
        fs::write(config(empty), "")?;

        let found = lib.list()?;
        assert_eq!(found.vms.iter().map(|vm| vm.id).collect::<Vec<_>>(), [good]);
        let unreadable: Vec<_> = found
            .unreadable
            .iter()
            .map(|vm| (vm.id, vm.name.as_deref()))
            .collect();
        for expected in [
            (newer, Some("Newer")),
            (damaged, Some("Damaged")),
            (empty, None),
        ] {
            assert!(unreadable.contains(&expected), "{unreadable:?}");
        }
        assert_eq!(unreadable.len(), 3);
        let reason = |id| {
            let vm = found.unreadable.iter().find(|vm| vm.id == id).unwrap();
            vm.reason.as_str()
        };
        assert!(reason(newer).starts_with("A newer version"));
        assert!(
            reason(damaged).contains("memory_mib"),
            "{}",
            reason(damaged)
        );

        // Their names stay taken, and nothing changes or deletes them.
        assert_eq!(lib.find("good")?.id, good);
        for name in ["newer", &newer.to_string()] {
            let error = lib.find(name).unwrap_err().to_string();
            assert!(error.contains("A newer version"), "{error}");
        }
        assert!(add("DAMAGED").is_err());
        add("Other")?;
        let rename = |name: &str| lib.apply(good, Edit::Rename(name.into()));
        assert!(rename("newer").is_err());
        rename("Better")?;
        for id in [newer, damaged, empty] {
            assert!(lib.delete(id).is_err() && lib.acquire(id).is_err());
        }
        assert_eq!(fs::read(config(newer))?, json);
        lib.delete(good)
    }

    #[test]
    fn inventory_round_trip() -> Result<()> {
        let root = std::env::temp_dir().join(Uuid::new_v4().to_string());
        let lib = Library::at(root.clone())?;
        let vm = sample();
        let id = vm.id;
        vm.validate()?;
        let mut legacy = serde_json::to_value(&vm)?;
        assert_eq!(legacy["cpus"], 2);
        assert_eq!(legacy["display"], "gpu");
        assert_eq!(legacy["resolution"], "1920x1080");
        assert_eq!(legacy["audio"], "on");
        assert_eq!(legacy["clipboard"], "bidirectional");
        assert_eq!(legacy["shares"], serde_json::json!([]));
        assert!(legacy.get("custom_iso").is_none());
        assert!(legacy.get("suspended").is_none());
        assert!(legacy.get("uefi").is_none());
        assert!(legacy.get("bios").is_none());
        let mut bios = vm.clone();
        bios.bios = true;
        bios.version = bios.needed_version();
        assert_eq!(bios.version, 8);
        assert_eq!(bios.firmware(), Firmware::Bios);
        bios.validate()?;
        bios.uefi = Some(Uefi::new(Security::default()));
        assert!(bios.validate().is_err());
        assert!(firmware::choose(Firmware::Bios, false, Some(true), None).is_err());
        assert!(firmware::choose(Firmware::Bios, false, None, Some(true)).is_err());
        assert!(firmware::choose(Firmware::Bios, true, None, None)?.is_none());
        // Only an image outside the catalog carries its own details.
        let mut custom = vm.clone();
        custom.installer_id = InstallerId::Other;
        assert!(custom.validate().is_err());
        custom.custom_iso = Some(CustomIso {
            label: "Example 1.0".into(),
            size_bytes: 1,
            sha256: "0".repeat(64),
        });
        custom.validate()?;
        assert_eq!(custom.guest_name(), "Example 1.0");
        let copy: Vm = serde_json::from_value(serde_json::to_value(&custom)?)?;
        assert_eq!(copy.custom_iso, custom.custom_iso);
        for (label, desktop) in [
            ("Fedora-KDE-Live-45", Some(Desktop::Kde)),
            ("Kubuntu 26.04.1 LTS amd64", Some(Desktop::Kde)),
            ("d-live 13.8.0 kd amd64", Some(Desktop::Kde)),
            ("d-live 13.8.0 gn amd64", Some(Desktop::Gnome)),
            ("Ubuntu 26.10 amd64", Some(Desktop::Gnome)),
            ("Xubuntu 26.04.1 LTS amd64", None),
            ("Linux Mint 27 Cinnamon 64-bit", None),
        ] {
            custom.custom_iso.as_mut().unwrap().label = label.into();
            assert_eq!(custom.desktop(), desktop, "{label}");
        }
        assert_eq!(vm.desktop(), None);
        custom.installer_id = InstallerId::Fedora;
        assert_eq!(custom.desktop(), Some(Desktop::Gnome));
        assert!(custom.validate().is_err());
        legacy.as_object_mut().unwrap().remove("clipboard");
        let v09: Vm = serde_json::from_value(legacy.clone())?;
        assert_eq!(v09.clipboard, ClipboardMode::Off);
        for c in ClipboardMode::ALL {
            let wire = match c {
                ClipboardMode::Bidirectional => "bidirectional",
                ClipboardMode::HostToGuest => "host-to-guest",
                ClipboardMode::GuestToHost => "guest-to-host",
                ClipboardMode::Off => "off",
            };
            assert_eq!(wire.parse::<ClipboardMode>(), Ok(c));
            assert_eq!(serde_json::to_value(c)?, wire);
        }
        assert!(serde_json::from_str::<ClipboardMode>(r#""spice""#).is_err());
        legacy.as_object_mut().unwrap().remove("display");
        let v08: Vm = serde_json::from_value(legacy.clone())?;
        assert_eq!(v08.display, DisplayMode::Framebuffer);
        for d in DisplayMode::ALL {
            let wire = match d {
                DisplayMode::Gpu => "gpu",
                DisplayMode::Framebuffer => "framebuffer",
            };
            assert_eq!(wire.parse::<DisplayMode>(), Ok(d));
            assert_eq!(serde_json::to_value(d)?, wire);
        }
        assert!(serde_json::from_str::<DisplayMode>(r#""vga""#).is_err());
        legacy.as_object_mut().unwrap().remove("installer_id");
        assert_eq!(
            serde_json::from_value::<Vm>(legacy.clone())?.installer_id,
            InstallerId::Debian
        );
        legacy.as_object_mut().unwrap().remove("shares");
        let v06: Vm = serde_json::from_value(legacy.clone())?;
        assert!(v06.shares.is_empty());
        legacy.as_object_mut().unwrap().remove("audio");
        let v05: Vm = serde_json::from_value(legacy.clone())?;
        assert_eq!(v05.audio, AudioMode::Off);
        for a in AudioMode::ALL {
            assert_eq!(a.to_string().to_lowercase().parse::<AudioMode>(), Ok(a));
            assert_eq!(serde_json::to_value(a)?, a.to_string().to_lowercase());
        }
        assert!(serde_json::from_str::<AudioMode>(r#""alsa""#).is_err());
        assert!(!v05.microphone);
        legacy.as_object_mut().unwrap().remove("resolution");
        let v03: Vm = serde_json::from_value(legacy.clone())?;
        assert_eq!(v03.resolution, Resolution::Hd);
        assert_eq!(v03.audio, AudioMode::Off);
        for r in Resolution::ALL {
            assert_eq!(r.to_string().parse::<Resolution>(), Ok(r));
            assert_eq!(serde_json::to_value(r)?, r.to_string());
        }
        assert!(serde_json::from_str::<Resolution>(r#""0x0""#).is_err());
        legacy.as_object_mut().unwrap().remove("cpus");
        let v02: Vm = serde_json::from_value(legacy.clone())?;
        assert_eq!(v02.cpus, 1);
        assert_eq!(v02.network, Network::default());
        legacy.as_object_mut().unwrap().remove("network");
        let v01: Vm = serde_json::from_value(legacy)?;
        assert_eq!(v01.cpus, 1);
        assert_eq!(v01.network, Network::offline());
        lib.insert(vm.clone())?;
        assert!(lib.insert(vm).is_err());
        let lease = lib.acquire(id)?;
        assert!(lib.delete(id).is_err());
        assert!(lib.acquire(id).is_err());
        let network_off = Edit::Network {
            mode: NetworkMode::Off,
            forwards: None,
            joined: Default::default(),
        };
        assert!(lib.apply(id, network_off.clone()).is_err());
        assert!(
            lib.settings(
                id,
                Resources {
                    cpus: 2,
                    memory_mib: 3072,
                    display: DisplayMode::Framebuffer,
                    resolution: Resolution::HdPlus,
                    audio: AudioMode::Off,
                    microphone: false,
                    clipboard: ClipboardMode::Off,
                },
                Security::default(),
                32,
                None,
                None,
                Network::offline(),
                Vec::new(),
            )
            .is_err()
        );
        let set = |changes| lib.set_resources(id, changes);
        let none = Changes::default();
        for changes in [
            Changes {
                cpus: Some(1),
                ..none
            },
            Changes {
                display: Some(DisplayMode::Framebuffer),
                ..none
            },
            Changes {
                resolution: Some(Resolution::Hd),
                ..none
            },
            Changes {
                audio: Some(AudioMode::Off),
                ..none
            },
            Changes {
                clipboard: Some(ClipboardMode::Off),
                ..none
            },
        ] {
            assert!(set(changes).is_err());
        }
        let disk = lease.disk()?;
        assert!(lease.disk().is_err());
        drop(disk);
        drop(lease);
        let rule = "2222:22".parse()?;
        let network = Network {
            mode: NetworkMode::Nat,
            forwards: vec![rule],
            joined: None,
        };
        lib.settings(
            id,
            Resources {
                cpus: 3,
                memory_mib: 3072,
                display: DisplayMode::Framebuffer,
                resolution: Resolution::HdPlus,
                audio: AudioMode::On,
                microphone: false,
                clipboard: ClipboardMode::HostToGuest,
            },
            Security::default(),
            32,
            None,
            None,
            network.clone(),
            Vec::new(),
        )?;
        assert_eq!(lib.get(id)?.cpus, 3);
        assert_eq!(lib.get(id)?.display, DisplayMode::Framebuffer);
        assert_eq!(lib.get(id)?.audio, AudioMode::On);
        assert_eq!(lib.get(id)?.clipboard, ClipboardMode::HostToGuest);
        assert!(set(none).is_err());
        let both = |cpus, memory_mib| Changes {
            cpus,
            memory_mib,
            ..none
        };
        for n in [0, 9, u32::MAX] {
            assert!(set(both(Some(n), Some(4096))).is_err());
        }
        assert!(set(both(Some(8), Some(1024))).is_err());
        let unchanged = lib.get(id)?;
        assert_eq!((unchanged.cpus, unchanged.memory_mib), (3, 3072));
        for n in 1..=8 {
            let updated = set(both(Some(n), None))?;
            assert_eq!((updated.cpus, updated.memory_mib), (n, 3072));
        }
        assert_eq!(set(both(None, Some(8192)))?.cpus, 8);
        let updated = set(both(Some(5), Some(3072)))?;
        assert_eq!((updated.cpus, updated.memory_mib), (5, 3072));
        assert_eq!(updated.display, DisplayMode::Framebuffer);
        assert_eq!(updated.resolution, Resolution::HdPlus);
        let updated = set(Changes {
            display: Some(DisplayMode::Gpu),
            ..none
        })?;
        assert_eq!(updated.display, DisplayMode::Gpu);
        let updated = set(Changes {
            resolution: Some(Resolution::FullHd),
            ..none
        })?;
        assert_eq!(
            (updated.cpus, updated.memory_mib, updated.resolution),
            (5, 3072, Resolution::FullHd)
        );
        let updated = set(Changes {
            audio: Some(AudioMode::Off),
            ..none
        })?;
        assert_eq!(
            updated.resources(),
            Resources {
                cpus: 5,
                memory_mib: 3072,
                display: DisplayMode::Gpu,
                resolution: Resolution::FullHd,
                audio: AudioMode::Off,
                microphone: false,
                clipboard: ClipboardMode::HostToGuest,
            }
        );
        // The microphone needs audio, and goes off with it.
        let sound = |audio, microphone| {
            set(Changes {
                audio,
                microphone,
                ..none
            })
        };
        assert!(sound(None, Some(true)).is_err());
        assert!(sound(Some(AudioMode::On), Some(true))?.has_microphone());
        assert!(set(both(Some(5), None))?.microphone);
        assert!(sound(Some(AudioMode::Off), Some(true)).is_err());
        assert!(lib.get(id)?.microphone);
        assert!(!sound(Some(AudioMode::Off), None)?.microphone);
        assert!(!sound(Some(AudioMode::On), None)?.microphone);
        let updated = set(Changes {
            clipboard: Some(ClipboardMode::GuestToHost),
            ..none
        })?;
        assert_eq!(updated.clipboard, ClipboardMode::GuestToHost);
        assert_eq!(lib.get(id)?.network, network);
        lib.apply(id, network_off)?;
        assert_eq!(lib.get(id)?.network.forwards, vec![rule]);
        let nat = |forwards| Edit::Network {
            mode: NetworkMode::Nat,
            forwards: Some(forwards),
            joined: Default::default(),
        };
        assert!(lib.apply(id, nat(vec![rule, rule])).is_err());
        assert_eq!(lib.get(id)?.network.mode, NetworkMode::Off);
        lib.apply(id, nat(vec![]))?;
        assert_eq!(lib.get(id)?.network, Network::default());
        assert_eq!(lib.get(id)?.cpus, 5);
        assert_eq!(lib.find("test")?.memory_mib, 3072);

        let share_dir = root.join("share-docs");
        fs::create_dir(&share_dir)?;
        let other_dir = root.join("share-other");
        fs::create_dir(&other_dir)?;
        let add = |name: &str, path: &Path| {
            Edit::AddShare(SharedFolder {
                name: name.into(),
                path: path.into(),
                read_only: true,
            })
        };
        let update = |name: &str, path, read_only| Edit::UpdateShare {
            name: name.into(),
            path,
            read_only,
        };
        let remove = |name: &str| Edit::RemoveShare(name.into());
        let updated = lib.apply(id, add("Docs", &share_dir))?;
        assert_eq!(updated.shares.len(), 1);
        assert!(updated.shares[0].read_only);
        assert!(lib.apply(id, add("docs", &other_dir)).is_err());
        let updated = lib.apply(id, update("DOCS", Some(other_dir), Some(false)))?;
        assert!(!updated.shares[0].read_only);
        let updated = lib.apply(id, update("docs", None, Some(true)))?;
        assert!(updated.shares[0].read_only);
        assert!(lib.apply(id, update("docs", None, None)).is_err());
        assert!(lib.apply(id, update("missing", None, Some(true))).is_err());
        // Busy lease blocks share mutations.
        let lease = lib.acquire(id)?;
        assert!(lib.apply(id, add("extra", &share_dir)).is_err());
        assert!(lib.apply(id, update("docs", None, Some(false))).is_err());
        assert!(lib.apply(id, remove("docs")).is_err());
        drop(lease);
        let updated = lib.apply(id, remove("DOCS"))?;
        assert!(updated.shares.is_empty());
        assert!(lib.apply(id, remove("docs")).is_err());
        // Deleting a shared folder after saving does not break list() or get().
        lib.apply(id, add("Gone", &share_dir))?;
        fs::remove_dir(&share_dir)?;
        assert_eq!(lib.list()?.vms.len(), 1);
        assert_eq!(lib.get(id)?.shares.len(), 1);
        lib.apply(id, remove("Gone"))?;

        lib.delete(id)?;
        assert!(lib.list()?.vms.is_empty());
        fs::remove_dir_all(root)?;
        Ok(())
    }
}
