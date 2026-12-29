//! Exporting a VM to a file, importing one, and copying files out of a guest,
//! with the progress that clones also use.
use super::*;
use bluevm_core::{EXTENSION, ExportFile, InventoryError, Progress, control::CopyOut};
use std::os::windows::ffi::OsStringExt;
use windows_sys::Win32::{
    System::Com::CoTaskMemFree,
    UI::Shell::{FOLDERID_Downloads, SHGetKnownFolderPath},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum JobKind {
    Clone,
    Export,
    Import,
    Check,
    CopyOut,
}
impl JobKind {
    pub(super) fn title(self) -> &'static str {
        match self {
            Self::Clone => "Cloning virtual machine",
            Self::Export => "Exporting virtual machine",
            Self::Import => "Importing virtual machine",
            Self::Check => "Checking exported file",
            Self::CopyOut => "Copying from the guest",
        }
    }
    /// The question before the window closes, and how to decline it.
    pub(super) fn close(self) -> (&'static str, &'static str) {
        match self {
            Self::Clone => ("Cancel this copy and close BlueVM?", "Keep cloning"),
            Self::Export => ("Cancel this export and close BlueVM?", "Keep exporting"),
            Self::Import => ("Cancel this import and close BlueVM?", "Keep importing"),
            Self::Check => ("Cancel this check and close BlueVM?", "Keep checking"),
            Self::CopyOut => ("Cancel this copy and close BlueVM?", "Keep copying"),
        }
    }
    fn canceled(self) -> &'static str {
        match self {
            Self::Clone => "Clone canceled.",
            Self::Export => "Export canceled.",
            Self::Import => "Import canceled.",
            Self::Check => "Check canceled.",
            Self::CopyOut => "Copy canceled. Files that are complete stay in the folder.",
        }
    }
}

/// Long work that shows its progress and can be canceled.
pub(super) struct Job {
    pub kind: JobKind,
    /// Of the VM or the file.
    pub name: String,
    pub processed: AtomicU64,
    /// Nothing until the work begins.
    pub total: AtomicU64,
    pub cancel: AtomicBool,
}
impl Job {
    pub(super) fn new(kind: JobKind, name: String, total: u64) -> Arc<Self> {
        Arc::new(Self {
            kind,
            name,
            processed: 0.into(),
            total: total.into(),
            cancel: false.into(),
        })
    }
    pub(super) fn report(&self, progress: Progress) -> ControlFlow<()> {
        self.processed.store(progress.processed, Ordering::Relaxed);
        self.total.store(progress.total, Ordering::Relaxed);
        match self.cancel.load(Ordering::Relaxed) {
            true => ControlFlow::Break(()),
            false => ControlFlow::Continue(()),
        }
    }
}

pub(super) fn is_canceled(error: &anyhow::Error) -> bool {
    matches!(error.downcast_ref(), Some(InventoryError::Canceled))
}

/// How a job ended.
#[derive(Debug, Clone)]
pub(super) enum End {
    /// Show this VM.
    Done(Uuid, String),
    Canceled(&'static str),
    Checked(String),
    /// The library already has a VM with the name in the file.
    Taken(String),
}

/// The folder for downloads, which can be on another drive.
pub(super) fn downloads() -> String {
    let mut path = std::ptr::null_mut();
    // SAFETY: the output is writable. Windows allocates a path that ends with a
    // zero, and wants it back also after an error.
    unsafe {
        let null = std::ptr::null_mut();
        let found = SHGetKnownFolderPath(&FOLDERID_Downloads, 0, null, &mut path) == 0;
        let mut text = String::new();
        if found {
            let len = (0..).take_while(|&i| *path.add(i) != 0).count();
            let wide = std::slice::from_raw_parts(path, len);
            text = std::ffi::OsString::from_wide(wide)
                .into_string()
                .unwrap_or_default();
        }
        CoTaskMemFree(path.cast());
        text
    }
}

/// A path as the user means it. Windows and file managers add quotes.
fn unquoted(path: &str) -> &str {
    let path = path.trim();
    let quoted = |quote| path.strip_prefix(quote)?.strip_suffix(quote);
    quoted('"').or_else(|| quoted('\'')).unwrap_or(path)
}

/// What the user enters on these pages.
#[derive(Clone, Default)]
pub(super) struct Draft {
    /// In the guest, if files come from there.
    pub path: String,
    /// Where files from the guest go.
    pub folder: String,
    /// The dialog of Windows has already asked about replacing this file.
    replace: Option<String>,
    password: String,
    repeat: String,
    no_password: bool,
    /// For the imported VM. Empty for the one in the file.
    pub name: String,
    /// Whether the file needs a password, or why it cannot be used.
    pub file: Option<Result<bool, String>>,
    /// Why the exported file may not fit.
    warning: Option<String>,
}

/// Unlike the draft, a message can end up in a log.
#[derive(Clone)]
pub(super) struct Secret(String);
impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Secret")
    }
}

#[derive(Debug, Clone)]
pub(super) enum Edit {
    Path(String),
    Password(Secret),
    Repeat(Secret),
    NoPassword(bool),
    Name(String),
    Folder(String),
    PickedFolder(Option<PathBuf>),
    Pick,
    /// The user has chosen this file for an export.
    Target(Option<PathBuf>),
    Warning(String, Option<String>),
    Opened(String, Option<Result<bool, String>>),
    Submit,
    Check,
}

pub(super) fn password(text: String) -> Edit {
    Edit::Password(Secret(text))
}
fn repeat(text: String) -> Edit {
    Edit::Repeat(Secret(text))
}

pub(super) fn is_export(path: &std::path::Path) -> bool {
    path.extension()
        .is_some_and(|e| e.eq_ignore_ascii_case(EXTENSION))
}

impl Draft {
    /// The file to write, and whether it may replace one.
    fn target(&self) -> (PathBuf, bool) {
        let text = self.path.trim();
        let path = |text: &str| std::path::absolute(text).unwrap_or_else(|_| text.into());
        if is_export(std::path::Path::new(text)) {
            (path(text), self.replace.as_ref() == Some(&self.path))
        } else {
            // Nobody has confirmed to replace this one.
            (path(&format!("{text}.{EXTENSION}")), false)
        }
    }

    /// The password for a new file, if the fields are complete.
    fn new_password(&self, has_tpm: bool) -> Option<Option<String>> {
        if self.no_password && !has_tpm {
            return Some(None);
        }
        let complete = !self.password.is_empty() && self.password == self.repeat;
        complete.then(|| Some(self.password.clone()))
    }
}

impl App {
    pub(super) fn open_import(&mut self, path: Option<PathBuf>) -> Task<Msg> {
        self.page = Page::Import;
        self.error = None;
        self.notice = None;
        self.draft = Draft::default();
        match path {
            Some(path) => self.edit_draft(Edit::Path(path.display().to_string())),
            None => Task::none(),
        }
    }

    pub(super) fn edit_draft(&mut self, edit: Edit) -> Task<Msg> {
        let draft = &mut self.draft;
        match edit {
            Edit::Path(path) => {
                draft.path = path.clone();
                draft.replace = None;
                draft.warning = None;
                draft.file = None;
                if self.page == Page::Import && !path.is_empty() {
                    return Task::perform(
                        async move {
                            let file = PathBuf::from(path.trim());
                            let opened = blocking(move || {
                                // A path can still be incomplete while typing.
                                let open = || ExportFile::open(&file).map(|f| f.needs_password());
                                file.is_file().then(open).transpose()
                            });
                            (path, opened.await.transpose())
                        },
                        |(path, file)| Msg::Transfer(Edit::Opened(path, file)),
                    );
                }
            }
            Edit::Opened(path, file) if path == draft.path => draft.file = file,
            Edit::Warning(path, warning) if path == draft.path => draft.warning = warning,
            Edit::Password(text) => draft.password = text.0,
            Edit::Repeat(text) => draft.repeat = text.0,
            Edit::NoPassword(on) => draft.no_password = on,
            Edit::Name(name) => draft.name = name,
            Edit::Folder(folder) => draft.folder = folder,
            Edit::PickedFolder(Some(folder)) => draft.folder = folder.display().to_string(),
            Edit::Pick if self.page == Page::CopyOut => {
                return Task::perform(
                    async {
                        let dialog = rfd::AsyncFileDialog::new();
                        dialog.pick_folder().await.map(|f| f.path().to_owned())
                    },
                    |folder| Msg::Transfer(Edit::PickedFolder(folder)),
                );
            }
            Edit::Pick if self.page == Page::Import => {
                return Task::perform(
                    async {
                        let dialog = rfd::AsyncFileDialog::new()
                            .add_filter("Exported virtual machine", &[EXTENSION]);
                        dialog.pick_file().await.map(|f| f.path().to_owned())
                    },
                    Msg::Picked,
                );
            }
            Edit::Pick => {
                let Some(name) = self.selected().map(|item| item.vm.name.clone()) else {
                    return Task::none();
                };
                // Windows does not allow these in file names.
                let name = name.replace(['<', '>', ':', '"', '/', '\\', '|', '?', '*'], "_");
                return Task::perform(
                    async move {
                        let dialog = rfd::AsyncFileDialog::new()
                            .add_filter("Exported virtual machine", &[EXTENSION])
                            .set_file_name(format!("{name}.{EXTENSION}"));
                        dialog.save_file().await.map(|f| f.path().to_owned())
                    },
                    |path| Msg::Transfer(Edit::Target(path)),
                );
            }
            Edit::Target(Some(path)) => {
                let text = path.display().to_string();
                draft.path = text.clone();
                draft.replace = Some(text.clone());
                draft.warning = None;
                let Some(id) = self.selection else {
                    return Task::none();
                };
                return Task::perform(
                    blocking(move || {
                        let dir = Library::open()?.dir(id);
                        Ok(bluevm_core::export_warning(&dir, &path))
                    }),
                    move |warning| {
                        Msg::Transfer(Edit::Warning(text.clone(), warning.ok().flatten()))
                    },
                );
            }
            Edit::Submit if self.page == Page::Import => return self.start_import(false),
            Edit::Submit if self.page == Page::CopyOut => return self.start_copy_out(),
            Edit::Submit => return self.start_export(),
            Edit::Check => return self.start_import(true),
            Edit::Opened(..)
            | Edit::Warning(..)
            | Edit::Target(None)
            | Edit::PickedFolder(None) => (),
        }
        Task::none()
    }

    pub(super) fn start(
        &mut self,
        job: Arc<Job>,
        work: impl FnOnce(&Library, &Job) -> Result<End> + Send + 'static,
    ) -> Task<Msg> {
        self.job = Some(job.clone());
        self.pending = true;
        self.error = None;
        self.notice = None;
        Task::perform(
            blocking(move || match work(&Library::open()?, &job) {
                Err(error) if is_canceled(&error) => Ok(End::Canceled(job.kind.canceled())),
                result => result,
            }),
            Msg::Ended,
        )
    }

    /// Whether an export can begin.
    pub(super) fn export_ready(&self) -> bool {
        let Some(item) = self.selected() else {
            return false;
        };
        item.state == State::Stopped
            && item.vm.installed
            && !self.draft.path.trim().is_empty()
            && self.draft.new_password(item.vm.has_tpm()).is_some()
    }

    fn start_export(&mut self) -> Task<Msg> {
        if !self.export_ready() {
            return Task::none();
        }
        let vm = self.selected().unwrap().vm.clone();
        let password = self.draft.new_password(vm.has_tpm()).unwrap();
        let (path, replace) = self.draft.target();
        let job = Job::new(JobKind::Export, vm.name.clone(), 0);
        self.start(job, move |lib, job| {
            let report = |progress| job.report(progress);
            let bytes = lib.export(vm.id, &path, password.as_deref(), replace, report)?;
            let size = bluevm_core::size_label(bytes);
            let note = format!("Exported “{}” to {}  ({size}).", vm.name, path.display());
            Ok(End::Done(vm.id, note))
        })
    }

    pub(super) fn copy_out_ready(&self) -> bool {
        let running = self.selected().is_some_and(|i| i.state == State::Running);
        let filled = |text: &str| !unquoted(text).is_empty();
        running && filled(&self.draft.path) && filled(&self.draft.folder)
    }

    fn start_copy_out(&mut self) -> Task<Msg> {
        if !self.copy_out_ready() {
            return Task::none();
        }
        let vm = self.selected().unwrap().vm.clone();
        self.folder.clone_from(&self.draft.folder);
        let files = CopyOut {
            paths: vec![unquoted(&self.draft.path).into()],
            folder: unquoted(&self.draft.folder).into(),
        };
        let job = Job::new(JobKind::CopyOut, vm.name.clone(), 0);
        self.start(job, move |lib, job| {
            anyhow::ensure!(files.folder.is_absolute(), "Choose a folder on this PC.");
            let copy = control::copy_out(lib, vm.id, &files, |progress| job.report(progress));
            let done = tokio::runtime::Handle::current().block_on(copy);
            if done.is_err() && job.cancel.load(Ordering::Relaxed) {
                return Err(InventoryError::Canceled.into());
            }
            let done = done?;
            let count = match done.done_files {
                1 => "1 file".into(),
                n => format!("{n} files"),
            };
            let target = done.target.as_ref().unwrap_or(&files.folder).display();
            let mut note = format!("Copied {count} to {target}.");
            if let Some(skipped) = done.skipped_note() {
                note += &format!(" {skipped}.");
            }
            Ok(End::Done(vm.id, note))
        })
    }

    /// Whether an import or a check can begin.
    pub(super) fn import_ready(&self) -> bool {
        match self.draft.file {
            Some(Ok(needs_password)) => !needs_password || !self.draft.password.is_empty(),
            _ => false,
        }
    }

    pub(super) fn import_name_error(&self) -> Option<String> {
        let name = &self.draft.name;
        if name.is_empty() {
            return None;
        }
        if self.is_taken(name, None) {
            return Some("A VM with this name already exists.".into());
        }
        bluevm_core::validate_name(name)
            .err()
            .map(|e| e.to_string())
    }

    fn start_import(&mut self, check: bool) -> Task<Msg> {
        if !self.import_ready() || (!check && self.import_name_error().is_some()) {
            return Task::none();
        }
        let path = PathBuf::from(self.draft.path.trim());
        let password = (self.draft.file == Some(Ok(true))).then(|| self.draft.password.clone());
        let name = (!self.draft.name.is_empty()).then(|| self.draft.name.clone());
        let label = path.file_name().unwrap_or_default().to_string_lossy();
        let kind = if check {
            JobKind::Check
        } else {
            JobKind::Import
        };
        self.start(Job::new(kind, label.into(), 0), move |lib, job| {
            let file = ExportFile::open(&path)?;
            let report = |progress| job.report(progress);
            if check {
                let found = file.check(password.as_deref(), report)?;
                let snapshots = match found.vm.snapshots().len() {
                    0 => "no snapshots".into(),
                    1 => "1 snapshot".into(),
                    n => format!("{n} snapshots"),
                };
                return Ok(End::Checked(format!(
                    "The file is complete and undamaged. It has “{}” from {} with {snapshots}, and needs {}.",
                    found.vm.name,
                    found.created_utc,
                    bluevm_core::size_label(found.bytes)
                )));
            }
            match lib.import(file, password.as_deref(), name, report) {
                Ok(vm) => {
                    let note = format!("Imported “{}”. The VM is stopped.", vm.name);
                    Ok(End::Done(vm.id, note))
                }
                Err(error) => match error.downcast_ref() {
                    Some(InventoryError::Duplicate(name)) => Ok(End::Taken(name.clone())),
                    _ => Err(error),
                },
            }
        })
    }

    pub(super) fn ended(&mut self, result: Result<End, String>) -> Task<Msg> {
        self.pending = false;
        if let Some(job) = self.job.take()
            && let Some(id) = self.close_request.take()
            && job.cancel.load(Ordering::Relaxed)
            && result.is_ok()
        {
            return window::close(id);
        }
        match result {
            Ok(End::Done(id, note)) => {
                self.draft = Draft::default();
                return self.update(Msg::Completed(Ok((id, note))));
            }
            Ok(End::Canceled(note)) => {
                self.notice = Some(note.into());
                if matches!(self.page, Page::Clone(_)) {
                    self.page = Page::Home;
                }
            }
            Ok(End::Checked(note)) => self.notice = Some(note),
            Ok(End::Taken(name)) => {
                self.draft.name = self.clone_name(&name);
                self.error = Some(format!(
                    "A VM named “{name}” already exists. Import this one as “{}”, or enter another name.",
                    self.draft.name
                ));
            }
            Err(error) => self.error = Some(error),
        }
        self.reload = self.loading;
        self.update(Msg::Refresh)
    }
}

mod pages {
    use super::super::view::*;
    use super::*;
    use iced::{
        Alignment::Center,
        Fill,
        widget::{checkbox, column, container, row, rule, scrollable, space, text, text_input},
    };

    fn edit(message: Edit) -> Msg {
        Msg::Transfer(message)
    }

    impl App {
        fn path_field(&self) -> Ui<'_> {
            row![
                text_input("Path to file", &self.draft.path)
                    .on_input(|path| edit(Edit::Path(path)))
                    .size(15)
                    .padding(8),
                action("Browse…", edit(Edit::Pick)).style(outline)
            ]
            .spacing(10)
            .into()
        }

        fn page<'a>(&self, title: &'a str, body: Ui<'a>, buttons: Ui<'a>) -> Ui<'a> {
            column![
                heading(title),
                scrollable(container(body).padding(iced::Padding::default().right(16)))
                    .width(Fill)
                    .height(Fill),
                rule::horizontal(1),
                row![
                    space().width(Fill),
                    action("Cancel", Msg::Navigate(Page::Home)).style(outline),
                    buttons
                ]
                .spacing(10)
                .align_y(Center)
            ]
            .spacing(14)
            .into()
        }

        pub(crate) fn export_view(&self) -> Ui<'_> {
            let Some(item) = self.selected() else {
                return welcome();
            };
            let vm = &item.vm;
            let has_tpm = vm.has_tpm();
            let snapshots = match vm.snapshots().len() {
                0 => "No snapshots".into(),
                1 => "1 snapshot, without its memory".into(),
                n => format!("{n} snapshots, without their memory"),
            };
            let mut contents = column![
                value("VM", &vm.name),
                value("Disk", format!("{} GiB    ·    {snapshots}", vm.disk_gib)),
                hint(bluevm_core::EXPORT_NOTE),
                label("File"),
                self.path_field()
            ]
            .spacing(9);
            if let Some(warning) = &self.draft.warning {
                contents = contents.push(text(warning).size(13).style(text::warning));
            }
            if item.state != State::Stopped {
                let note = "Shut down the VM first.";
                contents = contents.push(text(note).size(13).style(text::danger));
            }
            let mut secret = column![].spacing(9);
            let open = self.draft.no_password && !has_tpm;
            if !open {
                let field = |title, content: &str, message: fn(String) -> Edit| {
                    column![
                        label(title),
                        text_input("", content)
                            .secure(true)
                            .on_input(move |text| edit(message(text)))
                            .on_submit(edit(Edit::Submit))
                            .size(15)
                            .padding(8)
                    ]
                    .spacing(7)
                    .width(Fill)
                };
                secret = secret
                    .push(
                        row![
                            field("Password", &self.draft.password, password),
                            field("Repeat the password", &self.draft.repeat, repeat)
                        ]
                        .spacing(14),
                    )
                    .push(
                        text("Nobody can recover a lost password.")
                            .size(13)
                            .style(text::warning),
                    );
                if !self.draft.repeat.is_empty() && self.draft.password != self.draft.repeat {
                    let note = "The passwords are different.";
                    secret = secret.push(text(note).size(13).style(text::danger));
                }
            }
            secret = secret.push(if has_tpm {
                hint("This VM has a TPM, whose keys must not be readable. The file needs a password.")
            } else {
                checkbox(self.draft.no_password)
                    .label("Export without a password")
                    .on_toggle(|on| edit(Edit::NoPassword(on)))
                    .into()
            });
            if open {
                let note = "Everybody who has the file can read the VM's disk.";
                secret = secret.push(text(note).size(13).style(text::warning));
            }
            let body = column![
                section('\u{e74e}', "Exported file", contents),
                section('\u{e72e}', "Password", secret)
            ]
            .spacing(12);
            let ready = self.export_ready() && !self.pending;
            let submit = action("Export VM", edit(Edit::Submit))
                .on_press_maybe(ready.then_some(edit(Edit::Submit)));
            self.page("Export virtual machine", body.into(), submit.into())
        }

        pub(crate) fn copy_out_view(&self) -> Ui<'_> {
            let Some(item) = self.selected() else {
                return welcome();
            };
            let windows = item.vm.windows.is_some();
            let (example, user) = match windows {
                true => (r"C:\Users\me\Documents\report.pdf", "SYSTEM"),
                false => ("/home/me/Documents/report.pdf", "root"),
            };
            let guest = column![
                text_input(example, &self.draft.path)
                    .on_input(|path| edit(Edit::Path(path)))
                    .on_submit(edit(Edit::Submit))
                    .size(15)
                    .padding(8),
                hint("The whole path of a file or folder. Links, devices and pipes are left out."),
            ]
            .spacing(9);
            let folder = column![
                row![
                    text_input("Path to folder", &self.draft.folder)
                        .on_input(|folder| edit(Edit::Folder(folder)))
                        .on_submit(edit(Edit::Submit))
                        .size(15)
                        .padding(8),
                    action("Browse…", edit(Edit::Pick)).style(outline)
                ]
                .spacing(10),
                hint("Nothing in this folder is replaced. A name that is taken gets a number."),
            ]
            .spacing(9);
            let mut about = column![hint(format!(
                "The guest agent reads the files as {user}, so it also reaches those of other users."
            ))]
            .spacing(7);
            if !windows {
                about = about.push(hint("The guest needs the package qemu-guest-agent."));
            }
            let mut body = column![
                value("VM", &item.vm.name),
                section('\u{e8a5}', "In the guest", guest),
                section('\u{e8b7}', "Folder on this PC", folder),
                section('\u{e946}', "What happens", about)
            ]
            .spacing(12);
            if item.state != State::Running {
                let note = "The VM is not running.";
                body = body.push(text(note).size(13).style(text::danger));
            }
            let ready = self.copy_out_ready() && !self.pending;
            let submit = action("Copy", edit(Edit::Submit))
                .on_press_maybe(ready.then_some(edit(Edit::Submit)));
            self.page("Copy from the guest", body.into(), submit.into())
        }

        pub(crate) fn import_view(&self) -> Ui<'_> {
            let draft = &self.draft;
            let mut contents = column![label("File"), self.path_field()].spacing(9);
            match &draft.file {
                None => {
                    let note = "Choose a file that BlueVM has exported.";
                    contents = contents.push(hint(note));
                }
                Some(Err(error)) => {
                    contents = contents.push(text(error).size(13).style(text::danger));
                }
                Some(Ok(false)) => {
                    contents = contents.push(hint("This file has no password."));
                }
                Some(Ok(true)) => {
                    contents = contents.push(label("Password")).push(
                        text_input("", &draft.password)
                            .secure(true)
                            .on_input(|text| edit(password(text)))
                            .on_submit(edit(Edit::Submit))
                            .size(15)
                            .padding(8),
                    );
                }
            }
            contents = contents.push(label("Name")).push(
                text_input("Keep the name in the file", &draft.name)
                    .on_input(|name| edit(Edit::Name(name)))
                    .size(15)
                    .padding(8),
            );
            let name_error = self.import_name_error();
            let named = name_error.is_none();
            if let Some(error) = name_error {
                contents = contents.push(text(error).size(13).style(text::danger));
            }
            let about = column![
                hint("The VM keeps its hardware ID and network address, unless this library already has it. Then it gets new ones."),
                hint(bluevm_core::EXPORT_NOTE),
                hint("Only import files from people you trust. BlueVM checks the file, but not the system in it."),
            ]
            .spacing(7);
            let body = column![
                section('\u{e8b5}', "Exported file", contents),
                section('\u{e946}', "What happens", about)
            ]
            .spacing(12);
            let ready = self.import_ready() && !self.pending;
            let buttons = row![
                action("Check file", edit(Edit::Check))
                    .style(outline)
                    .on_press_maybe(ready.then_some(edit(Edit::Check))),
                action("Import VM", edit(Edit::Submit))
                    .on_press_maybe((ready && named).then_some(edit(Edit::Submit)))
            ]
            .spacing(10);
            self.page("Import virtual machine", body.into(), buttons.into())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_lose_their_quotes() {
        for (text, expected) in [
            (r#" "C:\a b" "#, r"C:\a b"),
            ("'/home/me/a'", "/home/me/a"),
            ("/home/me/\"a", "/home/me/\"a"),
            ("\"", "\""),
            (" ", ""),
        ] {
            assert_eq!(unquoted(text), expected);
        }
        let folder = downloads();
        assert!(std::path::Path::new(&folder).is_absolute(), "{folder}");
    }

    #[test]
    fn only_a_confirmed_file_is_replaced() {
        let draft = |path: &str, replace: Option<&str>| Draft {
            path: path.into(),
            replace: replace.map(Into::into),
            ..Draft::default()
        };
        for (path, replace, file, may_replace) in [
            (r"D:\a.bluevm", None, r"D:\a.bluevm", false),
            (r"D:\a.bluevm", Some(r"D:\a.bluevm"), r"D:\a.bluevm", true),
            (r"D:\a.bluevm", Some(r"D:\b.bluevm"), r"D:\a.bluevm", false),
            (r"D:\VM 1.2", Some(r"D:\VM 1.2"), r"D:\VM 1.2.bluevm", false),
        ] {
            let expected = (PathBuf::from(file), may_replace);
            assert_eq!(draft(path, replace).target(), expected);
        }
    }
}
