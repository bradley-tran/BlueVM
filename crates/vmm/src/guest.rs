//! Copies files out of the guest and runs commands in it, both through the QEMU
//! guest agent, which works as root or SYSTEM.
//!
//! The guest decides what it answers. So the names of its files become plain
//! names below the folder that the user has chosen, nothing there is replaced,
//! and every answer has a limit.
use crate::{
    agent::{AgentSession, CALL_TIMEOUT, Failure, NOT_RUNNING, Pending, SILENT, printable},
    lock,
};
use anyhow::{Context, Result, ensure};
use base64::{Engine, prelude::BASE64_STANDARD};
use bluevm_core::{
    Uuid,
    control::{CopyOut, CopyStatus, ExecResult, MAX_OUTPUT},
    free_space, size_label,
};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::json;
use std::{
    collections::{HashMap, VecDeque},
    fs::{self, File},
    io::{self, Write},
    os::windows::ffi::OsStrExt,
    path::{Path, PathBuf},
    sync::{Arc, Condvar, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use windows_sys::Win32::Storage::FileSystem::MoveFileExW;

/// What the agent reads at once. It keeps all of it in memory, twice.
const PART: u64 = 1 << 20;
/// The serial driver of Windows takes a reply in up to 128 pieces, and silently
/// drops it if it needs more. In the worst case, each page is a piece.
const PART_WINDOWS: u64 = 360 << 10;
/// Parts that are asked for in advance, so that the agent does not wait.
const AHEAD: usize = 2;
/// Files of `/proc` say that they are empty, and some of them never end.
const UNKNOWN_SIZE: u64 = 16 << 20;
/// The agent only has to look this up.
const STATUS_TIMEOUT: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 15 });
const SMALL_REPLY: usize = 64 << 10;
/// Both outputs in base64, and room for the rest.
const STATUS_REPLY: usize = 2 * (MAX_OUTPUT / 3 * 4) + SMALL_REPLY;
/// How many reasons an error names.
const REASONS: usize = 5;
/// How many files can want the same name.
const NAMES: u32 = 1000;
const MAX_COMMANDS: usize = 32;
/// How long an answer about a command may take.
const RESULT_WAIT: Duration = Duration::from_millis(250);
/// How long a result stays here for someone who asks for it.
const RESULT_TIME: Duration = Duration::from_secs(30);
/// How long a command has to end after a request, and then after force.
const STOP_TIME: Duration = Duration::from_secs(5);

const SELINUX_HINT: &str = "SELinux in the guest probably stops the guest agent. To allow it to read files, run this in the guest: sudo setsebool -P virt_qemu_ga_read_nonsecurity_files on";
const DISABLED_HINT: &str = "The settings of the guest agent do not allow this. AlmaLinux and its relatives turn it off in /etc/sysconfig/qemu-ga";
const MISSING_HINT: &str = "The guest needs the package qemu-guest-agent, and its service has to run. If it does, wait until the guest has started";
const MISSING_HINT_WINDOWS: &str =
    "BlueVM installs it at the first login. If you have logged in, restart Windows once";

const LOST_OUTPUT: &str = "The command has ended, but its output is lost. Windows guests can only pass on about 380 KB. Let the command write to a file in the guest, and copy that";

struct Command {
    cancel: bool,
    /// Missing while it runs.
    result: Option<Result<ExecResult, String>>,
    ended: Option<Instant>,
}

#[derive(Default)]
struct State {
    copy: CopyStatus,
    copying: bool,
    cancel_copy: bool,
    last_command: u64,
    commands: HashMap<u64, Command>,
    /// Threads that are not done with the files on this PC.
    threads: usize,
}

/// The work with the guest agent of one VM, across restarts of the guest.
#[derive(Clone)]
pub struct GuestSession {
    windows: bool,
    agent: AgentSession,
    state: Arc<(Mutex<State>, Condvar)>,
}

impl GuestSession {
    pub fn new(windows: bool) -> Self {
        Self {
            windows,
            agent: AgentSession::default(),
            state: Default::default(),
        }
    }

    pub(crate) fn agent(&self) -> AgentSession {
        self.agent.clone()
    }

    fn change<T>(&self, change: impl FnOnce(&mut State) -> T) -> T {
        let result = change(&mut lock(&self.state.0));
        self.state.1.notify_all();
        result
    }

    /// Wait until the condition does not hold any more, or the time is over.
    fn wait_while(&self, time: Duration, condition: impl FnMut(&mut State) -> bool) {
        let state = lock(&self.state.0);
        let _ = self.state.1.wait_timeout_while(state, time, condition);
    }

    fn spawn(&self, work: impl FnOnce(&Self) + Send + 'static) -> Result<()> {
        struct Done(GuestSession);
        impl Drop for Done {
            fn drop(&mut self) {
                self.0.change(|state| state.threads -= 1);
            }
        }
        self.change(|state| state.threads += 1);
        let done = Done(self.clone());
        std::thread::Builder::new()
            .name("bluevm-guest".into())
            .spawn(move || work(&done.0))?;
        Ok(())
    }

    /// Wait until no incomplete file is left, after the VM has stopped.
    pub fn finish(&self) {
        self.wait_while(Duration::from_secs(10), |state| state.threads > 0);
    }

    /// Copy files and folders out of the guest. Returns the number of the job.
    pub fn copy(&self, request: CopyOut) -> Result<u64> {
        let CopyOut { paths, folder } = request;
        ensure!(!paths.is_empty(), "choose at least one file");
        let sources = paths
            .iter()
            .map(|path| Source::new(path, self.windows))
            .collect::<Result<Vec<_>>>()?;
        ensure!(
            folder.is_dir(),
            "{} is not an existing folder",
            folder.display()
        );
        // This form has no limit for the length of a path.
        let folder = fs::canonicalize(&folder).or_else(|_| std::path::absolute(&folder))?;
        let job = self.change(|state| {
            ensure!(
                !state.copying,
                "other files are still being copied out of the guest"
            );
            let last = std::mem::take(&mut state.copy);
            state.copy = CopyStatus {
                job: last.job + 1,
                before: last.error,
                ..Default::default()
            };
            (state.copying, state.cancel_copy) = (true, false);
            Ok(state.copy.job)
        })?;
        let started = self.spawn(move |session| {
            let error = Copy::new(session, folder).run(sources).err();
            session.end_copy(error);
        });
        if let Err(error) = started {
            self.end_copy(Some(error.to_string()));
        }
        Ok(job)
    }

    fn end_copy(&self, error: Option<String>) {
        self.change(|state| {
            state.copying = false;
            state.copy.finished = true;
            state.copy.error = error;
        });
    }

    /// Stop copying. Files that are complete stay on this PC.
    pub fn cancel_copy(&self) {
        self.change(|state| state.cancel_copy = true);
    }

    pub fn copy_status(&self) -> CopyStatus {
        lock(&self.state.0).copy.clone()
    }

    /// Run a command in the guest. Returns its number.
    pub fn exec(&self, command: Vec<String>) -> Result<u64> {
        ensure!(
            command.first().is_some_and(|program| !program.is_empty()),
            "enter a command"
        );
        ensure!(
            !command.iter().any(|part| part.contains('\0')),
            "the command contains a NUL character"
        );
        let id = self.change(|state| {
            let forgotten = |at: Instant| at.elapsed() > RESULT_TIME;
            state
                .commands
                .retain(|_, c| !c.ended.is_some_and(forgotten));
            ensure!(
                state.commands.len() < MAX_COMMANDS,
                "too many commands run at the same time"
            );
            state.last_command += 1;
            let new = Command {
                cancel: false,
                result: None,
                ended: None,
            };
            state.commands.insert(state.last_command, new);
            Ok(state.last_command)
        })?;
        let started = self.spawn(move |session| {
            let result = session.command(id, command);
            session.change(|state| {
                if let Some(command) = state.commands.get_mut(&id) {
                    command.result = Some(result);
                    command.ended = Some(Instant::now());
                }
            });
        });
        if let Err(error) = started {
            self.change(|state| state.commands.remove(&id));
            return Err(error);
        }
        Ok(id)
    }

    /// The result of a command, which this forgets. Waits a moment for it, and
    /// returns nothing if the command still runs.
    pub fn exec_result(&self, id: u64) -> Result<Option<ExecResult>> {
        self.wait_while(RESULT_WAIT, |state| {
            state.commands.get(&id).is_some_and(|c| c.result.is_none())
        });
        let mut state = lock(&self.state.0);
        let command = state.commands.get(&id).context("unknown command")?;
        if command.result.is_none() {
            return Ok(None);
        }
        let result = state.commands.remove(&id).and_then(|c| c.result);
        result.transpose().map_err(anyhow::Error::msg)
    }

    pub fn cancel_exec(&self, id: u64) {
        self.change(|state| {
            if let Some(command) = state.commands.get_mut(&id) {
                command.cancel = true;
            }
        });
    }

    fn command(&self, id: u64, command: Vec<String>) -> Result<ExecResult, String> {
        let run = match self.windows {
            true => Run {
                program: command[0].clone(),
                args: command[1..].to_vec(),
                env: &[],
            },
            // The group of the command then has the number of its process, so
            // that all of it can be stopped.
            false => Run {
                program: "setsid".into(),
                args: [vec!["--".into()], command].concat(),
                env: &[],
            },
        };
        let canceled = |state: &State| state.commands.get(&id).is_none_or(|c| c.cancel);
        self.run(run, canceled)
            .map_err(|error| self.explain(&error))
    }

    /// What the user can do about an error of the agent.
    fn explain(&self, error: &Failure) -> String {
        let text = error.to_string();
        let Some(hint) = self.hint(error) else {
            return text;
        };
        format!("{}. {hint}", text.trim_end_matches('.'))
    }

    fn hint(&self, error: &Failure) -> Option<&'static str> {
        match error {
            Failure::Refused(text) if text.contains("Permission denied") && !self.windows => {
                Some(SELINUX_HINT)
            }
            // The wording depends on the version of the agent.
            Failure::Refused(text)
                if text.contains("ommand guest-")
                    && (text.contains("disabled") || text.contains("not been found")) =>
            {
                Some(DISABLED_HINT)
            }
            Failure::Gone(text) if text == NOT_RUNNING || text == SILENT => {
                Some(match self.windows {
                    true => MISSING_HINT_WINDOWS,
                    false => MISSING_HINT,
                })
            }
            _ => None,
        }
    }

    fn send(&self, name: &str, arguments: serde_json::Value, largest: usize) -> Pending {
        let command = json!({"execute": name, "arguments": arguments});
        let limit = match name {
            "guest-exec-status" => STATUS_TIMEOUT,
            _ => CALL_TIMEOUT,
        };
        self.agent.call(&command, largest, limit)
    }

    fn ask<T: DeserializeOwned>(
        &self,
        name: &str,
        arguments: serde_json::Value,
        largest: usize,
    ) -> Result<T, Failure> {
        decode(&self.send(name, arguments, largest).wait()?)
    }

    /// Run a program and wait for its end, or stop it once it is canceled.
    fn run(&self, run: Run, canceled: impl Fn(&State) -> bool) -> Result<ExecResult, Failure> {
        #[derive(Deserialize)]
        struct Started {
            pid: i64,
        }
        let start = |run: Run| {
            let mut arguments = json!({
                "path": run.program,
                "arg": run.args,
                "capture-output": true,
            });
            if !run.env.is_empty() {
                arguments["env"] = json!(run.env);
            }
            self.ask::<Started>("guest-exec", arguments, SMALL_REPLY)
        };
        let pid = start(run)?.pid;
        let mut pause = Duration::from_millis(5);
        let mut stops = [false, true].into_iter();
        let mut deadline = None;
        loop {
            let arguments = json!({"pid": pid});
            let status: ExecStatus = self
                .ask("guest-exec-status", arguments, STATUS_REPLY)
                .map_err(|error| match error {
                    // Until the end of the command, the replies are short.
                    Failure::Gone(reason) if self.windows && reason == SILENT => {
                        Failure::Refused(LOST_OUTPUT.into())
                    }
                    error => error,
                })?;
            if status.exited {
                return status.result();
            }
            if deadline.is_none_or(|at| Instant::now() >= at) && canceled(&lock(&self.state.0)) {
                let Some(force) = stops.next() else {
                    return Err(Failure::Refused("The command does not stop".into()));
                };
                deadline = Some(Instant::now() + STOP_TIME);
                pause = Duration::from_millis(20);
                // Its own end does not matter.
                start(stop(pid, force, self.windows))?;
            }
            let waits = deadline.is_none();
            self.wait_while(pause, |state| !(waits && canceled(state)));
            pause = (pause * 3 / 2).min(Duration::from_millis(250));
        }
    }

    fn part(&self) -> u64 {
        if self.windows { PART_WINDOWS } else { PART }
    }

    fn close(&self, handle: i64) {
        // Nobody waits for the answer.
        self.send("guest-file-close", json!({"handle": handle}), SMALL_REPLY);
    }

    /// Read a small file, up to a little more than `MAX_OUTPUT`.
    fn fetch(&self, path: &str) -> Result<Vec<u8>, Failure> {
        let arguments = json!({"path": path, "mode": "rb"});
        let handle: i64 = self.ask("guest-file-open", arguments, SMALL_REPLY)?;
        let mut all = Vec::new();
        let result = loop {
            let pending = self.ask_part(handle, self.part());
            match read_part(pending, self.part()) {
                Ok(part) => {
                    all.extend(part.data);
                    if part.last || all.len() > MAX_OUTPUT {
                        break Ok(all);
                    }
                }
                Err(error) => break Err(error),
            }
        };
        self.close(handle);
        result
    }

    fn ask_part(&self, handle: i64, count: u64) -> Pending {
        let arguments = json!({"handle": handle, "count": count});
        self.send("guest-file-read", arguments, 2 * PART as usize)
    }
}

struct FilePart {
    data: Vec<u8>,
    last: bool,
}

fn read_part(pending: Pending, count: u64) -> Result<FilePart, Failure> {
    #[derive(Deserialize)]
    struct Reply {
        #[serde(rename = "buf-b64", default)]
        data: String,
        #[serde(default)]
        eof: bool,
    }
    let Reply { data, eof } = decode(&pending.wait()?)?;
    let data = BASE64_STANDARD.decode(data).map_err(invalid)?;
    match data.len() as u64 {
        n if n > count => Err(invalid(())),
        n => Ok(FilePart {
            data,
            last: eof || n == 0,
        }),
    }
}

struct Run {
    program: String,
    args: Vec<String>,
    /// Replaces the whole environment, unless it is empty.
    env: &'static [&'static str],
}

/// How to stop a process and those that it has started.
fn stop(pid: i64, force: bool, windows: bool) -> Run {
    let (program, args) = match windows {
        true => (
            "taskkill",
            vec!["/PID".into(), pid.to_string(), "/T".into(), "/F".into()],
        ),
        false => {
            let signal = if force { "KILL" } else { "TERM" };
            // The shell always knows this command.
            let script = format!("kill -{signal} -{pid} || kill -{signal} {pid}");
            ("sh", vec!["-c".into(), script])
        }
    };
    Run {
        program: program.into(),
        args,
        env: &[],
    }
}

#[derive(Deserialize)]
struct Reply<T> {
    #[serde(rename = "return")]
    value: Option<T>,
    error: Option<ReplyError>,
}

#[derive(Deserialize)]
struct ReplyError {
    #[serde(default)]
    desc: String,
}

fn invalid<E>(_: E) -> Failure {
    Failure::Refused("The guest agent sent an invalid answer".into())
}

fn decode<T: DeserializeOwned>(line: &[u8]) -> Result<T, Failure> {
    let reply: Reply<T> = serde_json::from_slice(line).map_err(invalid)?;
    match reply.error {
        Some(error) => Err(Failure::Refused(printable(&error.desc))),
        None => reply.value.ok_or_else(|| invalid(())),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
struct ExecStatus {
    exited: bool,
    /// Windows has codes that only fit into an unsigned number.
    exitcode: Option<i64>,
    signal: Option<i32>,
    #[serde(default)]
    out_data: String,
    #[serde(default)]
    err_data: String,
    #[serde(default)]
    out_truncated: bool,
    #[serde(default)]
    err_truncated: bool,
}

impl ExecStatus {
    fn result(self) -> Result<ExecResult, Failure> {
        let output = |data: &str| BASE64_STANDARD.decode(data).map_err(invalid);
        let (stdout, stderr) = (output(&self.out_data)?, output(&self.err_data)?);
        if stdout.len().max(stderr.len()) > MAX_OUTPUT {
            return Err(invalid(()));
        }
        Ok(ExecResult {
            // Shells in Linux say it like this too.
            exit_code: match (self.exitcode, self.signal) {
                (Some(code), _) => code as i32,
                (None, Some(signal)) => 128i32.saturating_add(signal),
                (None, None) => return Err(invalid(())),
            },
            stdout,
            stderr,
            truncated: self.out_truncated || self.err_truncated,
        })
    }
}

/// A file or folder that the user wants.
#[derive(Debug, PartialEq)]
struct Source {
    path: String,
    name: String,
}

impl Source {
    fn new(path: &str, windows: bool) -> Result<Self> {
        ensure!(!path.contains('\0'), "a path contains a NUL character");
        let (path, start) = match windows {
            true => {
                let path = plain_path(&path.replace('/', "\\"));
                let drive = path
                    .strip_prefix(|c: char| c.is_ascii_alphabetic())
                    .is_some_and(|rest| rest.starts_with(":\\"));
                let start = if drive { 3 } else { 2 };
                ensure!(
                    drive || path.starts_with("\\\\"),
                    "{path} is not a whole path in the guest, such as C:\\Users\\me\\report.pdf"
                );
                // Windows does not do this for a `literal` path.
                let mut parts = Vec::new();
                for part in path[start..].split('\\') {
                    match part {
                        "" | "." => (),
                        ".." => drop(parts.pop()),
                        part => parts.push(part),
                    }
                }
                (path[..start].to_owned() + &parts.join("\\"), start)
            }
            false => {
                ensure!(
                    !path.starts_with('~'),
                    "~ has no meaning here, because the guest agent runs as root. Write the whole path, such as /home/me/report.pdf"
                );
                ensure!(
                    path.starts_with('/'),
                    "{path} is not a whole path in the guest, such as /home/me/report.pdf"
                );
                (path.to_owned(), 1)
            }
        };
        let separator = separator(windows);
        let path = path.trim_end_matches(separator);
        let name = path.get(start..).and_then(|p| p.rsplit(separator).next());
        let name = name.filter(|name| !matches!(*name, "" | "." | ".."));
        Ok(Self {
            name: name
                .context("choose a file or a folder in the guest, not a whole drive")?
                .to_owned(),
            path: path.to_owned(),
        })
    }
}

/// The form of a Windows path that can be long, and that keeps names such as
/// `CON` and `a.` as they are.
fn literal(path: &str) -> String {
    match path.strip_prefix(r"\\") {
        Some(share) => format!(r"\\?\UNC\{share}"),
        None => format!(r"\\?\{path}"),
    }
}

/// Takes back what `literal` has added.
fn plain_path(text: &str) -> String {
    text.replace(r"\\?\UNC\", r"\\").replace(r"\\?\", "")
}

fn separator(windows: bool) -> char {
    if windows { '\\' } else { '/' }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    Folder,
    File,
    /// A link, device or pipe.
    Other,
}

#[derive(Debug, PartialEq)]
struct Entry {
    kind: Kind,
    size: u64,
    modified: Option<SystemTime>,
    /// Below the source, and empty for the source itself.
    path: String,
}

/// Lists a folder of Windows as `find` does in Linux: type, size, time and path
/// of each entry, with a NUL character after each of these. The list can be too
/// long for a reply (`PART_WINDOWS`), so this prints the path of a file with it.
const LIST_WINDOWS: &str = r#"
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$utf8 = New-Object Text.UTF8Encoding $false
$list = [IO.Path]::GetTempFileName()
$out = New-Object IO.BufferedStream ([IO.File]::Create($list)), 65536
$err = [Console]::OpenStandardError()
function Plain($text) { $text.Replace('\\?\UNC\', '\\').Replace('\\?\', '') }
function Fail($path, $e) {
  while ($e.InnerException) { $e = $e.InnerException }
  $b = $utf8.GetBytes((Plain $path) + ': ' + (Plain $e.Message.Trim()) + "`n")
  $err.Write($b, 0, $b.Length)
}
function Put($i, $isRoot) {
  $a = $i.Attributes
  $folder = ($a -band [IO.FileAttributes]::Directory) -ne 0
  $type = 'f'; $size = 0
  if (-not $isRoot -and ($a -band [IO.FileAttributes]::ReparsePoint)) { $type = 'l' }
  elseif ($folder) { $type = 'd' }
  else { $size = $i.Length }
  $rel = ''
  if (-not $isRoot) { $rel = $i.FullName.Substring($path.Length).TrimStart('\') }
  $b = $utf8.GetBytes($type + "`0" + $size + "`0" + $i.LastWriteTimeUtc.Ticks + "`0" + $rel + "`0")
  $out.Write($b, 0, $b.Length)
  return $type
}
$path = $utf8.GetString([Convert]::FromBase64String('PATH'))
try {
  $todo = New-Object Collections.Generic.Stack[object]
  if ([IO.File]::GetAttributes($path) -band [IO.FileAttributes]::Directory) { $item = New-Object IO.DirectoryInfo $path }
  else { $item = New-Object IO.FileInfo $path }
  if ((Put $item $true) -eq 'd') { $todo.Push($item) }
  while ($todo.Count) {
    $folder = $todo.Pop()
    try {
      foreach ($i in $folder.EnumerateFileSystemInfos()) {
        if ((Put $i $false) -eq 'd') { $todo.Push($i) }
      }
    } catch { Fail $folder.FullName $_.Exception }
  }
} catch { Fail $path $_.Exception }
$out.Close()
[Console]::Write($list)
"#;

fn list(path: &str, windows: bool) -> Run {
    if windows {
        let script = LIST_WINDOWS.replace("PATH", &BASE64_STANDARD.encode(literal(path)));
        let script: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
        let args = ["-NoProfile", "-NonInteractive", "-EncodedCommand"];
        return Run {
            program: "powershell.exe".into(),
            args: args
                .map(String::from)
                .into_iter()
                .chain([BASE64_STANDARD.encode(script)])
                .collect(),
            env: &[],
        };
    }
    let format = r"%y\0%s\0%T@\0%P\0";
    Run {
        program: "find".into(),
        args: ["-H", path, "-printf", format].map(String::from).into(),
        // Its errors are in English then.
        env: &["LC_ALL=C"],
    }
}

/// Seconds since 1970 as Linux writes them, or the ticks of .NET.
fn time(text: &str, windows: bool) -> Option<SystemTime> {
    if windows {
        let ticks = text
            .parse::<u64>()
            .ok()?
            .checked_sub(621_355_968_000_000_000)?;
        return UNIX_EPOCH.checked_add(Duration::from_nanos(ticks.checked_mul(100)?));
    }
    let (seconds, rest) = text.split_once('.').unwrap_or((text, "0"));
    let digits: String = rest.chars().chain("000000000".chars()).take(9).collect();
    UNIX_EPOCH.checked_add(Duration::new(seconds.parse().ok()?, digits.parse().ok()?))
}

/// What `list` has printed. An entry is an error if its name is not Unicode,
/// because the agent cannot open it.
fn entries(output: &[u8], windows: bool) -> Option<Vec<Result<Entry, String>>> {
    let mut fields = output.split(|&b| b == 0);
    let mut entries = Vec::new();
    loop {
        let kind = match fields.next()? {
            // This comes after the last NUL character.
            b"" => return fields.next().is_none().then_some(entries),
            b"d" => Kind::Folder,
            b"f" => Kind::File,
            _ => Kind::Other,
        };
        let size = str::from_utf8(fields.next()?).ok()?.parse().ok()?;
        let modified = time(str::from_utf8(fields.next()?).ok()?, windows);
        let path = fields.next()?;
        entries.push(match str::from_utf8(path) {
            Ok(path) => Ok(Entry {
                kind,
                size,
                modified,
                path: path.to_owned(),
            }),
            Err(_) => {
                let name = printable(&String::from_utf8_lossy(path));
                Err(format!("{name}: The name is not Unicode"))
            }
        });
    }
}

/// Why something was not copied.
enum Problem {
    /// Only this file is affected.
    File(String),
    /// The others would fail as well.
    All(String),
}

/// Files that share a source.
struct Listed {
    source: Source,
    entries: Vec<Entry>,
}

struct Copy<'a> {
    session: &'a GuestSession,
    /// The folder on this PC.
    folder: PathBuf,
    /// The name of a file that is not complete.
    part: String,
    reasons: Vec<String>,
    failed: usize,
    hint: Option<&'static str>,
}

impl<'a> Copy<'a> {
    fn new(session: &'a GuestSession, folder: PathBuf) -> Self {
        Self {
            session,
            folder,
            part: format!("bluevm-{}.part", Uuid::new_v4().simple()),
            reasons: Vec::new(),
            failed: 0,
            hint: None,
        }
    }

    fn status(&self, change: impl FnOnce(&mut CopyStatus)) {
        self.session.change(|state| change(&mut state.copy));
    }

    fn check(&self) -> Result<(), String> {
        match lock(&self.session.state.0).cancel_copy {
            true => Err("Canceled".into()),
            false => Ok(()),
        }
    }

    /// Note a file that is missing at the end.
    fn failed(&mut self, reason: String) {
        tracing::warn!(reason, "cannot copy a file out of the guest");
        self.failed += 1;
        if self.reasons.len() < REASONS {
            self.reasons.push(reason.trim_end_matches('.').to_owned());
        }
    }

    fn agent_failed(&mut self, path: &str, error: Failure) -> Problem {
        match &error {
            Failure::Refused(reason) => {
                self.hint = self.hint.or(self.session.hint(&error));
                // The agent names the path in its own way, and not always.
                let (path, reason) = (printable(path), plain_path(reason));
                Problem::File(format!("{path}: {reason}"))
            }
            Failure::Gone(_) => Problem::All(self.session.explain(&error)),
        }
    }

    fn run(mut self, sources: Vec<Source>) -> Result<(), String> {
        let mut all = Vec::new();
        for source in sources {
            self.check()?;
            all.extend(self.list(source)?);
        }
        let entries = || all.iter().flat_map(|listed| &listed.entries);
        let files = || entries().filter(|entry| entry.kind == Kind::File);
        let skipped = entries().filter(|e| e.kind == Kind::Other).count();
        let total = files().fold(0, |sum: u64, file| sum.saturating_add(file.size));
        let count = files().count();
        self.status(|status| {
            (status.files, status.total, status.skipped) = (count, total, skipped);
        });
        if let Ok(free) = free_space(&self.folder)
            && free < total
        {
            return Err(format!(
                "The files need {}, but the drive only has {} left",
                size_label(total),
                size_label(free)
            ));
        }
        for listed in all {
            self.copy(listed)?;
        }
        let done = self.session.copy_status().done_files;
        if self.failed == 0 {
            return Ok(());
        }
        let mut text = self.reasons.join(". ");
        if self.failed > self.reasons.len() {
            text += &format!(". {} more", self.failed - self.reasons.len());
        }
        if let Some(hint) = self.hint {
            text += &format!(". {hint}");
        }
        Err(match (done, self.failed) {
            (0, 1) => text,
            (0, _) => format!("No file was copied. {text}"),
            (_, 1) => format!("Copied {done}, but one is missing. {text}"),
            (_, n) => format!("Copied {done}, but {n} are missing. {text}"),
        })
    }

    /// Find out what belongs to a source. Reading a pipe could stop the agent
    /// for good, so this has to come first.
    fn list(&mut self, source: Source) -> Result<Option<Listed>, String> {
        let windows = self.session.windows;
        let output = self
            .session
            .run(list(&source.path, windows), |state| state.cancel_copy);
        self.check()?;
        let mut output = output.map_err(|error| self.session.explain(&error))?;
        if windows && output.exit_code == 0 {
            let file = String::from_utf8_lossy(&output.stdout).into_owned();
            let list = self.session.fetch(&file);
            let delete = ["/d", "/c", "del", &file].map(String::from).into();
            let _ = self.session.run(
                Run {
                    program: "cmd.exe".into(),
                    args: delete,
                    env: &[],
                },
                |_| false,
            );
            output.stdout = list.map_err(|error| self.session.explain(&error))?;
            output.truncated = output.stdout.len() > MAX_OUTPUT;
        }
        if output.truncated {
            return Err(format!(
                "{} contains too many files for one copy. Copy its folders one by one, or pack it into a file first",
                printable(&source.path)
            ));
        }
        let errors = String::from_utf8_lossy(&output.stderr);
        if errors.contains("unrecognized: -printf") {
            return Err("The guest needs the package findutils to copy files".into());
        }
        for line in errors.lines().filter(|line| !line.trim().is_empty()) {
            let line = printable(line.trim_start_matches("find: "));
            let error = Failure::Refused(line);
            self.hint = self.hint.or(self.session.hint(&error));
            self.failed(error.to_string());
        }
        if output.exit_code != 0 && errors.trim().is_empty() {
            return Err(format!(
                "{}: The guest stopped listing the files",
                printable(&source.path)
            ));
        }
        let found = entries(&output.stdout, windows)
            .ok_or("The guest sent an invalid list of its files")?;
        let mut entries = Vec::with_capacity(found.len());
        for entry in found {
            match entry {
                Ok(entry) => entries.push(entry),
                Err(reason) => self.failed(reason),
            }
        }
        match entries.first() {
            Some(entry) if entry.path.is_empty() && entry.kind != Kind::Other => (),
            Some(_) => self.failed(format!(
                "{}: This is neither a file nor a folder",
                printable(&source.path)
            )),
            None if self.failed == 0 => {
                self.failed(format!(
                    "{}: The guest found nothing",
                    printable(&source.path)
                ));
            }
            None => (),
        }
        let usable = entries
            .first()
            .is_some_and(|e| e.path.is_empty() && e.kind != Kind::Other);
        Ok(usable.then_some(Listed { source, entries }))
    }

    fn copy(&mut self, listed: Listed) -> Result<(), String> {
        let Listed { source, entries } = listed;
        let separator = separator(self.session.windows);
        // Where the folders of the guest are on this PC. Everything goes into
        // one of these, so nothing can end up anywhere else.
        let mut folders = HashMap::new();
        for entry in entries {
            self.check()?;
            let (parent, name) = match entry.path.rsplit_once(separator) {
                _ if entry.path.is_empty() => (Some(self.folder.clone()), &source.name[..]),
                Some((parent, name)) => (folders.get(parent).cloned(), name),
                None => (folders.get("").cloned(), &entry.path[..]),
            };
            let path = match entry.path.is_empty() {
                true => source.path.clone(),
                false => format!("{}{separator}{}", source.path, entry.path),
            };
            if entry.kind == Kind::Other {
                continue;
            }
            let (Some(parent), Some(name)) = (parent, host_name(name)) else {
                self.failed(format!("{}: The name is not valid", printable(&path)));
                continue;
            };
            let result = match entry.kind {
                Kind::Folder => place(&parent, &name, |path| fs::create_dir(path))
                    .inspect(|target| {
                        folders.insert(entry.path.clone(), target.clone());
                    })
                    .map_err(|error| on_this_pc(&path, &error)),
                _ => self.file(&path, &entry, &parent, &name),
            };
            match result {
                Ok(target) if entry.path.is_empty() => {
                    self.status(|status| {
                        status.target.get_or_insert(plain(&target));
                    });
                }
                Ok(_) => (),
                Err(Problem::File(reason)) => self.failed(reason),
                Err(Problem::All(reason)) => return Err(reason),
            }
        }
        Ok(())
    }

    fn file(
        &mut self,
        path: &str,
        entry: &Entry,
        parent: &Path,
        name: &str,
    ) -> Result<PathBuf, Problem> {
        self.status(|status| status.file = name.to_owned());
        let part = Part(parent.join(&self.part));
        let mut file = File::create_new(&part.0).map_err(|error| on_this_pc(path, &error))?;
        let open = match self.session.windows {
            true => literal(path),
            false => path.to_owned(),
        };
        let arguments = json!({"path": open, "mode": "rb"});
        let handle: i64 = self
            .session
            .ask("guest-file-open", arguments, SMALL_REPLY)
            .map_err(|error| self.agent_failed(path, error))?;
        let result = self.read(handle, path, entry, &mut file);
        self.session.close(handle);
        result?;
        if let Some(modified) = entry.modified {
            let _ = file.set_modified(modified);
        }
        drop(file);
        let target =
            place(parent, name, |to| rename(&part.0, to)).map_err(|e| on_this_pc(path, &e))?;
        self.status(|status| status.done_files += 1);
        Ok(target)
    }

    fn read(
        &mut self,
        handle: i64,
        path: &str,
        entry: &Entry,
        file: &mut File,
    ) -> Result<(), Problem> {
        // What a program adds meanwhile stays out, or this might never end.
        let limit = if entry.size == 0 {
            UNKNOWN_SIZE
        } else {
            entry.size
        };
        let (mut asked, mut copied) = (0, 0);
        let mut parts = VecDeque::new();
        loop {
            while parts.len() < AHEAD && asked < limit {
                let count = self.session.part().min(limit - asked);
                parts.push_back((count, self.session.ask_part(handle, count)));
                asked += count;
                if entry.size == 0 {
                    break;
                }
            }
            let Some((count, part)) = parts.pop_front() else {
                break;
            };
            let FilePart { data, last } =
                read_part(part, count).map_err(|error| self.agent_failed(path, error))?;
            self.check().map_err(Problem::All)?;
            file.write_all(&data)
                .map_err(|error| Problem::All(format!("Cannot write the file: {error}")))?;
            copied += data.len() as u64;
            self.status(|status| {
                status.copied += data.len() as u64;
                if entry.size == 0 {
                    status.total += data.len() as u64;
                }
            });
            if last {
                break;
            }
        }
        if entry.size == 0 && copied == UNKNOWN_SIZE {
            return Err(Problem::File(format!(
                "{}: The guest does not say how large this file is",
                printable(path)
            )));
        }
        // It can have become shorter.
        self.status(|status| status.total -= entry.size.saturating_sub(copied));
        Ok(())
    }
}

/// Removes a file that is not complete.
struct Part(PathBuf);

impl Drop for Part {
    fn drop(&mut self) {
        // It has another name if it is complete.
        let _ = fs::remove_file(&self.0);
    }
}

fn on_this_pc(path: &str, error: &io::Error) -> Problem {
    let text = format!("{}: Cannot create this on the PC: {error}", printable(path));
    match error.kind() {
        io::ErrorKind::StorageFull => Problem::All(text),
        _ => Problem::File(text),
    }
}

/// Create something under this name, or under the next one that is free.
fn place(
    parent: &Path,
    name: &str,
    create: impl Fn(&Path) -> io::Result<()>,
) -> io::Result<PathBuf> {
    let (stem, extension) = match name.rfind('.') {
        Some(dot) if dot > 0 => name.split_at(dot),
        _ => (name, ""),
    };
    let mut path = parent.join(name);
    let mut number = 0;
    loop {
        match create(&path) {
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists && number < NAMES => {
                number += 1;
                path = parent.join(format!("{stem} ({number}){extension}"));
            }
            result => return result.map(|()| path),
        }
    }
}

/// Give a file another name in its folder, but do not replace a file.
fn rename(from: &Path, to: &Path) -> io::Result<()> {
    let wide = |path: &Path| -> Vec<u16> { path.as_os_str().encode_wide().chain([0]).collect() };
    // SAFETY: both paths are NUL-terminated and live until the call returns.
    match unsafe { MoveFileExW(wide(from).as_ptr(), wide(to).as_ptr(), 0) } {
        0 => Err(io::Error::last_os_error()),
        _ => Ok(()),
    }
}

/// A path as people know it, if it is short enough for that.
fn plain(path: &Path) -> PathBuf {
    let text = path.to_string_lossy();
    match text.strip_prefix(r"\\?\UNC\") {
        Some(share) => format!(r"\\{share}").into(),
        None => text.strip_prefix(r"\\?\").unwrap_or(&text).into(),
    }
}

/// The name of a guest's file with what Windows allows. The folder stays the
/// same, whatever the name is.
fn host_name(name: &str) -> Option<String> {
    if matches!(name, "" | "." | "..") {
        return None;
    }
    let mut name: String = name
        .chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();
    // Windows removes these at the end.
    let end = name.trim_end_matches(['.', ' ']).len();
    let count = name.len() - end;
    name.replace_range(end.., &"_".repeat(count));
    let stem = name.split('.').next().unwrap_or_default().trim_end();
    let stem = stem.to_uppercase();
    let is_port = |rest: &str| {
        let mut rest = rest.chars();
        matches!(rest.next(), Some('0'..='9' | '¹' | '²' | '³')) && rest.next().is_none()
    };
    let is_device = matches!(
        &stem[..],
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || ["COM", "LPT"]
        .iter()
        .any(|port| stem.strip_prefix(port).is_some_and(is_port));
    if is_device {
        name.insert(0, '_');
    }
    Some(name)
}

#[cfg(test)]
mod tests;
