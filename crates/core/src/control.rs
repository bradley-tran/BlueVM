//! Local runner protocol. Each connection carries a single request.
use crate::{
    ERROR, Edit, InventoryError, Join, Library, NETWORK_NEEDS_STOP, Progress, Snapshot, Uuid,
    check_start,
};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    io,
    ops::ControlFlow,
    os::windows::process::CommandExt,
    path::PathBuf,
    process::{Command, Stdio},
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::windows::named_pipe::{ClientOptions, NamedPipeClient, NamedPipeServer, ServerOptions},
    time::{sleep, timeout},
};
use windows_sys::Win32::{
    Foundation::{ERROR_PIPE_BUSY, LocalFree},
    Security::{Authorization::*, SECURITY_ATTRIBUTES},
    System::Threading::{CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW},
};

/// Bytes per second that a hard disk reads even when it is busy.
const SLOWEST_LOAD: u64 = 20 << 20;

const LIMIT: Duration = Duration::from_secs(3);
/// A runner gives up on an edit well before this.
const EDIT_LIMIT: Duration = Duration::from_secs(60);
/// These come after the bytes of the first actions. A length and a body follow,
/// which is the edit as JSON or the name of the snapshot.
const EDIT: u8 = 9;
const SNAPSHOT: u8 = 10;
/// Copy the files with these paths, a list as JSON, into the guest.
const COPY: u8 = 12;
const MAX_BODY: usize = 64 << 10;
/// Copy files out of the guest. The body is a `CopyOut` as JSON.
const COPY_OUT: u8 = 17;
/// Run a command in the guest. The body is a list as JSON.
const EXEC: u8 = 20;
/// For the command with the number in the body.
const EXEC_RESULT: u8 = 21;
const CANCEL_EXEC: u8 = 22;
/// Enough for a thousand files at any depth.
const MAX_PATHS: usize = 1 << 20;
/// The largest answer to an action, a preview.
const MAX_ANSWER: usize = 320 * 180 * 4;
/// What the guest agent keeps of each output of a command.
pub const MAX_OUTPUT: usize = 16 << 20;
/// What runners answer to a request from a later version.
const UNKNOWN_ACTION: &str = "invalid action";
const UNKNOWN_EDIT: &str = "the VM does not know this change";
const OLD_RUNNER: &str =
    "the VM still runs with an older version of BlueVM. Shut it down and start it again first";

#[derive(Debug, Clone, Copy)]
pub enum Action {
    Status,
    Show,
    Shutdown,
    Force,
    Restart,
    Preview,
    Suspend,
    /// Ask the guest to free the disk space that it does not use.
    Reclaim,
    /// Whether that is still going on, or the reason why it failed.
    ReclaimStatus,
    /// The same for a snapshot. While it goes on, the answer is the percentage
    /// of the memory already saved, plus one.
    SnapshotStatus,
    /// Answered with a `CopyStatus` as JSON.
    CopyStatus,
    CancelCopy,
    /// The same for files on their way out of the guest.
    CopyOutStatus,
    CancelCopyOut,
    /// Return memory to Windows that the guest can do without.
    ReclaimMemory,
    /// Answered with a `MemoryStatus` as JSON.
    MemoryStatus,
}

/// What a running VM takes from the RAM of the PC.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryStatus {
    /// Bytes at the moment.
    pub used: u64,
    /// Whether the VM is returning memory because of a request.
    pub running: bool,
    /// Bytes that Windows got back from the last request.
    pub returned: u64,
    /// Why the last request failed.
    pub error: Option<String>,
}

impl MemoryStatus {
    /// The answer to `Action::MemoryStatus`.
    pub fn encode(&self) -> Result<Vec<u8>> {
        Ok(serde_json::to_vec(self)?)
    }
}

/// How far the files are on their way into a guest.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CopyStatus {
    /// Which job this is about. Zero before the first one.
    pub job: u64,
    /// The present file.
    pub file: String,
    pub files: usize,
    pub done_files: usize,
    /// Bytes.
    pub copied: u64,
    pub total: u64,
    pub finished: bool,
    pub error: Option<String>,
    /// The error of the job before this one, if any.
    pub before: Option<String>,
    /// Links and devices, which only stay out of copies from the guest.
    #[serde(default)]
    pub skipped: usize,
    /// Where the first file or folder from the guest is now.
    #[serde(default)]
    pub target: Option<PathBuf>,
}

impl CopyStatus {
    /// What to say about files that were left out.
    pub fn skipped_note(&self) -> Option<String> {
        match self.skipped {
            0 => None,
            1 => Some("1 link or device was left out".into()),
            n => Some(format!("{n} links or devices were left out")),
        }
    }

    /// The answer to `Action::CopyStatus`.
    pub fn encode(&self) -> Result<Vec<u8>> {
        Ok(serde_json::to_vec(self)?)
    }
}

/// What to copy out of a guest.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CopyOut {
    /// Absolute paths in the guest.
    pub paths: Vec<String>,
    /// An existing folder on this PC.
    pub folder: PathBuf,
}

/// How a command in the guest ended.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ExecResult {
    pub exit_code: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    /// The output was longer than the guest agent can keep.
    pub truncated: bool,
}

impl ExecResult {
    /// The answer to `Request::ExecResult`, which is empty while the command
    /// runs.
    pub fn encode(&self) -> Vec<u8> {
        let mut answer = vec![self.truncated.into()];
        answer.extend(self.exit_code.to_le_bytes());
        answer.extend((self.stdout.len() as u32).to_le_bytes());
        answer.extend(&self.stdout);
        answer.extend(&self.stderr);
        answer
    }

    fn decode(answer: &[u8]) -> Option<Self> {
        let (&truncated, rest) = answer.split_first()?;
        let (code, rest) = rest.split_first_chunk()?;
        let (len, rest) = rest.split_first_chunk()?;
        let (stdout, stderr) = rest.split_at_checked(u32::from_le_bytes(*len) as usize)?;
        Some(Self {
            exit_code: i32::from_le_bytes(*code),
            stdout: stdout.into(),
            stderr: stderr.into(),
            truncated: truncated != 0,
        })
    }
}

pub enum Request {
    Action(Action),
    /// Answered with nothing if the guest already sees the change, or else with
    /// a sentence that says when it will.
    Edit(Edit),
    /// Take a snapshot with this name. The answer does not wait for it.
    Snapshot(String),
    /// Copy these files into the guest. Answered with the number of the job.
    Copy(Vec<PathBuf>),
    /// Copy files out of the guest. Answered with the number of the job.
    CopyOut(CopyOut),
    /// Run a command in the guest. Answered with its number.
    Exec(Vec<String>),
    /// Answered with an `ExecResult`, or with nothing while the command runs.
    ExecResult(u64),
    CancelExec(u64),
}

#[derive(Debug, PartialEq, Eq)]
pub enum Applied {
    /// The VM is not running.
    Stopped,
    Live,
    /// Saved, but the running guest does not see it yet.
    Later(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Stopped,
    Busy,
    Running,
    Suspended,
}
impl State {
    pub fn label(self) -> &'static str {
        match self {
            Self::Stopped => "stopped",
            Self::Busy => "busy",
            Self::Running => "running",
            Self::Suspended => "suspended",
        }
    }
}

/// Snapshot work holds the same lease as a runner. Only offer power and
/// console controls when a runner actually answers on its control pipe.
pub async fn state(lib: &Library, id: Uuid) -> State {
    if !lib.busy(id) {
        match lib.get(id) {
            Ok(vm) if vm.suspended.is_some() => State::Suspended,
            _ => State::Stopped,
        }
    } else if request(id, Action::Status).await.is_ok() {
        State::Running
    } else {
        State::Busy
    }
}
impl Action {
    fn byte(self) -> u8 {
        match self {
            Self::Status => 0,
            Self::Show => 1,
            Self::Shutdown => 2,
            Self::Force => 3,
            Self::Restart => 4,
            Self::Preview => 5,
            Self::Suspend => 6,
            Self::Reclaim => 7,
            Self::ReclaimStatus => 8,
            Self::SnapshotStatus => 11,
            Self::CopyStatus => 13,
            Self::CancelCopy => 14,
            Self::ReclaimMemory => 15,
            Self::MemoryStatus => 16,
            Self::CopyOutStatus => 18,
            Self::CancelCopyOut => 19,
        }
    }
    fn decode(v: u8) -> Result<Self> {
        Ok(match v {
            0 => Self::Status,
            1 => Self::Show,
            2 => Self::Shutdown,
            3 => Self::Force,
            4 => Self::Restart,
            5 => Self::Preview,
            6 => Self::Suspend,
            7 => Self::Reclaim,
            8 => Self::ReclaimStatus,
            11 => Self::SnapshotStatus,
            13 => Self::CopyStatus,
            14 => Self::CancelCopy,
            15 => Self::ReclaimMemory,
            16 => Self::MemoryStatus,
            18 => Self::CopyOutStatus,
            19 => Self::CancelCopyOut,
            _ => bail!(UNKNOWN_ACTION),
        })
    }
}
fn name(id: Uuid) -> String {
    format!(r"\\.\pipe\BlueVM-v1-{id}")
}
/// The first instance of a pipe fails if another process has one of that name.
pub(crate) fn listen(name: &str, first: bool) -> Result<NamedPipeServer> {
    // Only the local object owner can connect.
    let acl: Vec<u16> = "D:P(A;;GA;;;OW)\0".encode_utf16().collect();
    let mut sd = std::ptr::null_mut();
    // SAFETY: the descriptor is allocated by Windows, referenced only during
    // CreateNamedPipeW, and freed with the matching allocator on both paths.
    unsafe {
        if ConvertStringSecurityDescriptorToSecurityDescriptorW(
            acl.as_ptr(),
            SDDL_REVISION_1,
            &mut sd,
            std::ptr::null_mut(),
        ) == 0
        {
            return Err(std::io::Error::last_os_error().into());
        }
        let mut sa = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd,
            bInheritHandle: 0,
        };
        let pipe = ServerOptions::new()
            .first_pipe_instance(first)
            .reject_remote_clients(true)
            .create_with_security_attributes_raw(name, std::ptr::from_mut(&mut sa).cast());
        LocalFree(sd);
        Ok(pipe?)
    }
}
fn check_length(kind: u8, len: usize) -> Result<()> {
    match kind {
        COPY | COPY_OUT => ensure!(len <= MAX_PATHS, "too many files at once"),
        EXEC => ensure!(len <= MAX_PATHS, "the command is too long"),
        _ => ensure!(len <= MAX_BODY, "the change is too large"),
    }
    Ok(())
}
fn number(body: &[u8]) -> Result<u64> {
    Ok(u64::from_le_bytes(
        body.try_into().context("invalid number")?,
    ))
}
impl Request {
    async fn read(pipe: &mut NamedPipeServer) -> Result<Self> {
        let byte = pipe.read_u8().await?;
        if !matches!(
            byte,
            EDIT | SNAPSHOT | COPY | COPY_OUT | EXEC | EXEC_RESULT | CANCEL_EXEC
        ) {
            return Ok(Self::Action(Action::decode(byte)?));
        }
        let len = pipe.read_u32_le().await? as usize;
        check_length(byte, len)?;
        let mut body = vec![0; len];
        pipe.read_exact(&mut body).await?;
        Ok(match byte {
            EDIT => Self::Edit(serde_json::from_slice(&body).context(UNKNOWN_EDIT)?),
            COPY => Self::Copy(serde_json::from_slice(&body)?),
            COPY_OUT => Self::CopyOut(serde_json::from_slice(&body)?),
            EXEC => Self::Exec(serde_json::from_slice(&body)?),
            EXEC_RESULT => Self::ExecResult(number(&body)?),
            CANCEL_EXEC => Self::CancelExec(number(&body)?),
            _ => Self::Snapshot(String::from_utf8(body)?),
        })
    }
}

async fn answer(
    mut pipe: NamedPipeServer,
    handler: Arc<impl Fn(Request) -> Result<Vec<u8>> + Send + Sync + 'static>,
) -> Result<()> {
    let result = match timeout(LIMIT, Request::read(&mut pipe)).await? {
        // An edit can wait for the VM. Other requests go on meanwhile.
        Ok(request) => tokio::task::spawn_blocking(move || handler(request)).await?,
        Err(error) => Err(error),
    };
    let (status, body) = match result {
        Ok(data) => (0, data),
        Err(e) => (1, format!("{e:#}").into_bytes()),
    };
    let limit = match body.len() {
        ..=MAX_ANSWER => LIMIT,
        _ => EDIT_LIMIT,
    };
    timeout(limit, async {
        pipe.write_u8(status).await?;
        pipe.write_u32_le(body.len() as u32).await?;
        pipe.write_all(&body).await?;
        let _ = pipe.read_u8().await;
        Ok(())
    })
    .await?
}

pub async fn serve(
    id: Uuid,
    handler: impl Fn(Request) -> Result<Vec<u8>> + Sync + Send + 'static,
) -> Result<()> {
    let handler = Arc::new(handler);
    let mut next = listen(&name(id), true)?;
    loop {
        next.connect().await?;
        let client = next;
        next = listen(&name(id), false)?;
        tokio::spawn(answer(client, handler.clone()));
    }
}

async fn exchange(mut pipe: NamedPipeClient, message: &[u8], largest: usize) -> Result<Vec<u8>> {
    pipe.write_all(message).await?;
    let status = pipe.read_u8().await?;
    let len = pipe.read_u32_le().await? as usize;
    ensure!(len <= largest, "invalid runner response");
    let mut body = vec![0; len];
    pipe.read_exact(&mut body).await?;
    let _ = pipe.write_u8(0).await;
    ensure!(status == 0, "{}", String::from_utf8_lossy(&body));
    Ok(body)
}

/// Connect to the runner of a VM.
async fn connect(id: Uuid) -> io::Result<NamedPipeClient> {
    let started = Instant::now();
    loop {
        match ClientOptions::new().open(name(id)) {
            // Another client was faster, and the runner opens the pipe again.
            Err(error)
                if error.raw_os_error() == Some(ERROR_PIPE_BUSY as i32)
                    && started.elapsed() < LIMIT =>
            {
                sleep(Duration::from_millis(2)).await;
            }
            result => return result,
        }
    }
}

pub async fn request(id: Uuid, action: Action) -> Result<Vec<u8>> {
    let pipe = connect(id)
        .await
        .context("VM not running or control pipe unavailable")?;
    timeout(LIMIT, exchange(pipe, &[action.byte()], MAX_ANSWER))
        .await
        .context("runner timed out")?
}

/// Send a request with a body to the runner that holds the VM.
async fn send(id: Uuid, kind: u8, body: &[u8]) -> Result<Vec<u8>> {
    // Something other than a runner can hold the VM, such as a snapshot.
    let pipe = connect(id).await.map_err(|_| InventoryError::Busy)?;
    check_length(kind, body.len())?;
    let mut message = vec![kind];
    message.extend((body.len() as u32).to_le_bytes());
    message.extend(body);
    let largest = match kind {
        EXEC_RESULT => 2 * MAX_OUTPUT + 16,
        _ => MAX_ANSWER,
    };
    let Ok(answer) = timeout(EDIT_LIMIT, exchange(pipe, &message, largest)).await else {
        bail!("the VM does not answer. Check its settings before you try again");
    };
    let error = match answer {
        Ok(answer) => return Ok(answer),
        Err(error) => error,
    };
    let text = error.to_string();
    // Runners before v0.18 close the pipe when they see an unknown request.
    let closed = error.is::<io::Error>();
    if text == UNKNOWN_ACTION
        || text.starts_with(UNKNOWN_EDIT)
        || (closed && request(id, Action::Status).await.is_ok())
    {
        bail!(OLD_RUNNER);
    }
    Err(match closed {
        true => error.context("the VM stopped before it answered"),
        false => error,
    })
}

fn is_busy(error: &anyhow::Error) -> bool {
    matches!(error.downcast_ref(), Some(InventoryError::Busy))
}

/// Change a VM, whether it is stopped or running.
pub async fn edit(lib: &Library, id: Uuid, edit: Edit) -> Result<Applied> {
    let edit = edit.absolute()?;
    match lib.apply(id, edit.clone()) {
        Ok(_) => return Ok(Applied::Stopped),
        Err(e) if is_busy(&e) => (),
        Err(e) => return Err(e),
    }
    if let Edit::Network { joined, .. } = &edit {
        // A runner of an older version would ignore this part.
        ensure!(*joined == Join::Keep, NETWORK_NEEDS_STOP);
    }
    if edit.has_lan_forward() {
        // A runner of an older version would open the port for this PC only,
        // and report success. It does not know this action either.
        let known = request(id, Action::CopyOutStatus).await;
        let is_old = |e: &anyhow::Error| e.is::<io::Error>() || e.to_string() == UNKNOWN_ACTION;
        ensure!(!known.as_ref().is_err_and(is_old), OLD_RUNNER);
    }
    let later = send(id, EDIT, &serde_json::to_vec(&edit)?).await?;
    Ok(match later.is_empty() {
        true => Applied::Live,
        false => Applied::Later(String::from_utf8_lossy(&later).into()),
    })
}

/// Take a snapshot of a VM, which includes its memory unless it is stopped. A
/// running guest pauses meanwhile, and `progress` gets the percentage.
pub async fn snapshot(
    lib: &Library,
    id: Uuid,
    name: String,
    mut progress: impl FnMut(u8),
) -> Result<Snapshot> {
    match lib.create_snapshot(id, name.clone()) {
        Err(e) if is_busy(&e) => (),
        result => return result,
    }
    let known = lib.get(id)?.snapshots().to_vec();
    send(id, SNAPSHOT, name.as_bytes()).await?;
    loop {
        match request(id, Action::SnapshotStatus).await {
            Ok(status) if status.is_empty() => return lib.get(id)?.snapshot(&name).cloned(),
            Ok(status) => progress(status[0].saturating_sub(1)),
            Err(e) if e.is::<io::Error>() => {
                released(lib, id).await?;
                // The VM can stop as soon as the snapshot is complete.
                let vm = lib.get(id)?;
                if let Some(new) = vm
                    .snapshots()
                    .iter()
                    .find(|s| s.name == name && known.iter().all(|old| old.id != s.id))
                {
                    return Ok(new.clone());
                }
                bail!(
                    "the VM stopped before the snapshot was finished. {}",
                    last_error(lib, id)
                );
            }
            Err(e) => return Err(e),
        }
        sleep(Duration::from_millis(100)).await;
    }
}

/// Copy files into a running guest. `progress` can stop it, and files that are
/// complete stay there. Returns how many there are.
pub async fn copy(
    lib: &Library,
    id: Uuid,
    files: &[PathBuf],
    progress: impl FnMut(Progress) -> ControlFlow<()>,
) -> Result<CopyStatus> {
    ensure!(lib.busy(id), "the VM is not running");
    let job = number(&send(id, COPY, &serde_json::to_vec(files)?).await?)?;
    follow(id, job, Action::CopyStatus, Action::CancelCopy, progress).await
}

/// Copy files out of a running guest, in the same way.
pub async fn copy_out(
    lib: &Library,
    id: Uuid,
    files: &CopyOut,
    progress: impl FnMut(Progress) -> ControlFlow<()>,
) -> Result<CopyStatus> {
    ensure!(lib.busy(id), "the VM is not running");
    let job = number(&send(id, COPY_OUT, &serde_json::to_vec(files)?).await?)?;
    let (status, cancel) = (Action::CopyOutStatus, Action::CancelCopyOut);
    follow(id, job, status, cancel, progress).await
}

/// Run a command in a running guest and wait for its end. `cancel` can stop it.
pub async fn exec(
    lib: &Library,
    id: Uuid,
    command: &[String],
    mut cancel: impl FnMut() -> bool,
) -> Result<ExecResult> {
    ensure!(lib.busy(id), "the VM is not running");
    let job = send(id, EXEC, &serde_json::to_vec(command)?).await?;
    number(&job)?;
    let mut canceled = false;
    loop {
        // The runner waits a moment for the command, so this does not spin.
        let answer = match send(id, EXEC_RESULT, &job).await {
            Err(e) if e.is::<io::Error>() || is_busy(&e) => {
                bail!("the VM stopped before the command ended")
            }
            answer => answer?,
        };
        if !answer.is_empty() {
            return ExecResult::decode(&answer).context("invalid answer");
        }
        if !canceled && cancel() {
            canceled = true;
            send(id, CANCEL_EXEC, &job).await?;
        }
    }
}

async fn follow(
    id: Uuid,
    job: u64,
    ask: Action,
    cancel: Action,
    mut progress: impl FnMut(Progress) -> ControlFlow<()>,
) -> Result<CopyStatus> {
    let mut canceled = false;
    loop {
        let status = match request(id, ask).await {
            Ok(status) => serde_json::from_slice::<CopyStatus>(&status)?,
            Err(e) if e.is::<io::Error>() => bail!("the VM stopped before the files were copied"),
            Err(e) => return Err(e),
        };
        // Another job can already have followed.
        let error = match status.job == job {
            true => &status.error,
            false => &status.before,
        };
        if let Some(error) = error {
            bail!("{error}");
        }
        if status.finished || status.job != job {
            return Ok(status);
        }
        let now = Progress {
            processed: status.copied,
            total: status.total,
        };
        if progress(now).is_break() && !canceled {
            canceled = true;
            request(id, cancel).await?;
        }
        sleep(Duration::from_millis(100)).await;
    }
}

/// Go back to a snapshot. A VM that was running runs again afterwards. Returns
/// the snapshot of the present state that `keep` asks for.
pub async fn restore(
    lib: &Library,
    id: Uuid,
    target: Uuid,
    keep: bool,
) -> Result<Option<Snapshot>> {
    match lib.restore_snapshot(id, target, keep) {
        Err(e) if is_busy(&e) => (),
        result => return result,
    }
    // Find mistakes before the VM stops.
    lib.check_restore(id, target, keep)?;
    if keep {
        suspend(lib, id).await?;
    } else {
        request(id, Action::Force).await?;
        released(lib, id).await?;
    }
    let restored = lib.restore_snapshot(id, target, keep);
    // After an error, the VM goes on from where it was, or boots again if its
    // memory was not kept.
    match (restored, start(lib, id).await) {
        (Ok(previous), Ok(())) => Ok(previous),
        (Ok(_), Err(e)) => Err(e.context("the snapshot was restored, but the VM did not start")),
        (Err(e), Ok(())) if keep => Err(e.context("the VM runs on without a change")),
        (Err(e), Ok(())) => Err(e.context("the VM boots again with its current disk")),
        (Err(e), Err(_)) => Err(e.context("the VM has stopped, and its disk did not change")),
    }
}

/// Wait until the runner of a VM that has stopped lets go of it.
async fn released(lib: &Library, id: Uuid) -> Result<()> {
    let started = Instant::now();
    while lib.busy(id) {
        ensure!(started.elapsed() < EDIT_LIMIT, "the VM does not stop");
        sleep(Duration::from_millis(50)).await;
    }
    Ok(())
}
fn runner() -> Result<Command> {
    let system = std::env::var_os("SystemRoot").context("missing Windows system directory")?;
    ensure!(
        std::path::Path::new(&system)
            .join("System32/WinHvPlatform.dll")
            .is_file(),
        "WHP unavailable. Enable Windows Hypervisor Platform in optionalfeatures.exe and reboot"
    );
    let exe = std::env::current_exe()?.with_file_name("bluevm-runner.exe");
    ensure!(
        exe.is_file(),
        "bluevm-runner.exe is missing. Build or extract all three executables together"
    );
    let mut cmd = Command::new(exe);
    cmd.creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP);
    Ok(cmd)
}

/// Only the runner imports WinHvPlatform.dll. The manager and CLI must still
/// start and show actionable diagnostics when the optional feature is absent.
///
/// Returns why this PC cannot run Windows guests, if so.
pub fn doctor() -> Result<Option<String>> {
    let output = runner()?.arg("--doctor").output()?;
    ensure!(
        output.status.success(),
        "WHP check failed ({}). Enable Windows Hypervisor Platform and CPU virtualization, then reboot. {}",
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    );
    let note = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    Ok((!note.is_empty()).then_some(note))
}

/// Tells the runner to start from the disc in the DVD drive.
pub const FROM_DISC: &str = "--from-disc";

pub async fn start(lib: &Library, id: Uuid) -> Result<()> {
    launch(lib, id, false).await
}

/// Start from the disc in the DVD drive this once.
pub async fn start_from_disc(lib: &Library, id: Uuid) -> Result<()> {
    launch(lib, id, true).await
}

async fn launch(lib: &Library, id: Uuid, from_disc: bool) -> Result<()> {
    if lib.busy(id) {
        return Err(InventoryError::Busy.into());
    }
    if from_disc {
        let vm = lib.get(id)?;
        if vm.suspended.is_some() {
            return Err(InventoryError::Suspended.into());
        }
        tokio::task::spawn_blocking(move || check_start(&vm)).await??;
    }
    // Loading a large saved state from a hard disk can take minutes.
    let saved = lib.get(id)?.suspended.map_or(0, |s| s.bytes);
    let limit = Duration::from_secs(120 + saved / SLOWEST_LOAD);
    let mut child = runner()?
        .arg(id.to_string())
        .args(from_disc.then_some(FROM_DISC))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("launch bluevm-runner.exe. Build or extract the entire workspace together")?;
    let started = Instant::now();
    while started.elapsed() < limit {
        if let Some(status) = child.try_wait()? {
            bail!("runner exited ({status}) {}", last_error(lib, id))
        }
        if let Ok(data) = request(id, Action::Status).await
            && data == child.id().to_le_bytes()
        {
            return Ok(());
        }
        sleep(Duration::from_millis(100)).await;
    }
    bail!("VM has not signaled readiness. Check the runner log before retrying")
}

/// Suspend a running VM and wait until its runner has let go of it.
pub async fn suspend(lib: &Library, id: Uuid) -> Result<()> {
    request(id, Action::Suspend).await?;
    loop {
        if !lib.busy(id) {
            ensure!(
                lib.get(id)?.suspended.is_some(),
                "the VM stopped before it could be suspended. {}",
                last_error(lib, id)
            );
            return Ok(());
        }
        // The runner only answers again if the guest had to continue.
        if request(id, Action::Status).await.is_ok() {
            bail!("{}", last_error(lib, id));
        }
        sleep(Duration::from_millis(100)).await;
    }
}

/// Have a running guest discard what it does not use, and return how many bytes
/// Windows got back.
pub async fn reclaim(lib: &Library, id: Uuid) -> Result<u64> {
    let before = lib.disk_usage(id)?;
    request(id, Action::Reclaim).await?;
    // The runner gives up on a guest that does not answer.
    while !request(id, Action::ReclaimStatus).await?.is_empty() {
        sleep(Duration::from_millis(200)).await;
    }
    Ok(before.saturating_sub(lib.disk_usage(id)?))
}

/// What a running VM takes from the RAM of the PC.
pub async fn memory(id: Uuid) -> Result<MemoryStatus> {
    let status = request(id, Action::MemoryStatus).await.map_err(known)?;
    Ok(serde_json::from_slice(&status)?)
}

/// Have a running VM return memory that its guest can do without. Returns how
/// many bytes Windows got back.
pub async fn reclaim_memory(id: Uuid) -> Result<u64> {
    request(id, Action::ReclaimMemory).await.map_err(known)?;
    loop {
        // The runner gives up on a guest that does not cooperate.
        let status = memory(id).await?;
        if let Some(error) = status.error {
            bail!("{error}");
        }
        if !status.running {
            return Ok(status.returned);
        }
        sleep(Duration::from_millis(200)).await;
    }
}

/// Explain the answer of a runner that does not know an action.
fn known(error: anyhow::Error) -> anyhow::Error {
    match error.to_string() == UNKNOWN_ACTION {
        true => anyhow::anyhow!(OLD_RUNNER),
        false => error,
    }
}

fn last_error(lib: &Library, id: Uuid) -> String {
    std::fs::read_to_string(lib.dir(id).join(ERROR)).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Network, tests::sample};

    #[tokio::test]
    async fn local_control() -> Result<()> {
        let id = Uuid::new_v4();
        let task = tokio::spawn(serve(id, |a| {
            ensure!(matches!(a, Request::Action(Action::Status)), "denied");
            Ok(vec![42])
        }));
        tokio::task::yield_now().await;
        assert_eq!(request(id, Action::Status).await?, vec![42]);
        assert!(request(id, Action::Force).await.is_err());
        task.abort();
        Ok(())
    }

    #[tokio::test]
    async fn many_clients_at_once() -> Result<()> {
        let id = Uuid::new_v4();
        let task = tokio::spawn(serve(id, |_| Ok(vec![42])));
        tokio::task::yield_now().await;
        let clients: Vec<_> = (0..50)
            .map(|_| tokio::spawn(request(id, Action::Status)))
            .collect();
        for client in clients {
            assert_eq!(client.await??, [42]);
        }
        task.abort();
        Ok(())
    }

    #[tokio::test]
    async fn commands_end_with_their_result() -> Result<()> {
        let (_root, lib, id) = library()?;
        let run = |command: &str, stop: bool| {
            let (lib, command) = (&lib, [command.to_owned()]);
            async move { exec(lib, id, &command, || stop).await }
        };
        let error = run("ls", false).await.unwrap_err().to_string();
        assert_eq!(error, "the VM is not running");
        let _lease = lib.acquire(id)?;
        let error = run("ls", false).await.unwrap_err();
        assert!(is_busy(&error), "only a snapshot runs");

        let expected = ExecResult {
            exit_code: -5,
            stdout: vec![0xff; MAX_OUTPUT],
            stderr: vec![7; MAX_OUTPUT],
            truncated: true,
        };
        let (answer, polls) = (expected.encode(), std::sync::Mutex::new(0));
        let task = tokio::spawn(serve(id, move |request| {
            let mut polls = polls.lock().unwrap();
            match request {
                Request::Exec(command) if command == ["missing"] => bail!("not found"),
                Request::Exec(_) => return Ok(9u64.to_le_bytes().into()),
                Request::ExecResult(9) => *polls += 1,
                Request::CancelExec(9) => *polls = 100,
                _ => bail!("unexpected request"),
            }
            match *polls {
                2 | 101 => {
                    *polls = 0;
                    Ok(answer.clone())
                }
                _ => Ok(Vec::new()),
            }
        }));
        tokio::task::yield_now().await;
        for stop in [false, true] {
            assert!(run("ls", stop).await? == expected);
        }
        let error = run("missing", false).await.unwrap_err();
        assert_eq!(error.to_string(), "not found");
        task.abort();
        for bad in [&[][..], &[0; 8], &[0, 0, 0, 0, 0, 2, 0, 0, 0, 1]] {
            assert_eq!(ExecResult::decode(bad), None);
        }
        Ok(())
    }

    fn library() -> Result<(tempfile::TempDir, Library, Uuid)> {
        let root = tempfile::tempdir()?;
        let lib = Library::at(root.path().to_owned())?;
        let vm = crate::Vm {
            disk_gib: 16,
            ..sample()
        };
        let id = lib.insert(vm)?.id;
        Ok((root, lib, id))
    }

    fn forward(rule: &str) -> Edit {
        Edit::AddForward(rule.parse().unwrap())
    }

    #[tokio::test]
    async fn edits_go_to_the_owner_of_the_vm() -> Result<()> {
        let (_root, lib, id) = library()?;
        assert_eq!(edit(&lib, id, forward("1:1")).await?, Applied::Stopped);
        assert_eq!(lib.get(id)?.network.forwards.len(), 1);

        // Nobody answers for a VM that is busy in another way.
        let lease = lib.acquire(id)?;
        let error = edit(&lib, id, forward("2:2")).await.unwrap_err();
        assert!(matches!(error.downcast_ref(), Some(InventoryError::Busy)));

        let task = tokio::spawn(serve(id, |request| {
            let Request::Edit(Edit::AddForward(rule)) = request else {
                // Answered while the edit below is still waiting.
                return Ok(vec![42]);
            };
            match rule.guest.get() {
                2 => Ok(Vec::new()),
                3 => Ok(b"The guest has to restart.".to_vec()),
                4 => {
                    std::thread::sleep(Duration::from_secs(4));
                    Ok(Vec::new())
                }
                _ => Err(anyhow::anyhow!("inner").context("outer")),
            }
        }));
        tokio::task::yield_now().await;
        assert_eq!(edit(&lib, id, forward("2:2")).await?, Applied::Live);
        assert_eq!(
            edit(&lib, id, forward("3:3")).await?,
            Applied::Later("The guest has to restart.".into())
        );
        let error = edit(&lib, id, forward("5:5")).await.unwrap_err();
        assert_eq!(error.to_string(), "outer: inner");
        let (slow, status) = tokio::join!(edit(&lib, id, forward("4:4")), async {
            sleep(Duration::from_millis(200)).await;
            let started = Instant::now();
            let answer = request(id, Action::Status).await;
            answer.map(|_| started.elapsed())
        });
        assert_eq!(slow?, Applied::Live);
        assert!(status? < Duration::from_secs(1));
        // Only the owner writes the configuration.
        assert_eq!(lib.get(id)?.network.forwards.len(), 1);
        task.abort();
        drop(lease);
        Ok(())
    }

    #[tokio::test]
    async fn bad_edits_get_an_answer() -> Result<()> {
        let id = Uuid::new_v4();
        let task = tokio::spawn(serve(id, |_| Ok(Vec::new())));
        tokio::task::yield_now().await;
        let huge = (MAX_BODY as u32 + 1).to_le_bytes();
        for (message, expected) in [
            (vec![200], "invalid action"),
            ([&[EDIT][..], &huge].concat(), "too large"),
            (
                vec![EDIT, 2, 0, 0, 0, b'{', b'}'],
                "does not know this change",
            ),
        ] {
            let pipe = ClientOptions::new().open(name(id))?;
            let error = exchange(pipe, &message, MAX_ANSWER)
                .await
                .unwrap_err()
                .to_string();
            assert!(error.contains(expected), "{error}");
        }
        assert!(request(id, Action::Status).await.is_ok());
        task.abort();

        let (_root, lib, id) = library()?;
        let _lease = lib.acquire(id)?;
        let task = tokio::spawn(serve(id, |_| Ok(Vec::new())));
        tokio::task::yield_now().await;
        let forwards = (1..=8000)
            .map(|port| format!("{port}:{port}").parse())
            .collect::<Result<_>>()?;
        let mode = Network::default().mode;
        let huge = Edit::Network {
            mode,
            forwards: Some(forwards),
            joined: Default::default(),
        };
        let error = edit(&lib, id, huge).await.unwrap_err().to_string();
        assert_eq!(error, "the change is too large");
        task.abort();
        Ok(())
    }

    #[tokio::test]
    async fn snapshot_waits_for_the_runner() -> Result<()> {
        let (_root, lib, id) = library()?;
        let mut lease = lib.acquire(id)?;
        lease.vm.installed = true;
        lease.save()?;
        drop(lease);
        // Without a runner it happens here.
        let first = snapshot(&lib, id, "first".into(), |_| ()).await?;
        assert_eq!(lib.get(id)?.snapshots()[0].id, first.id);

        let lease = std::sync::Mutex::new(Some(lib.acquire(id)?));
        let polls = std::sync::atomic::AtomicU8::new(0);
        let task = tokio::spawn(serve(id, move |request| {
            let mut lease = lease.lock().unwrap();
            match request {
                Request::Snapshot(name) => {
                    polls.store(0, std::sync::atomic::Ordering::Relaxed);
                    ensure!(name != "refused", "refused");
                    lease.as_mut().unwrap().create_snapshot(name)?;
                }
                Request::Action(Action::SnapshotStatus) => {
                    let depth = lease.as_ref().unwrap().vm.depth();
                    if depth > 3 {
                        return Ok(vec![100]);
                    }
                    match polls.fetch_add(1, std::sync::atomic::Ordering::Relaxed) {
                        0 => return Ok(vec![1]),
                        1 => return Ok(vec![44]),
                        _ => ensure!(depth < 3, "disk full"),
                    }
                }
                _ => (),
            }
            Ok(Vec::new())
        }));
        tokio::task::yield_now().await;
        let mut seen = Vec::new();
        let second = snapshot(&lib, id, "second".into(), |p| seen.push(p)).await?;
        assert_eq!((second.name.as_str(), seen), ("second", vec![0, 43]));
        for (name, expected) in [("refused", "refused"), ("third", "disk full")] {
            let error = snapshot(&lib, id, name.into(), |_| ()).await.unwrap_err();
            assert_eq!(error.to_string(), expected);
        }

        // The VM stops before it can report that the snapshot is complete.
        let stop = async {
            while lib.get(id).unwrap().depth() < 4 {
                sleep(Duration::from_millis(10)).await;
            }
            task.abort();
        };
        let (last, ()) = tokio::join!(snapshot(&lib, id, "last".into(), |_| ()), stop);
        assert_eq!(last?.id, lib.get(id)?.snapshot("last")?.id);
        Ok(())
    }

    #[tokio::test]
    async fn copy_waits_for_its_own_job() -> Result<()> {
        let (_root, lib, id) = library()?;
        let copy = |name: &str, stop: bool| {
            let files = [PathBuf::from(name)];
            let lib = &lib;
            async move {
                let mut seen = Vec::new();
                let result = copy(lib, id, &files, |p| {
                    seen.push(p.processed);
                    match stop {
                        true => ControlFlow::Break(()),
                        false => ControlFlow::Continue(()),
                    }
                });
                (result.await.map_err(|e| e.to_string()), seen)
            }
        };
        let (result, _) = copy("a", false).await;
        assert_eq!(result.unwrap_err(), "the VM is not running");

        let _lease = lib.acquire(id)?;
        let state = std::sync::Mutex::new(CopyStatus {
            total: 3,
            ..Default::default()
        });
        let task = tokio::spawn(serve(id, move |request| {
            let mut state = state.lock().unwrap();
            match request {
                Request::Copy(files) => {
                    let file = files[0].to_str().unwrap();
                    ensure!(file != "refused", "refused");
                    state.job += 1;
                    state.file = file.into();
                    (state.copied, state.finished) = (0, false);
                    return Ok(state.job.to_le_bytes().to_vec());
                }
                Request::Action(Action::CancelCopy) => {
                    (state.error, state.finished) = (Some("Canceled".into()), true);
                }
                Request::Action(Action::CopyStatus) => {
                    let status = state.encode();
                    match (state.file.as_str(), state.copied) {
                        ("overtaken", 1) => {
                            state.job += 1;
                            state.before = Some("disk full".into());
                        }
                        ("a", 3) => state.finished = true,
                        _ => state.copied += 1,
                    }
                    return status;
                }
                _ => (),
            }
            Ok(Vec::new())
        }));
        tokio::task::yield_now().await;
        let (result, seen) = copy("a", false).await;
        assert_eq!((result.unwrap().job, seen), (1, vec![0, 1, 2, 3]));
        let (result, _) = copy("refused", false).await;
        assert_eq!(result.unwrap_err(), "refused");
        let (result, _) = copy("overtaken", false).await;
        assert_eq!(result.unwrap_err(), "disk full");
        let (result, _) = copy("b", true).await;
        assert_eq!(result.unwrap_err(), "Canceled");
        let many = vec![PathBuf::from("x".repeat(1000)); 1100];
        let error = super::copy(&lib, id, &many, |_| ControlFlow::Continue(())).await;
        assert_eq!(error.unwrap_err().to_string(), "too many files at once");
        task.abort();
        Ok(())
    }

    #[tokio::test]
    async fn names_change_in_every_state() -> Result<()> {
        let (_root, lib, id) = library()?;
        lib.insert(crate::Vm {
            name: "Other".into(),
            disk_gib: 16,
            ..sample()
        })?;
        let rename = |name: &str| Edit::Rename(name.into());
        let is_taken = |error: anyhow::Error| {
            matches!(error.downcast_ref(), Some(InventoryError::Duplicate(_)))
        };
        assert_eq!(edit(&lib, id, rename("New")).await?, Applied::Stopped);
        assert_eq!(lib.find("new")?.id, id);
        // The VM itself does not count as another one.
        assert_eq!(edit(&lib, id, rename("NEW")).await?, Applied::Stopped);
        assert!(is_taken(edit(&lib, id, rename("other")).await.unwrap_err()));
        assert!(edit(&lib, id, rename("-x")).await.is_err());
        assert_eq!(lib.get(id)?.name, "NEW");

        let mut lease = lib.acquire(id)?;
        std::fs::write(lease.new_state_file()?, b"x")?;
        lease.publish_state()?;
        lease.set_suspended(1)?;
        drop(lease);
        assert_eq!(edit(&lib, id, rename("Asleep")).await?, Applied::Stopped);
        assert!(lib.get(id)?.suspended.is_some());

        // As a runner does it.
        let lease = std::sync::Mutex::new(lib.acquire(id)?);
        let task = tokio::spawn(serve(id, move |request| {
            if let Request::Edit(edit) = request {
                let mut lease = lease.lock().unwrap();
                let vm = lease.vm.edited(edit, &lease.dir)?;
                lease.commit(vm)?;
            }
            Ok(Vec::new())
        }));
        tokio::task::yield_now().await;
        assert_eq!(edit(&lib, id, rename("Awake")).await?, Applied::Live);
        let error = edit(&lib, id, rename("OTHER")).await.unwrap_err();
        assert_eq!(error.to_string(), "a VM named OTHER already exists");
        assert_eq!(lib.get(id)?.name, "Awake");
        task.abort();
        Ok(())
    }

    #[tokio::test]
    async fn old_runner_is_named_as_the_reason() -> Result<()> {
        let (_root, lib, id) = library()?;
        let _lease = lib.acquire(id)?;
        let task = tokio::spawn(async move {
            let mut next = listen(&name(id), true)?;
            loop {
                next.connect().await?;
                let mut client = next;
                next = listen(&name(id), false)?;
                // As in v0.17, which drops the pipe on an unknown byte.
                if client.read_u8().await? == 0 {
                    client.write_all(&[0, 0, 0, 0, 0]).await?;
                    let _ = client.read_u8().await;
                }
            }
            #[allow(unreachable_code)]
            Ok::<(), anyhow::Error>(())
        });
        tokio::task::yield_now().await;
        let error = edit(&lib, id, forward("1:1")).await.unwrap_err();
        assert!(error.to_string().contains("older version"), "{error}");
        task.abort();

        // As in v0.18, which answers.
        let (_root, lib, id) = library()?;
        let _lease = lib.acquire(id)?;
        let task = tokio::spawn(serve(id, |request| {
            Err(match request {
                Request::Edit(_) => anyhow::anyhow!("unknown variant").context(UNKNOWN_EDIT),
                _ => anyhow::anyhow!(UNKNOWN_ACTION),
            })
        }));
        tokio::task::yield_now().await;
        let error = edit(&lib, id, Edit::Rename("x".into())).await.unwrap_err();
        assert!(error.to_string().contains("older version"), "{error}");
        let error = snapshot(&lib, id, "x".into(), |_| ()).await.unwrap_err();
        assert!(error.to_string().contains("older version"), "{error}");
        let files = CopyOut {
            paths: vec!["/a".into()],
            folder: ".".into(),
        };
        for error in [
            exec(&lib, id, &["ls".into()], || false).await.unwrap_err(),
            copy_out(&lib, id, &files, |_| ControlFlow::Continue(()))
                .await
                .unwrap_err(),
            memory(id).await.unwrap_err(),
            reclaim_memory(id).await.unwrap_err(),
        ] {
            assert!(error.to_string().contains("older version"), "{error}");
        }
        task.abort();

        // As in v0.27, which would take a forward for the LAN without this part.
        let (_root, lib, id) = library()?;
        let _lease = lib.acquire(id)?;
        let task = tokio::spawn(serve(id, |request| match request {
            Request::Edit(_) => Ok(Vec::new()),
            _ => bail!(UNKNOWN_ACTION),
        }));
        tokio::task::yield_now().await;
        assert_eq!(edit(&lib, id, forward("1:1")).await?, Applied::Live);
        let error = edit(&lib, id, forward("lan:1:1")).await.unwrap_err();
        assert!(error.to_string().contains("older version"), "{error}");
        task.abort();
        Ok(())
    }

    #[tokio::test]
    async fn memory_comes_back() -> Result<()> {
        use std::sync::atomic::{AtomicU32, Ordering};
        for error in [None, Some("no driver".to_owned())] {
            let id = Uuid::new_v4();
            let (asked, expected) = (AtomicU32::new(0), error.clone());
            let task = tokio::spawn(serve(id, move |request| match request {
                Request::Action(Action::ReclaimMemory) => Ok(Vec::new()),
                Request::Action(Action::MemoryStatus) => {
                    let running = asked.fetch_add(1, Ordering::SeqCst) < 2;
                    MemoryStatus {
                        used: 5,
                        running,
                        returned: if running { 0 } else { 7 },
                        error: error.clone().filter(|_| !running),
                    }
                    .encode()
                }
                _ => bail!("unexpected request"),
            }));
            tokio::task::yield_now().await;
            assert_eq!(memory(id).await?.used, 5);
            match expected {
                None => assert_eq!(reclaim_memory(id).await?, 7),
                Some(error) => {
                    assert_eq!(reclaim_memory(id).await.unwrap_err().to_string(), error);
                }
            }
            task.abort();
        }
        Ok(())
    }

    #[test]
    fn one_vm_returns_memory_at_a_time() -> Result<()> {
        let (_root, lib, _) = library()?;
        let turn = lib.try_memory_turn()?;
        assert!(turn.is_some());
        assert!(lib.try_memory_turn()?.is_none());
        drop(turn);
        assert!(lib.try_memory_turn()?.is_some());
        Ok(())
    }
}
