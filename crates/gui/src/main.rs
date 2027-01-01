#![windows_subsystem = "windows"]
#[cfg(test)]
mod tests;
mod transfer;
mod view;
use anyhow::{Context, Result};
use bluevm_core::{
    AudioMode, Candidate, ClipboardMode, DEFAULT_CPUS, Detected, DisplayMode, Edit, Firmware,
    Forward, GUEST_SHARE_ROOT, INSTALLERS, InstallerId, Join, Joined, Library, MAX_SHARES, Network,
    NetworkMode, Protocol, Resolution, Resources, Security, ShareAccess, SharedFolder, Snapshot,
    Unreadable, Uuid, Vm,
    control::{self, Action, Applied, State},
    suggest_share_name, validate_shares, windows,
};
use iced::{Subscription, Task, Theme, widget::image, window};
use std::{
    ops::ControlFlow,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering},
    },
    time::Duration,
};
use transfer::{Draft, End, Job, JobKind, is_export};
fn main() -> iced::Result {
    bluevm_core::log_to(std::io::stderr);
    iced::application(App::new, App::update, App::view)
        .title("BlueVM")
        .theme(|app: &App| match app.appearance {
            Appearance::System => None,
            Appearance::Light => Some(Theme::Light),
            Appearance::Dark => Some(Theme::Dark),
        })
        .subscription(|app| {
            Subscription::batch([
                window::close_requests().map(Msg::Close),
                if app.job.is_some() || app.saving.is_some() {
                    iced::time::every(Duration::from_millis(120)).map(|_| Msg::Tick)
                } else {
                    Subscription::none()
                },
                iced::time::every(Duration::from_secs(2)).map(|_| Msg::Refresh),
                iced::event::listen_with(|event, _, _| {
                    if let iced::Event::Window(iced::window::Event::FileDropped(path)) = event {
                        Some(Msg::Picked(Some(path)))
                    } else {
                        None
                    }
                }),
            ])
        })
        .window(iced::window::Settings {
            exit_on_close_request: false,
            size: iced::Size::new(1050., 708.),
            min_size: Some(iced::Size::new(890., 590.)),
            position: iced::window::Position::Centered,
            ..Default::default()
        })
        .default_font(iced::Font::with_name("Segoe UI"))
        .run()
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Appearance {
    System,
    Light,
    Dark,
}
impl std::fmt::Display for Appearance {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}
#[derive(Debug, Clone, Copy, PartialEq)]
enum Page {
    Home,
    Create,
    Clone(Option<Uuid>),
    Export,
    Import,
    /// Copy files out of the guest.
    CopyOut,
    Edit,
    /// What can change while the VM runs.
    EditRunning,
    Delete,
    Force,
    Discard,
    Snapshots,
    Restore(Uuid),
    DeleteSnapshot(Uuid),
    Compact,
}
impl Page {
    fn is_snapshot(self) -> bool {
        matches!(
            self,
            Self::Snapshots | Self::Restore(_) | Self::DeleteSnapshot(_) | Self::Compact
        )
    }
}
#[derive(Debug, Clone)]
struct Item {
    vm: Vm,
    state: State,
    error: Option<String>,
    /// Bytes that the VM takes on the host.
    used: Option<u64>,
    /// Bytes of RAM that the running VM takes on the host.
    memory: Option<u64>,
    /// Snapshots whose memory an older version has saved.
    unencrypted: Vec<Uuid>,
}
#[derive(Debug, Clone, Default)]
struct Inventory {
    items: Vec<Item>,
    unreadable: Vec<Unreadable>,
}
#[derive(Debug, Clone)]
struct ShareDraft {
    name: String,
    path: String,
    read_only: bool,
}
impl Default for ShareDraft {
    fn default() -> Self {
        Self {
            name: String::new(),
            path: String::new(),
            read_only: true,
        }
    }
}
#[derive(Debug, Clone, Default)]
struct ForwardDraft {
    protocol: Protocol,
    host: String,
    guest: String,
    lan: bool,
}
#[derive(Debug, Clone)]
struct Form {
    name: String,
    iso: String,
    /// The image behind `iso`, or why it cannot be used.
    image: Option<Result<Detected, String>>,
    /// The ISO with the drivers for Windows.
    drivers: String,
    allow_unverified: bool,
    firmware: Firmware,
    firmware_edited: bool,
    ide: bool,
    ide_edited: bool,
    security: Security,
    security_edited: bool,
    ram_edited: bool,
    cpus: u32,
    cpus_edited: bool,
    ram: String,
    display: DisplayMode,
    display_edited: bool,
    resolution: Resolution,
    audio: AudioMode,
    microphone: bool,
    clipboard: ClipboardMode,
    disk: String,
    disk_edited: bool,
    /// The current size, because a disk cannot shrink.
    min_disk: u32,
    mode: NetworkMode,
    /// The name of the network that the VM is in. Empty if it is in none.
    joined: String,
    forwards: Vec<ForwardDraft>,
    shares: Vec<ShareDraft>,
    /// The ISO in the DVD drive. Empty if there is none.
    disc: String,
    /// Take the present disc out even if the guest uses it.
    force_disc: bool,
    resume_after_sign_in: bool,
}
impl Form {
    fn detected(&self) -> Option<&Detected> {
        self.image.as_ref()?.as_ref().ok()
    }
    fn installer(&self) -> Option<InstallerId> {
        Some(match self.detected()?.image {
            Candidate::Catalog(id) => id,
            Candidate::Custom(_) => InstallerId::Other,
        })
    }
    fn is_windows(&self) -> bool {
        self.detected().is_some_and(|image| image.windows.is_some())
    }
    /// Suggest what fits the chosen image, except for what the user has chosen.
    fn suggest(&mut self) {
        let windows = self.is_windows();
        if !self.firmware_edited {
            self.firmware = self
                .detected()
                .map_or_else(Firmware::default, Detected::firmware);
        }
        if !self.ide_edited {
            self.ide = self.firmware == Firmware::Bios
                && !windows
                && self.detected().is_some_and(|d| d.ide);
        }
        if !self.security_edited {
            self.security = Security::suggested(windows && self.firmware == Firmware::Uefi);
        }
        if !self.ram_edited {
            self.ram = self
                .detected()
                .map_or(
                    InstallerId::default().default_memory_mib(),
                    Detected::default_memory_mib,
                )
                .to_string();
        }
        if !self.display_edited {
            self.display = self
                .detected()
                .map_or_else(DisplayMode::default, Detected::display);
        }
        if !self.cpus_edited {
            self.cpus = match windows {
                true => windows::DEFAULT_CPUS,
                false => DEFAULT_CPUS,
            };
        }
        if !self.disk_edited {
            self.disk = match windows {
                true => windows::DEFAULT_DISK_GIB,
                false => 32,
            }
            .to_string();
        }
    }
    fn resource_warning(&self) -> Option<&'static str> {
        let installer = self.installer()?;
        let (memory, disk) = (self.resources().ok()?.memory_mib, self.disk_size().ok()?);
        if self.is_windows() {
            windows::warning(self.cpus, memory, disk)
        } else {
            installer.warning(self.cpus, memory, disk)
        }
    }
    fn guest_name(&self) -> &str {
        match self.detected().map(|detected| &detected.image) {
            Some(Candidate::Catalog(id)) => id.image().map_or("Linux", |i| i.name),
            Some(Candidate::Custom(label)) => label,
            None => "Linux",
        }
    }
    fn resources(&self) -> Result<Resources> {
        let memory_mib = self.ram.parse().context("Enter memory in MiB")?;
        anyhow::ensure!(
            (2048..=16384).contains(&memory_mib),
            "Choose 2048–16384 MiB."
        );
        Ok(Resources {
            cpus: self.cpus,
            memory_mib,
            display: self.display,
            resolution: self.resolution,
            audio: self.audio,
            microphone: self.has_microphone(),
            clipboard: self.clipboard,
        })
    }
    /// It needs audio.
    fn has_microphone(&self) -> bool {
        self.microphone && self.audio == AudioMode::On
    }
    fn disk_size(&self) -> Result<u32> {
        let disk = self.disk.parse().context("Enter disk size in GiB")?;
        let min = self.min_disk;
        anyhow::ensure!((min..=1024).contains(&disk), "Choose {min}–1024 GiB.");
        Ok(disk)
    }
    fn network(&self) -> Result<Network> {
        let network = Network {
            mode: self.mode,
            forwards: self
                .forwards
                .iter()
                .enumerate()
                .map(|(i, draft)| {
                    let ports = Forward::parse(draft.protocol, &draft.host, &draft.guest)
                        .with_context(|| format!("Port forward {}", i + 1))?;
                    Ok(Forward {
                        lan: draft.lan,
                        ..ports
                    })
                })
                .collect::<Result<_>>()?,
            joined: match self.joined.trim() {
                "" => None,
                name => Some(Joined::new(name)),
            },
        };
        network.validate()?;
        Ok(network)
    }
    fn sign_in_edit(&self, vm: &Vm) -> Option<Edit> {
        let on = self.resume_after_sign_in;
        (on != vm.resume_after_sign_in).then_some(Edit::ResumeAfterSignIn(on))
    }
    /// The change of the DVD drive, if there is one.
    fn disc_edit(&self, vm: &Vm) -> Option<Edit> {
        let disc = self.disc.trim();
        let absolute = || std::path::absolute(disc).unwrap_or_else(|_| disc.into());
        let path = (!disc.is_empty()).then(absolute);
        (path != vm.disc).then_some(Edit::Disc {
            path,
            force: self.force_disc,
        })
    }
    fn shares(&self) -> Result<Vec<SharedFolder>> {
        let shares: Vec<SharedFolder> = self
            .shares
            .iter()
            .map(|draft| SharedFolder {
                name: draft.name.clone(),
                path: PathBuf::from(draft.path.clone()),
                read_only: draft.read_only,
            })
            .collect();
        validate_shares(&shares)?;
        Ok(shares)
    }
}
impl Default for Form {
    fn default() -> Self {
        Self {
            name: String::new(),
            iso: String::new(),
            image: None,
            drivers: String::new(),
            allow_unverified: false,
            firmware: Firmware::default(),
            firmware_edited: false,
            ide: false,
            ide_edited: false,
            security: Security::default(),
            security_edited: false,
            ram_edited: false,
            cpus: DEFAULT_CPUS,
            cpus_edited: false,
            ram: InstallerId::default().default_memory_mib().to_string(),
            display: DisplayMode::default(),
            display_edited: false,
            resolution: Resolution::default(),
            audio: AudioMode::default(),
            microphone: false,
            clipboard: ClipboardMode::default(),
            disk: "32".into(),
            disk_edited: false,
            min_disk: 16,
            mode: NetworkMode::Nat,
            joined: String::new(),
            forwards: vec![],
            shares: vec![],
            disc: String::new(),
            force_disc: false,
            resume_after_sign_in: false,
        }
    }
}
struct App {
    page: Page,
    appearance: Appearance,
    items: Vec<Item>,
    /// VMs that this version cannot use.
    unreadable: Vec<Unreadable>,
    selection: Option<Uuid>,
    search: String,
    form: Form,
    snapshot_name: String,
    keep_current: bool,
    preview: Option<image::Handle>,
    pending: bool,
    job: Option<Arc<Job>>,
    /// The file of an export or import.
    draft: Draft,
    /// Where files from guests go, unless the user chooses another folder.
    folder: String,
    /// Percentage of the snapshot that a running VM saves.
    saving: Option<Arc<AtomicU8>>,
    close_request: Option<window::Id>,
    loading: bool,
    reload: bool,
    notice: Option<String>,
    error: Option<String>,
    host: Option<String>,
}
#[derive(Debug, Clone)]
enum Msg {
    Close(window::Id),
    KeepWorking,
    CancelJob,
    Tick,
    Refresh,
    Loaded(Result<Inventory, String>),
    Select(Uuid),
    Search(String),
    Preview(Uuid, Option<image::Handle>),
    Navigate(Page),
    Theme(Appearance),
    Name(String),
    SnapshotName(String),
    KeepCurrent(bool),
    Iso(String),
    Detected(String, Option<Result<Detected, String>>),
    Drivers(String),
    AllowUnverified(bool),
    Firmware(Firmware),
    Ide(bool),
    Security(Security),
    Download(&'static str),
    Cpus(u32),
    Display(DisplayMode),
    Resolution(Resolution),
    Audio(AudioMode),
    Microphone(bool),
    Clipboard(ClipboardMode),
    Ram(String),
    Disk(String),
    Network(NetworkMode),
    Joined(String),
    Copy(String),
    ResumeAfterSignIn(bool),
    AddForward,
    RemoveForward(usize),
    ForwardProtocol(usize, Protocol),
    ForwardLan(usize, bool),
    HostPort(usize, String),
    GuestPort(usize, String),
    AddShare,
    RemoveShare(usize),
    ShareName(usize, String),
    SharePath(usize, String),
    ShareAccess(usize, ShareAccess),
    PickShare(usize),
    PickedShare(usize, Option<PathBuf>),
    Pick,
    Picked(Option<PathBuf>),
    PickDrivers,
    PickedDrivers(Option<PathBuf>),
    Disc(String),
    ForceDisc(bool),
    PickDisc,
    PickedDisc(Option<PathBuf>),
    /// Empty the DVD drive of the selected VM.
    Eject,
    Transfer(transfer::Edit),
    Ended(Result<End, String>),
    Start,
    StartFromDisc,
    Control(Action),
    Submit,
    Completed(Result<(Uuid, String), String>),
    Host(Option<String>),
    Dismiss,
}

/// Apply what a running VM can change. The VM may have stopped since the form
/// was opened.
async fn change(id: Option<Uuid>, form: Form) -> Result<(Uuid, String)> {
    let id = id.context("select a VM")?;
    let lib = Library::open()?;
    let edit = Edit::Replace {
        forwards: form.network()?.forwards,
        shares: form.shares()?,
    };
    // The guest can refuse to let go of a disc, so this comes first.
    let mut later = None;
    if let Some(disc) = form.disc_edit(&lib.get(id)?)
        && let Applied::Later(text) = control::edit(&lib, id, disc).await?
    {
        later = Some(text);
    }
    if let Some(sign_in) = form.sign_in_edit(&lib.get(id)?) {
        control::edit(&lib, id, sign_in).await?;
    }
    let applied = control::edit(&lib, id, edit).await?;
    let applied = later.map_or(applied, Applied::Later);
    if lib.get(id)?.name != form.name {
        control::edit(&lib, id, Edit::Rename(form.name)).await?;
    }
    let note = match applied {
        Applied::Stopped => "Settings saved.".into(),
        Applied::Live => "Settings saved. The running guest uses them now.".into(),
        Applied::Later(text) => format!("Settings saved. {text}"),
    };
    Ok((id, note))
}

/// Take, restore or delete a snapshot of a VM in any state.
async fn snapshots(
    page: Page,
    id: Option<Uuid>,
    name: String,
    keep: bool,
    progress: Arc<AtomicU8>,
) -> Result<(Uuid, String)> {
    let id = id.context("select a VM")?;
    let lib = Library::open()?;
    let note = match page {
        Page::Restore(target) => {
            let restored = lib.get(id)?.snapshot(&target.to_string())?.name.clone();
            let kept = control::restore(&lib, id, target, keep).await?;
            let state = control::state(&lib, id).await.label();
            let mut note = format!("Restored “{restored}”. The VM is {state}.");
            if let Some(kept) = kept {
                note += &format!(" Saved “{}”.", kept.name);
            }
            note
        }
        Page::DeleteSnapshot(target) => {
            control::edit(&lib, id, Edit::DeleteSnapshot(target)).await?;
            "Snapshot deleted.".into()
        }
        _ => {
            let progress = |percent| progress.store(percent, Ordering::Relaxed);
            let s = control::snapshot(&lib, id, name, progress).await?;
            format!("Created snapshot “{}”.", s.name)
        }
    };
    Ok((id, note))
}

async fn blocking<T: Send + 'static>(
    job: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T, String> {
    tokio::task::spawn_blocking(job)
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| format!("{e:#}"))
}
impl App {
    fn new() -> (Self, Task<Msg>) {
        let mut app = Self {
            page: Page::Home,
            appearance: Appearance::System,
            items: vec![],
            unreadable: vec![],
            selection: None,
            search: String::new(),
            form: Form::default(),
            snapshot_name: String::new(),
            keep_current: true,
            preview: None,
            pending: false,
            job: None,
            draft: Draft::default(),
            folder: transfer::downloads(),
            saving: None,
            close_request: None,
            loading: false,
            reload: false,
            notice: None,
            error: None,
            host: None,
        };
        let first = app.update(Msg::Refresh);
        (
            app,
            Task::batch([
                first,
                Task::perform(blocking(control::doctor), |r| Msg::Host(r.err())),
            ]),
        )
    }
    fn matching(&self) -> (Vec<&Item>, Vec<&Unreadable>) {
        let needle = self.search.trim().to_lowercase();
        let matches = |text: &str| text.to_lowercase().contains(&needle);
        let items = self.items.iter();
        let unreadable = self.unreadable.iter();
        (
            items
                .filter(|i| matches(&i.vm.name) || matches(i.vm.guest_name()))
                .collect(),
            unreadable.filter(|vm| matches(&vm.label())).collect(),
        )
    }
    /// Whether another VM has this name, also one that cannot be used.
    fn is_taken(&self, name: &str, own: Option<Uuid>) -> bool {
        let same = |other: &str| other.to_lowercase() == name.to_lowercase();
        let mut items = self.items.iter().filter(|i| Some(i.vm.id) != own);
        let mut names = self.unreadable.iter().filter_map(|vm| vm.name.as_deref());
        items.any(|i| same(&i.vm.name)) || names.any(same)
    }
    fn name_error(&self) -> Option<String> {
        if let Err(e) = bluevm_core::validate_name(&self.form.name) {
            return Some(e.to_string());
        }
        // A VM can keep its own name.
        let own = match self.page {
            Page::Edit | Page::EditRunning => self.selection,
            _ => None,
        };
        if self.is_taken(&self.form.name, own) {
            return Some("A VM with this name already exists.".into());
        }
        None
    }
    fn selected(&self) -> Option<&Item> {
        self.items.iter().find(|i| Some(i.vm.id) == self.selection)
    }
    fn selected_unreadable(&self) -> Option<&Unreadable> {
        let mut all = self.unreadable.iter();
        all.find(|vm| Some(vm.id) == self.selection)
    }
    fn clone_name(&self, source: &str) -> String {
        for n in 1.. {
            let suffix = if n == 1 {
                " copy".into()
            } else {
                format!(" copy ({n})")
            };
            let stem = &source[..source.floor_char_boundary((64 - suffix.len()).min(source.len()))];
            let name = format!("{}{suffix}", stem.trim_end());
            if !self.is_taken(&name, None) {
                return name;
            }
        }
        unreachable!()
    }

    fn start_clone(&mut self, snapshot: Option<Uuid>) -> Task<Msg> {
        let Some(item) = self.selected() else {
            return Task::none();
        };
        if item.state != State::Stopped || !item.vm.installed || self.name_error().is_some() {
            return Task::none();
        }
        let Ok(resources) = self.form.resources() else {
            return Task::none();
        };
        let id = item.vm.id;
        let options = bluevm_core::CloneOptions {
            name: self.form.name.clone(),
            snapshot,
            cpus: Some(resources.cpus),
            memory_mib: Some(resources.memory_mib),
            display: Some(resources.display),
            resolution: Some(resources.resolution),
            audio: Some(resources.audio),
            microphone: Some(resources.microphone),
            clipboard: Some(resources.clipboard),
            network: Some(self.form.mode),
            join: match self.form.joined.trim() {
                "" => Join::Leave,
                name => Join::Network(name.into()),
            },
        };
        let total = u64::from(item.vm.disk_gib) << 30;
        let job = Job::new(JobKind::Clone, options.name.clone(), total);
        self.start(job, move |lib, job| {
            let vm = lib.clone_vm(id, options, |progress| job.report(progress))?;
            let note = format!("Cloned “{}”. The VM is stopped.", vm.name);
            Ok(End::Done(vm.id, note))
        })
    }
    fn update(&mut self, msg: Msg) -> Task<Msg> {
        match msg {
            Msg::Close(id) => {
                if self.job.is_none() {
                    return window::close(id);
                }
                self.close_request = Some(id);
            }
            Msg::KeepWorking => self.close_request = None,
            Msg::CancelJob => {
                if let Some(job) = &self.job {
                    job.cancel.store(true, Ordering::Relaxed);
                }
            }
            Msg::Theme(t) => self.appearance = t,
            Msg::Host(e) => self.host = e,
            Msg::Dismiss => {
                self.error = None;
                self.notice = None;
            }
            Msg::Tick => {
                if let Some(saving) = &self.saving {
                    let percent = saving.load(Ordering::Relaxed);
                    self.notice = Some(format!("Saving the snapshot…  {percent}%"));
                }
            }
            // A restore stops and starts the VM, so its dialog keeps the state
            // from before.
            Msg::Refresh if self.pending && matches!(self.page, Page::Restore(_)) => (),
            Msg::Refresh if !self.loading && self.job.is_none() => {
                self.loading = true;
                return Task::perform(
                    async {
                        let (lib, mut found) = blocking(|| {
                            let lib = Library::open()?;
                            let found = lib.list()?;
                            let items = found.vms;
                            let items = items
                                .into_iter()
                                .map(|vm| {
                                    let error = std::fs::read_to_string(
                                        lib.dir(vm.id).join(bluevm_core::ERROR),
                                    )
                                    .ok();
                                    let old = |s: &&Snapshot| {
                                        let memory = s.memory.as_ref();
                                        memory.is_some_and(|memory| {
                                            memory.is_unencrypted(&lib.dir(vm.id)).unwrap_or(false)
                                        })
                                    };
                                    let old = vm.snapshots().iter().filter(old);
                                    Item {
                                        unencrypted: old.map(|s| s.id).collect(),
                                        used: lib.disk_usage(vm.id).ok(),
                                        memory: None,
                                        vm,
                                        state: State::Stopped,
                                        error,
                                    }
                                })
                                .collect();
                            let unreadable = found.unreadable;
                            Ok((lib, Inventory { items, unreadable }))
                        })
                        .await?;
                        for item in &mut found.items {
                            item.state = control::state(&lib, item.vm.id).await;
                            if item.state == State::Running {
                                let memory = control::memory(item.vm.id).await;
                                item.memory = memory.ok().map(|memory| memory.used);
                            }
                        }
                        Ok(found)
                    },
                    Msg::Loaded,
                );
            }
            Msg::Loaded(result) => {
                self.loading = false;
                // An in-flight inventory read may predate the new VM.
                if std::mem::take(&mut self.reload) {
                    return self.update(Msg::Refresh);
                }
                match result {
                    Ok(found) => {
                        self.items = found.items;
                        self.unreadable = found.unreadable;
                    }
                    Err(e) => {
                        self.error = Some(e);
                        return Task::none();
                    }
                }
                if self.selected().is_none() {
                    if !matches!(self.page, Page::Create | Page::Import) {
                        self.page = Page::Home
                    }
                    if self.selected_unreadable().is_none() {
                        let first = self.items.first().map(|i| i.vm.id);
                        self.selection = first.or(self.unreadable.first().map(|vm| vm.id));
                    }
                    self.preview = None;
                }
                if let Some(item) = self.selected()
                    && item.state == State::Running
                    && self.page == Page::Home
                {
                    let id = item.vm.id;
                    return Task::perform(control::request(id, Action::Preview), move |r| {
                        Msg::Preview(
                            id,
                            r.ok()
                                .filter(|d| d.len() == 320 * 180 * 4)
                                .map(|d| image::Handle::from_rgba(320, 180, d)),
                        )
                    });
                } else {
                    self.preview = None
                }
            }
            Msg::Preview(id, frame)
                if self.page == Page::Home
                    && Some(id) == self.selection
                    && self.selected().is_some_and(|i| i.state == State::Running) =>
            {
                self.preview = frame
            }
            Msg::Ended(result) => return self.ended(result),
            Msg::Completed(result) => {
                self.pending = false;
                self.saving = None;
                self.reload = self.loading;
                match result {
                    Ok((id, note)) => {
                        if matches!(self.page, Page::Create | Page::Clone(_) | Page::Import) {
                            self.search.clear();
                        }
                        self.selection = Some(id);
                        self.page = if self.page.is_snapshot() {
                            self.snapshot_name.clear();
                            Page::Snapshots
                        } else {
                            Page::Home
                        };
                        self.notice = Some(note);
                        self.preview = None;
                    }
                    Err(e) => {
                        self.notice = None;
                        self.error = Some(e);
                    }
                }
                return self.update(Msg::Refresh);
            }
            _ if self.pending => return Task::none(),
            Msg::Search(s) => self.search = s,
            Msg::Select(id) => {
                self.snapshot_name.clear();
                self.selection = Some(id);
                self.preview = None;
                self.page = Page::Home;
                self.notice = None;
                self.error = None;
                return self.update(Msg::Refresh);
            }
            Msg::Navigate(page) => {
                self.page = page;
                self.draft = Draft::default();
                if page == Page::CopyOut {
                    self.draft.folder.clone_from(&self.folder);
                }
                if matches!(page, Page::Restore(_)) {
                    self.keep_current = true;
                }
                self.error = None;
                self.notice = None;
                if page == Page::Create {
                    self.form = Form::default()
                }
                if matches!(page, Page::Edit | Page::EditRunning | Page::Clone(_))
                    && let Some(i) = self.selected()
                {
                    let cloning = matches!(page, Page::Clone(_));
                    self.form = Form {
                        name: if cloning {
                            self.clone_name(&i.vm.name)
                        } else {
                            i.vm.name.clone()
                        },
                        iso: i.vm.iso.display().to_string(),
                        image: Some(Ok(Detected {
                            image: match &i.vm.custom_iso {
                                Some(custom) => Candidate::Custom(custom.label.clone()),
                                None => Candidate::Catalog(i.vm.installer_id),
                            },
                            direct: true,
                            uefi: true,
                            bios: true,
                            ide: i.vm.ide,
                            bsd: i.vm.bsd,
                            default_memory_mib: None,
                            windows: i.vm.windows.as_ref().map(|_| windows::Media {
                                name: "Windows",
                                tested: true,
                                supports_uefi: true,
                                win11: false,
                            }),
                        })),
                        drivers: (i.vm.windows.as_ref())
                            .map_or_else(String::new, |w| w.drivers.display().to_string()),
                        allow_unverified: i.vm.custom_iso.is_some(),
                        firmware: i.vm.firmware(),
                        firmware_edited: true,
                        ide: i.vm.ide,
                        ide_edited: true,
                        security: i.vm.security(),
                        security_edited: true,
                        ram_edited: true,
                        cpus: i.vm.cpus,
                        cpus_edited: true,
                        ram: i.vm.memory_mib.to_string(),
                        display: i.vm.display,
                        display_edited: true,
                        resolution: i.vm.resolution,
                        audio: i.vm.audio,
                        microphone: i.vm.microphone,
                        clipboard: i.vm.clipboard,
                        disk: i.vm.disk_gib.to_string(),
                        disk_edited: true,
                        min_disk: i.vm.disk_gib,
                        mode: i.vm.network.mode,
                        joined: (i.vm.network.joined.as_ref())
                            .map_or_else(String::new, |joined| joined.name.clone()),
                        forwards: if cloning {
                            vec![]
                        } else {
                            i.vm.network
                                .forwards
                                .iter()
                                .map(|f| ForwardDraft {
                                    protocol: f.protocol,
                                    host: f.host.to_string(),
                                    guest: f.guest.to_string(),
                                    lan: f.lan,
                                })
                                .collect()
                        },
                        shares: if cloning {
                            vec![]
                        } else {
                            i.vm.shares
                                .iter()
                                .map(|s| ShareDraft {
                                    name: s.name.clone(),
                                    path: s.path.display().to_string(),
                                    read_only: s.read_only,
                                })
                                .collect()
                        },
                        disc: (i.vm.disc.as_ref())
                            .map_or_else(String::new, |disc| disc.display().to_string()),
                        force_disc: false,
                        resume_after_sign_in: i.vm.resume_after_sign_in,
                    }
                }
            }
            Msg::Name(v) => self.form.name = v,
            Msg::SnapshotName(v) => self.snapshot_name = v,
            Msg::KeepCurrent(v) => self.keep_current = v,
            Msg::Download(url) => {
                use windows_sys::Win32::UI::{
                    Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL,
                };
                let wide: Vec<u16> = url.encode_utf16().chain([0]).collect();
                // SAFETY: only a static, NUL-terminated catalog HTTPS URL is passed.
                let result = unsafe {
                    ShellExecuteW(
                        std::ptr::null_mut(),
                        std::ptr::null(),
                        wide.as_ptr(),
                        std::ptr::null(),
                        std::ptr::null(),
                        SW_SHOWNORMAL,
                    )
                };
                if result as isize <= 32 {
                    self.error = Some(format!("Could not open your browser. Download from {url}"));
                }
            }
            Msg::Iso(path) => {
                self.form.iso = path.clone();
                if self.page == Page::Create {
                    self.form.image = None;
                    self.form.allow_unverified = false;
                    self.form.suggest();
                    if !path.is_empty() {
                        return Task::perform(
                            async move {
                                let p = std::path::PathBuf::from(&path);
                                let image = blocking(move || {
                                    // A path can still be incomplete while typing.
                                    p.is_file().then(|| bluevm_core::detect_iso(&p)).transpose()
                                })
                                .await
                                .transpose();
                                (path, image)
                            },
                            |(path, image)| Msg::Detected(path, image),
                        );
                    }
                }
            }
            Msg::Detected(path, image) if self.page == Page::Create && self.form.iso == path => {
                self.form.image = image;
                self.form.suggest();
                if self.form.is_windows() && self.form.drivers.is_empty() {
                    // Next to the other ISO, or where another VM has it.
                    let sibling = PathBuf::from(&path).with_file_name(windows::DRIVERS.filename);
                    let other = |item: &Item| Some(item.vm.windows.as_ref()?.drivers.clone());
                    let known = [sibling].into_iter();
                    let mut known = known.chain(self.items.iter().filter_map(other));
                    if let Some(path) = known.find(|path| path.is_file()) {
                        self.form.drivers = path.display().to_string();
                    }
                }
            }
            Msg::Drivers(path) => self.form.drivers = path,
            Msg::AllowUnverified(v) => self.form.allow_unverified = v,
            Msg::Firmware(v) => {
                self.form.firmware_edited = true;
                self.form.firmware = v;
                if v != Firmware::Bios {
                    self.form.ide = false;
                } else if !self.form.ide_edited {
                    self.form.ide =
                        !self.form.is_windows() && self.form.detected().is_some_and(|d| d.ide);
                }
            }
            Msg::Ide(v) => {
                self.form.ide_edited = true;
                self.form.ide = v;
            }
            Msg::Security(v) => {
                self.form.security_edited = true;
                self.form.security = v;
            }
            Msg::Cpus(v) => {
                self.form.cpus_edited = true;
                self.form.cpus = v;
            }
            Msg::Display(d) => {
                self.form.display = d;
                self.form.display_edited = true;
            }
            Msg::Resolution(r) => self.form.resolution = r,
            Msg::Audio(a) => self.form.audio = a,
            Msg::Microphone(on) => self.form.microphone = on,
            Msg::Clipboard(c) => self.form.clipboard = c,
            Msg::Ram(v) => {
                self.form.ram_edited = true;
                self.form.ram = v
            }
            Msg::Disk(v) => {
                self.form.disk_edited = true;
                self.form.disk = v;
            }
            Msg::Network(mode) => self.form.mode = mode,
            Msg::Joined(name) => self.form.joined = name,
            Msg::Copy(text) => return iced::clipboard::write(text),
            Msg::ResumeAfterSignIn(on) => self.form.resume_after_sign_in = on,
            Msg::AddForward => self.form.forwards.push(Default::default()),
            Msg::RemoveForward(i) if i < self.form.forwards.len() => {
                self.form.forwards.remove(i);
            }
            Msg::ForwardProtocol(i, protocol) => {
                if let Some(rule) = self.form.forwards.get_mut(i) {
                    rule.protocol = protocol;
                }
            }
            Msg::ForwardLan(i, lan) => {
                if let Some(rule) = self.form.forwards.get_mut(i) {
                    rule.lan = lan;
                }
            }
            Msg::HostPort(i, v) => {
                if let Some(rule) = self.form.forwards.get_mut(i) {
                    rule.host = v;
                }
            }
            Msg::GuestPort(i, v) => {
                if let Some(rule) = self.form.forwards.get_mut(i) {
                    rule.guest = v;
                }
            }
            Msg::AddShare if self.form.shares.len() < MAX_SHARES => {
                self.form.shares.push(ShareDraft::default());
            }
            Msg::RemoveShare(i) if i < self.form.shares.len() => {
                self.form.shares.remove(i);
            }
            Msg::ShareName(i, v) => {
                if let Some(share) = self.form.shares.get_mut(i) {
                    share.name = v;
                }
            }
            Msg::SharePath(i, v) => {
                if let Some(share) = self.form.shares.get_mut(i) {
                    share.path = v;
                }
            }
            Msg::ShareAccess(i, access) => {
                if let Some(share) = self.form.shares.get_mut(i) {
                    share.read_only = access.is_read_only();
                }
            }
            Msg::PickShare(i) => {
                return Task::perform(
                    async move {
                        let path = rfd::AsyncFileDialog::new()
                            .pick_folder()
                            .await
                            .map(|f| f.path().to_owned());
                        (i, path)
                    },
                    |(i, path)| Msg::PickedShare(i, path),
                );
            }
            Msg::PickedShare(i, Some(path)) => {
                if let Some(share) = self.form.shares.get_mut(i) {
                    if share.name.trim().is_empty() {
                        share.name = suggest_share_name(&path);
                    }
                    share.path = path.display().to_string();
                }
            }
            Msg::Transfer(edit) => return self.edit_draft(edit),
            Msg::Disc(path) => self.form.disc = path,
            Msg::ForceDisc(on) => self.form.force_disc = on,
            Msg::PickedDisc(Some(path)) => self.form.disc = path.display().to_string(),
            Msg::Pick | Msg::PickDrivers | Msg::PickDisc => {
                let (kind, done): (_, fn(_) -> _) = match msg {
                    Msg::Pick => ("Installation image", Msg::Picked),
                    Msg::PickDisc => ("Disc image", Msg::PickedDisc),
                    _ => ("Windows drivers", Msg::PickedDrivers),
                };
                return Task::perform(
                    async move {
                        rfd::AsyncFileDialog::new()
                            .add_filter(kind, &["iso"])
                            .pick_file()
                            .await
                            .map(|f| f.path().to_owned())
                    },
                    done,
                );
            }
            Msg::PickedDrivers(Some(path)) => self.form.drivers = path.display().to_string(),
            Msg::Picked(Some(path)) => {
                if self.pending
                    || matches!(self.page, Page::Clone(_) | Page::Export | Page::CopyOut)
                {
                    return Task::none();
                }
                if is_export(&path) || self.page == Page::Import {
                    return self.open_import(Some(path));
                }
                // The drive of an installed VM.
                if matches!(self.page, Page::Edit | Page::EditRunning)
                    && self.selected().is_some_and(|item| item.vm.installed)
                {
                    return self.update(Msg::PickedDisc(Some(path)));
                }
                if !matches!(self.page, Page::Create | Page::Edit) {
                    self.form = Form::default();
                    self.page = Page::Create
                }
                if self.form.is_windows()
                    && path
                        .file_name()
                        .is_some_and(|name| name == windows::DRIVERS.filename)
                {
                    self.form.drivers = path.display().to_string();
                } else if self.page == Page::Create
                    || self.selected().is_some_and(|i| !i.vm.installed)
                {
                    return self.update(Msg::Iso(path.display().to_string()));
                }
            }
            Msg::Submit | Msg::Control(_) | Msg::Start | Msg::StartFromDisc | Msg::Eject => {
                if let (Msg::Submit, Page::Clone(snapshot)) = (&msg, self.page) {
                    return self.start_clone(snapshot);
                }
                let id = self.selection;
                let page = self.page;
                let form = self.form.clone();
                let snapshot_name = self.snapshot_name.clone();
                let keep = self.keep_current;
                let state = self.selected().map(|item| item.state);
                let resuming = state == Some(State::Suspended);
                let progress = Arc::new(AtomicU8::new(0));
                self.pending = true;
                self.error = None;
                self.notice = Some(
                    match msg {
                        Msg::Start if resuming => "Resuming the VM…",
                        Msg::Start => "Starting the VM…",
                        Msg::StartFromDisc => "Starting the VM from its disc…",
                        Msg::Eject => "Ejecting the disc…",
                        Msg::Control(Action::Suspend) => "Suspending the VM…",
                        Msg::Control(Action::Reclaim) => "Freeing unused disk space…",
                        Msg::Control(Action::ReclaimMemory) => "Returning unused memory…",
                        Msg::Submit if page == Page::Compact => "Consolidating disk layers…",
                        Msg::Submit if page == Page::Snapshots => {
                            if state == Some(State::Running) {
                                self.saving = Some(progress.clone());
                            }
                            "Saving the snapshot…"
                        }
                        Msg::Submit if matches!(page, Page::Restore(_)) => {
                            "Restoring the snapshot…"
                        }
                        Msg::Submit if page == Page::Create => {
                            "Verifying the installation image and creating the disk…"
                        }
                        Msg::Submit if page == Page::EditRunning => "Applying the changes…",
                        _ => "Working…",
                    }
                    .into(),
                );
                return Task::perform(
                    async move {
                        if matches!(msg, Msg::Submit) && page == Page::EditRunning {
                            return change(id, form).await.map_err(|e| format!("{e:#}"));
                        }
                        if matches!(msg, Msg::Submit) && page.is_snapshot() && page != Page::Compact
                        {
                            return snapshots(page, id, snapshot_name, keep, progress)
                                .await
                                .map_err(|e| format!("{e:#}"));
                        }
                        if matches!(msg, Msg::Submit) && page != Page::Force {
                            return blocking(move || {
                                let lib = Library::open()?;
                                if page == Page::Create {
                                    let network = form.network()?;
                                    let shares = form.shares()?;
                                    let resources = form.resources()?;
                                    let disk = form.disk_size()?;
                                    let drivers =
                                        form.is_windows().then(|| form.drivers.trim().into());
                                    let uefi = form.firmware == Firmware::Uefi;
                                    let ide = form.firmware == Firmware::Bios
                                        && !form.is_windows()
                                        && form.ide;
                                    let vm = lib.create(
                                        form.name,
                                        form.iso.into(),
                                        drivers,
                                        form.allow_unverified,
                                        form.firmware,
                                        uefi.then_some(form.security.tpm),
                                        uefi.then_some(form.security.secure_boot),
                                        ide,
                                        Resources {
                                            memory_mib: form
                                                .ram_edited
                                                .then_some(resources.memory_mib),
                                            cpus: resources.cpus,
                                            display: resources.display,
                                            resolution: resources.resolution,
                                            audio: resources.audio,
                                            microphone: resources.microphone,
                                            clipboard: resources.clipboard,
                                        },
                                        disk,
                                        network,
                                        shares,
                                    )?;
                                    return Ok((
                                        vm.id,
                                        format!(
                                            "VM created. Start it to install {}.",
                                            vm.guest_name()
                                        ),
                                    ));
                                }
                                let id = id.context("select a VM")?;
                                if page == Page::Compact {
                                    lib.compact(id)?;
                                    let note = "Disk consolidated. All snapshots preserved.";
                                    Ok((id, note.into()))
                                } else if page == Page::Delete {
                                    lib.delete(id)?;
                                    Ok((id, "VM and disk deleted.".into()))
                                } else if page == Page::Discard {
                                    lib.discard_state(id)?;
                                    Ok((id, "Saved state discarded. The VM is stopped.".into()))
                                } else {
                                    let network = form.network()?;
                                    let shares = form.shares()?;
                                    let resources = form.resources()?;
                                    let disk = form.disk_size()?;
                                    let vm = lib.get(id)?;
                                    // It can be missing, so it comes first.
                                    if let Some(disc) = form.disc_edit(&vm) {
                                        lib.apply(id, disc)?;
                                    }
                                    let sign_in = form.sign_in_edit(&vm);
                                    let iso = PathBuf::from(form.iso);
                                    let drivers = PathBuf::from(form.drivers.trim());
                                    let new = |w: windows::Windows| w.drivers != drivers;
                                    lib.settings(
                                        id,
                                        resources,
                                        form.security,
                                        disk,
                                        (vm.iso != iso).then_some(iso),
                                        vm.windows.is_some_and(new).then_some(drivers),
                                        network,
                                        shares,
                                    )?;
                                    if let Some(sign_in) = sign_in {
                                        lib.apply(id, sign_in)?;
                                    }
                                    lib.apply(id, Edit::Rename(form.name))?;
                                    Ok((id, "Settings saved.".into()))
                                }
                            })
                            .await;
                        }
                        let id = id.ok_or("select a VM")?;
                        if matches!(msg, Msg::Eject) {
                            let eject = async {
                                let edit = Edit::Disc {
                                    path: None,
                                    force: false,
                                };
                                control::edit(&Library::open()?, id, edit).await
                            };
                            let applied = eject.await.map_err(|e| format!("{e:#}"))?;
                            let note = match applied {
                                Applied::Later(text) => format!("Disc ejected. {text}"),
                                _ => "Disc ejected.".into(),
                            };
                            return Ok((id, note));
                        }
                        if matches!(msg, Msg::Start | Msg::StartFromDisc) {
                            let from_disc = matches!(msg, Msg::StartFromDisc);
                            let lib = Library::open().map_err(|e| e.to_string())?;
                            if from_disc {
                                control::start_from_disc(&lib, id).await
                            } else {
                                control::start(&lib, id).await
                            }
                            .map_err(|e| format!("{e:#}"))?;
                            let note = if from_disc {
                                "VM started from its disc. The next restart uses the disk again."
                            } else if resuming {
                                "VM resumed."
                            } else {
                                "VM started."
                            };
                            return Ok((id, note.into()));
                        }
                        if matches!(msg, Msg::Control(Action::Suspend)) {
                            let lib = Library::open().map_err(|e| e.to_string())?;
                            control::suspend(&lib, id)
                                .await
                                .map_err(|e| format!("{e:#}"))?;
                            return Ok((id, "VM suspended.".into()));
                        }
                        if matches!(msg, Msg::Control(Action::Reclaim)) {
                            let lib = Library::open().map_err(|e| e.to_string())?;
                            let bytes = control::reclaim(&lib, id)
                                .await
                                .map_err(|e| format!("{e:#}"))?;
                            let note = if bytes < 1 << 20 {
                                "There was no unused disk space to free.".into()
                            } else {
                                format!("Windows got {} back.", bluevm_core::size_label(bytes))
                            };
                            return Ok((id, note));
                        }
                        if matches!(msg, Msg::Control(Action::ReclaimMemory)) {
                            let bytes = control::reclaim_memory(id)
                                .await
                                .map_err(|e| format!("{e:#}"))?;
                            let note = if bytes < 1 << 20 {
                                "There was no unused memory to return.".into()
                            } else {
                                let size = bluevm_core::size_label(bytes);
                                format!("Windows got {size} of memory back.")
                            };
                            return Ok((id, note));
                        }
                        let action = if let Msg::Control(a) = msg {
                            a
                        } else {
                            Action::Force
                        };
                        control::request(id, action)
                            .await
                            .map_err(|e| format!("{e:#}"))?;
                        Ok((
                            id,
                            match action {
                                Action::Show => "Console opened.",
                                Action::Force => "Power off requested.",
                                Action::Restart => {
                                    "Restart requested. Confirm shutdown in the guest if prompted."
                                }
                                _ => "Shutdown requested. Confirm in the guest if prompted.",
                            }
                            .into(),
                        ))
                    },
                    Msg::Completed,
                );
            }
            _ => (),
        }
        Task::none()
    }
}
