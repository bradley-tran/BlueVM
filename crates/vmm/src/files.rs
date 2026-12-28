//! Copies files from Windows into the guest, through the SPICE agent that also
//! shares the clipboard. The agent chooses the folder and finds another name if
//! there is already such a file. Contains no Win32 calls.
//!
//! The guest cannot ask for a file. It only gets those that the user has chosen,
//! one after the other, and its answers only matter for the present one.
use crate::{
    lock,
    vdagent::{
        FILE_CAN_SEND_DATA, FILE_CANCELLED, FileStatus, VD_AGENT_FILE_XFER_DATA,
        VD_AGENT_FILE_XFER_START, VDP_CLIENT_PORT, VdaEngine, cancel_transfer, encode_message,
    },
};
use anyhow::{Context, Result, ensure};
use bluevm_core::{ClipboardMode, control::CopyStatus};
use std::{
    collections::VecDeque,
    fs::File,
    io::{self, Read},
    path::PathBuf,
    sync::{
        Arc, Mutex,
        mpsc::{Receiver, TryRecvError, sync_channel},
    },
    time::{Duration, Instant},
};

// What else the agent says about a file.
const SUCCESS: u32 = 3;
const NOT_ENOUGH_SPACE: u32 = 4;
const SESSION_LOCKED: u32 = 5;
const NOT_CONNECTED: u32 = 6;
const DISABLED: u32 = 7;

/// The most data in one message. Other clients of the agent use the same.
const PART: usize = 64 << 10;
/// What is sent at once, until the guest has taken most of it.
const BATCH: usize = 4 * PART;
const START_TIMEOUT: Duration = Duration::from_secs(30);

type Wake = Arc<dyn Fn() + Send + Sync>;

/// A file that waits for its turn.
struct Source {
    name: String,
    path: PathBuf,
    /// As far as known before it is open.
    size: u64,
}

#[derive(Default)]
struct Queue {
    waiting: VecDeque<Source>,
    status: CopyStatus,
    /// When the last job ended.
    ended: Option<Instant>,
    cancel: bool,
    /// Gets the attention of the clipboard's thread while the VM has one.
    wake: Option<Wake>,
}

impl Queue {
    fn running(&self) -> bool {
        self.status.job != 0 && self.ended.is_none()
    }

    fn end(&mut self, error: Option<String>) {
        self.waiting.clear();
        self.cancel = false;
        self.status.finished = true;
        self.status.error = error;
        self.ended = Some(Instant::now());
    }
}

/// The files on their way into one VM, across restarts of the guest.
#[derive(Clone)]
pub struct FileSession {
    mode: ClipboardMode,
    windows: bool,
    queue: Arc<Mutex<Queue>>,
}

impl FileSession {
    pub fn new(mode: ClipboardMode, windows: bool) -> Self {
        Self {
            mode,
            windows,
            queue: Default::default(),
        }
    }

    /// Whether the settings of the VM allow this.
    pub fn check(&self) -> Result<()> {
        ensure!(
            self.mode.allows_host_to_guest(),
            "Copying files needs the clipboard. Shut down the VM, and choose Bidirectional or Host to guest under Clipboard sharing in its settings"
        );
        Ok(())
    }

    /// Copy these files. They follow the ones that are already on their way if
    /// `join` is set. Returns the number of the job.
    pub fn add(&self, paths: Vec<PathBuf>, join: bool) -> Result<u64> {
        self.check()?;
        ensure!(!paths.is_empty(), "choose at least one file");
        let sources = paths
            .into_iter()
            .map(|path| {
                let name = path.file_name().unwrap_or(path.as_os_str());
                let shown = name.to_string_lossy().into_owned();
                let info = path.metadata().with_context(|| format!("open {shown}"))?;
                ensure!(
                    !info.is_dir(),
                    "{shown} is a folder. Pack it into a file first, or use a shared folder"
                );
                let name = name.to_str().map(str::to_owned);
                Ok(Source {
                    name: name.with_context(|| format!("{shown} has an invalid name"))?,
                    path,
                    size: info.len(),
                })
            })
            .collect::<Result<Vec<_>>>()?;
        let mut queue = lock(&self.queue);
        let wake = queue.wake.clone().context("the VM is not ready")?;
        let (files, total) = (sources.len(), sources.iter().map(|s| s.size).sum::<u64>());
        if queue.running() {
            ensure!(join, "other files are still being copied");
            queue.status.files += files;
            queue.status.total += total;
        } else {
            let last = std::mem::take(&mut queue.status);
            queue.status = CopyStatus {
                job: last.job + 1,
                files,
                total,
                before: last.error,
                ..Default::default()
            };
            queue.ended = None;
        }
        queue.waiting.extend(sources);
        let job = queue.status.job;
        drop(queue);
        wake();
        Ok(job)
    }

    /// Stop copying. Files that are complete stay in the guest.
    pub fn cancel(&self) {
        let mut queue = lock(&self.queue);
        if queue.running() {
            queue.cancel = true;
            if let Some(wake) = queue.wake.clone() {
                drop(queue);
                wake();
            }
        }
    }

    /// The present or last job, and how long ago it ended.
    pub fn status(&self) -> (CopyStatus, Option<Duration>) {
        let queue = lock(&self.queue);
        (queue.status.clone(), queue.ended.map(|at| at.elapsed()))
    }

    /// The side of the clipboard's thread.
    pub(crate) fn copier(&self, wake: Wake) -> Copier {
        lock(&self.queue).wake = Some(wake.clone());
        Copier {
            session: self.clone(),
            wake,
            current: None,
            waits: false,
        }
    }

    fn missing(&self) -> &'static str {
        match self.windows {
            true => {
                "The guest does not take files yet. BlueVM installs the agent at the first login. Restart Windows once after that"
            }
            false => {
                "The guest does not take files yet. Log in to its desktop. It needs the package spice-vdagent"
            }
        }
    }
}

enum Part {
    Opened(u64),
    Data(Vec<u8>),
}

/// Read a file on a thread of its own. A slow drive must not hold up the
/// clipboard, or a suspend. The thread ends with the receiver.
fn read(path: PathBuf, wake: Wake) -> io::Result<Receiver<io::Result<Part>>> {
    let (tx, rx) = sync_channel(2);
    std::thread::Builder::new()
        .name("bluevm-files".into())
        .spawn(move || {
            let send = |part| {
                let sent = tx.send(part).is_ok();
                wake();
                sent
            };
            let result = (|| {
                let mut file = File::open(path)?;
                let size = file.metadata()?.len();
                let mut left = size;
                let mut on = send(Ok(Part::Opened(size)));
                while on && left > 0 {
                    let mut data = vec![0; left.min(BATCH as u64) as usize];
                    file.read_exact(&mut data)?;
                    left -= data.len() as u64;
                    on = send(Ok(Part::Data(data)));
                }
                Ok(())
            })();
            if let Err(error) = result {
                send(Err(error));
            }
        })?;
    Ok(rx)
}

#[derive(PartialEq)]
enum Step {
    /// The file is being opened.
    Opening,
    /// The agent has to say whether it takes the file.
    Offered(Instant),
    Sending,
    /// The agent has everything and writes the end.
    Sent,
}

struct Transfer {
    name: String,
    data: Receiver<io::Result<Part>>,
    /// The size that the job counts with.
    expected: u64,
    left: u64,
    step: Step,
}

/// Carries out the jobs of a `FileSession` for as long as the guest runs.
pub(crate) struct Copier {
    session: FileSession,
    wake: Wake,
    current: Option<Transfer>,
    /// The guest has not taken the last data yet.
    waits: bool,
}

impl Drop for Copier {
    fn drop(&mut self) {
        let mut queue = lock(&self.session.queue);
        // The next guest can already have another one.
        if queue
            .wake
            .as_ref()
            .is_some_and(|w| Arc::ptr_eq(w, &self.wake))
        {
            queue.wake = None;
        }
        if queue.running() {
            queue.end(Some("The VM stopped or restarted first".into()));
        }
    }
}

fn message(kind: u32, id: u32, body: &[&[u8]]) -> Vec<u8> {
    let payload = [&id.to_le_bytes()[..], &body.concat()].concat();
    encode_message(VDP_CLIENT_PORT, kind, &payload)
}

/// The description of a file, as GLib writes it into a key file. The agent in
/// Windows takes everything as it is.
fn offer(name: &str, size: u64, windows: bool) -> String {
    let spaces = match windows {
        true => 0,
        false => name.len() - name.trim_start_matches(' ').len(),
    };
    let name = format!("{}{}", "\\s".repeat(spaces), &name[spaces..]);
    format!("[vdagent-file-xfer]\nname={name}\nsize={size}\n\0")
}

impl Copier {
    pub fn is_active(&self) -> bool {
        lock(&self.session.queue).running()
    }

    /// The guest has taken most of the data.
    pub fn taken(&mut self) {
        self.waits = false;
    }

    /// The agent of the guest is gone, and with it the present file.
    pub fn guest_gone(&mut self) {
        self.waits = false;
        self.fail("The guest stopped or restarted its agent first");
    }

    /// End the job. The agent does not hear about it.
    fn fail(&mut self, reason: &str) {
        let mut queue = lock(&self.session.queue);
        if !queue.running() {
            return;
        }
        let name = self.current.take().map(|file| file.name);
        tracing::info!(reason, "stopped copying files");
        let done = queue.status.done_files;
        let mut text = match name {
            Some(name) => format!("{name}: {reason}"),
            None => reason.to_owned(),
        };
        if done > 0 {
            text += &format!(". {done} of {} files are complete", queue.status.files);
        }
        queue.end(Some(text));
    }

    /// End the job, and the present file in the guest.
    fn abort(&mut self, engine: &mut VdaEngine, reason: &str) -> Vec<u8> {
        self.fail(reason);
        engine
            .transfer
            .take()
            .map(cancel_transfer)
            .unwrap_or_default()
    }

    /// What the agent says about a file. The next `step` follows.
    pub fn on_status(&mut self, engine: &mut VdaEngine, FileStatus { id, result }: FileStatus) {
        if engine.transfer != Some(id) {
            return;
        }
        let Some(file) = &mut self.current else {
            return;
        };
        match (result, &file.step) {
            (FILE_CAN_SEND_DATA, Step::Offered(_)) => {
                file.step = Step::Sending;
                return;
            }
            (FILE_CAN_SEND_DATA, _) => return,
            (SUCCESS, _) if file.left == 0 => {
                self.current = None;
                let mut queue = lock(&self.session.queue);
                queue.status.done_files += 1;
                if queue.waiting.is_empty() {
                    tracing::info!(files = queue.status.files, "copied files into the guest");
                    queue.end(None);
                }
            }
            (NOT_ENOUGH_SPACE, _) => self.fail("The disk of the guest does not have enough space"),
            (SESSION_LOCKED, _) => self.fail("The screen of the guest is locked. Unlock it first"),
            (NOT_CONNECTED, _) => self.fail(self.session.missing()),
            (DISABLED, _) => self.fail("The guest does not allow copying files"),
            (FILE_CANCELLED, _) => self.fail("The guest canceled the copy"),
            // Also if nobody is logged in.
            _ if self.session.windows => {
                self.fail("The guest could not save the file. Log in to Windows first")
            }
            _ => self.fail("The guest could not save the file"),
        }
        engine.transfer = None;
    }

    /// Do what is possible now. Returns the bytes for the agent. If they carry
    /// data, no more follows before `taken`.
    pub fn step(&mut self, engine: &mut VdaEngine) -> Vec<u8> {
        if std::mem::take(&mut lock(&self.session.queue).cancel) {
            return self.abort(engine, "Canceled");
        }
        let mut out = Vec::new();
        loop {
            if self.current.is_none() {
                let next = {
                    let mut queue = lock(&self.session.queue);
                    let Some(next) = queue.waiting.pop_front() else {
                        return out;
                    };
                    queue.status.file.clone_from(&next.name);
                    next
                };
                self.current = match read(next.path, self.wake.clone()) {
                    Ok(data) => Some(Transfer {
                        name: next.name,
                        data,
                        expected: next.size,
                        left: 0,
                        step: Step::Opening,
                    }),
                    Err(error) => {
                        self.fail(&format!("Cannot read the file. {error}"));
                        return out;
                    }
                };
                if !engine.takes_files() {
                    let reason = match engine.is_ready() {
                        true => "The guest does not allow copying files",
                        false => self.session.missing(),
                    };
                    self.fail(reason);
                    return out;
                }
            }
            let Some(file) = &mut self.current else {
                return out;
            };
            match file.step {
                Step::Offered(since) if since.elapsed() >= START_TIMEOUT => {
                    let reason = self.session.missing();
                    out.extend(self.abort(engine, reason));
                    return out;
                }
                Step::Offered(_) | Step::Sent => return out,
                Step::Sending if self.waits => return out,
                // The agent waits for data even if there is none.
                Step::Sending if file.left == 0 => {
                    let id = engine.transfer.unwrap_or_default();
                    out.extend(message(VD_AGENT_FILE_XFER_DATA, id, &[&[0; 8]]));
                    file.step = Step::Sent;
                    return out;
                }
                _ => (),
            }
            match file.data.try_recv() {
                Ok(Ok(Part::Opened(size))) => {
                    let id = engine.new_transfer();
                    let offer = offer(&file.name, size, self.session.windows);
                    out.extend(message(VD_AGENT_FILE_XFER_START, id, &[offer.as_bytes()]));
                    let mut queue = lock(&self.session.queue);
                    let total = &mut queue.status.total;
                    *total = (*total + size).saturating_sub(file.expected);
                    (file.expected, file.left) = (size, size);
                    file.step = Step::Offered(Instant::now());
                }
                Ok(Ok(Part::Data(data))) => {
                    let id = engine.transfer.unwrap_or_default();
                    for part in data.chunks(PART) {
                        let len = (part.len() as u64).to_le_bytes();
                        out.extend(message(VD_AGENT_FILE_XFER_DATA, id, &[&len, part]));
                    }
                    file.left = file.left.saturating_sub(data.len() as u64);
                    if file.left == 0 {
                        file.step = Step::Sent;
                    }
                    lock(&self.session.queue).status.copied += data.len() as u64;
                    self.waits = true;
                }
                Ok(Err(error)) => {
                    let reason = match error.kind() {
                        io::ErrorKind::UnexpectedEof => "The file became shorter meanwhile".into(),
                        _ => format!("Cannot read the file. {error}"),
                    };
                    out.extend(self.abort(engine, &reason));
                    return out;
                }
                Err(TryRecvError::Disconnected) => {
                    out.extend(self.abort(engine, "Cannot read the file"));
                    return out;
                }
                Err(TryRecvError::Empty) => return out,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        state::reload,
        vdagent::{
            CAP_FILE_XFER_DISABLED, HostAction, VD_AGENT_ANNOUNCE_CAPABILITIES,
            VD_AGENT_FILE_XFER_STATUS, VdaDecoder,
        },
    };
    use std::{
        path::Path,
        sync::mpsc::{Receiver, channel},
    };

    /// An agent that saves files as the real ones do.
    #[derive(Default)]
    struct Agent {
        decoder: VdaDecoder,
        id: u32,
        name: String,
        size: u64,
        data: Vec<u8>,
        done: Vec<(String, Vec<u8>)>,
        canceled: Vec<u32>,
        /// What it answers to an offer.
        answer: Option<u32>,
    }

    impl Agent {
        /// Returns its answers.
        fn take(&mut self, bytes: &[u8]) -> Vec<(u32, u32)> {
            let mut answers = Vec::new();
            for message in self.decoder.push(bytes) {
                let body = &message.payload;
                let id = u32::from_le_bytes(body[..4].try_into().unwrap());
                match message.msg_type {
                    VD_AGENT_FILE_XFER_START => {
                        let text = str::from_utf8(&body[4..]).unwrap();
                        let text = text.strip_prefix("[vdagent-file-xfer]\nname=").unwrap();
                        let (name, rest) = text.split_once("\nsize=").unwrap();
                        let size = rest.strip_suffix("\n\0").unwrap();
                        (self.id, self.name) = (id, name.replace("\\s", " "));
                        self.size = size.parse().unwrap();
                        self.data.clear();
                        answers.push((id, self.answer.unwrap_or(FILE_CAN_SEND_DATA)));
                    }
                    VD_AGENT_FILE_XFER_DATA => {
                        assert_eq!(id, self.id);
                        let len = u64::from_le_bytes(body[4..12].try_into().unwrap());
                        assert_eq!(len as usize, body.len() - 12);
                        assert!(len as usize <= PART);
                        self.data.extend(&body[12..]);
                        if self.data.len() as u64 == self.size {
                            let data = std::mem::take(&mut self.data);
                            self.done.push((self.name.clone(), data));
                            answers.push((id, SUCCESS));
                        }
                    }
                    VD_AGENT_FILE_XFER_STATUS => self.canceled.push(id),
                    _ => (),
                }
            }
            answers
        }
    }

    struct Host {
        session: FileSession,
        engine: VdaEngine,
        copier: Copier,
        woken: Receiver<()>,
        dir: tempfile::TempDir,
    }

    fn message_to_host(kind: u32, words: &[u32]) -> Vec<u8> {
        let body: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        encode_message(VDP_CLIENT_PORT, kind, &body)
    }

    impl Host {
        fn new(mode: ClipboardMode) -> Self {
            let session = FileSession::new(mode, false);
            let (tx, woken) = channel();
            let copier = session.copier(Arc::new(move || {
                let _ = tx.send(());
            }));
            let mut engine = VdaEngine::new(mode);
            engine.on_guest_connected();
            engine.on_guest_bytes(&message_to_host(VD_AGENT_ANNOUNCE_CAPABILITIES, &[0, 0]));
            Self {
                session,
                engine,
                copier,
                woken,
                dir: tempfile::tempdir().unwrap(),
            }
        }

        fn file(&self, name: &str, data: &[u8]) -> PathBuf {
            let path = self.dir.path().join(name);
            std::fs::write(&path, data).unwrap();
            path
        }

        fn status(&mut self, id: u32, result: u32) -> Vec<u8> {
            let bytes = message_to_host(VD_AGENT_FILE_XFER_STATUS, &[id, result]);
            let (out, actions) = self.engine.on_guest_bytes(&bytes);
            for action in actions {
                let HostAction::FileStatus(status) = action else {
                    panic!("{action:?}");
                };
                self.copier.on_status(&mut self.engine, status);
            }
            out
        }

        /// Wait until there is something to send, or the job has ended.
        fn next(&mut self) -> Vec<u8> {
            loop {
                let out = self.copier.step(&mut self.engine);
                if !out.is_empty() || !self.copier.is_active() {
                    return out;
                }
                self.woken.recv_timeout(Duration::from_secs(10)).unwrap();
            }
        }

        fn run(&mut self, agent: &mut Agent) -> Option<String> {
            while self.copier.is_active() {
                let bytes = self.next();
                for (id, result) in agent.take(&bytes) {
                    assert!(self.status(id, result).is_empty());
                }
                self.copier.taken();
            }
            assert_eq!(self.engine.transfer, None);
            self.session.status().0.error
        }

        fn offered(&mut self, path: &Path) -> (Agent, u32) {
            self.session.add(vec![path.to_owned()], false).unwrap();
            let mut agent = Agent::default();
            let offer = self.next();
            let answers = agent.take(&offer);
            (agent, answers[0].0)
        }
    }

    #[test]
    fn copies_files_one_after_the_other() {
        let mut host = Host::new(ClipboardMode::HostToGuest);
        let big: Vec<u8> = (0..3 * BATCH + 5).map(|i| (i % 251) as u8).collect();
        let files = [
            (" Tài liệu.txt", &b"hello"[..]),
            ("empty", b""),
            ("big", &big),
            ("exact", &big[..BATCH]),
        ];
        let paths = files.map(|(name, data)| host.file(name, data));
        assert_eq!(host.session.add(paths.to_vec(), false).unwrap(), 1);
        let mut agent = Agent::default();
        assert_eq!(host.run(&mut agent), None);
        let expected = files.map(|(name, data)| (name.to_owned(), data.to_vec()));
        assert!(agent.done == expected);
        let (status, ended) = host.session.status();
        assert!(status.finished && ended.is_some());
        assert_eq!((status.files, status.done_files), (4, 4));
        assert_eq!(
            (status.copied, status.total),
            (status.total, 4 * BATCH as u64 + 10)
        );

        // The next one counts from the start.
        assert_eq!(host.session.add(vec![paths[0].clone()], false).unwrap(), 2);
        assert_eq!(host.run(&mut agent), None);
        assert_eq!(host.session.status().0.files, 1);
    }

    #[test]
    fn a_slow_guest_gets_no_more_than_it_takes() {
        let mut host = Host::new(ClipboardMode::Bidirectional);
        let path = host.file("a", &vec![7; 2 * BATCH]);
        let (_, id) = host.offered(&path);
        // Nothing before the answer.
        assert!(host.copier.step(&mut host.engine).is_empty());
        host.status(id, FILE_CAN_SEND_DATA);
        assert!(host.next().len() > BATCH);
        for _ in 0..3 {
            std::thread::sleep(Duration::from_millis(5));
            assert!(host.copier.step(&mut host.engine).is_empty());
        }
        host.copier.taken();
        assert!(host.next().len() > BATCH);
        // It cannot have everything before it was sent, and only counts once.
        host.status(id, SUCCESS);
        host.status(id, SUCCESS);
        let status = host.session.status().0;
        assert!(status.finished && status.done_files == 1, "{status:?}");
    }

    #[test]
    fn each_answer_has_a_reason() {
        for (answer, expected) in [
            (NOT_ENOUGH_SPACE, "enough space"),
            (SESSION_LOCKED, "is locked"),
            (NOT_CONNECTED, "spice-vdagent"),
            (DISABLED, "does not allow"),
            (FILE_CANCELLED, "guest canceled"),
            (2, "could not save"),
            (99, "could not save"),
            (SUCCESS, "could not save"),
        ] {
            let mut host = Host::new(ClipboardMode::Bidirectional);
            let paths = ["a", "b"].map(|name| host.file(name, b"data"));
            host.session.add(paths.to_vec(), false).unwrap();
            let mut agent = Agent {
                answer: Some(answer),
                ..Default::default()
            };
            let error = host.run(&mut agent).unwrap();
            assert!(
                error.starts_with("a: ") && error.contains(expected),
                "{error}"
            );
            // The rest is not tried.
            assert!(agent.done.is_empty() && agent.name == "a");
        }
    }

    #[test]
    fn only_the_present_file_counts() {
        let mut host = Host::new(ClipboardMode::Bidirectional);
        let path = host.file("a", b"data");
        let (mut agent, id) = host.offered(&path);
        // A file from before a restore. The agent waits for its data.
        let answer = host.status(id ^ 1, FILE_CAN_SEND_DATA);
        agent.take(&answer);
        assert_eq!(agent.canceled, [id ^ 1]);
        for result in [SUCCESS, FILE_CANCELLED, 2] {
            assert!(host.status(id ^ 1, result).is_empty());
        }
        assert!(host.copier.is_active());
        host.status(id, FILE_CAN_SEND_DATA);
        assert_eq!(host.run(&mut agent), None);
        assert_eq!(agent.done.len(), 1);
    }

    #[test]
    fn cancel_and_errors_tell_the_agent() {
        let mut host = Host::new(ClipboardMode::Bidirectional);
        // Not without a job.
        host.session.cancel();
        let path = host.file("a", &vec![1; 8 * BATCH]);
        let (mut agent, id) = host.offered(&path);
        host.status(id, FILE_CAN_SEND_DATA);
        host.session.cancel();
        assert_eq!(host.run(&mut agent).unwrap(), "a: Canceled");
        assert_eq!(agent.canceled, [id]);

        // The file becomes shorter after its size was announced.
        let (mut agent, id) = host.offered(&path);
        host.status(id, FILE_CAN_SEND_DATA);
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_len(BATCH as u64)
            .unwrap();
        let error = host.run(&mut agent).unwrap();
        assert!(error.contains("became shorter"), "{error}");
        assert_eq!(agent.canceled, [id]);
        assert!(agent.done.is_empty());

        // One that is gone never gets that far.
        let gone = host.file("gone", b"x");
        host.session.add(vec![path, gone.clone()], false).unwrap();
        std::fs::remove_file(gone).unwrap();
        let mut agent = Agent::default();
        let error = host.run(&mut agent).unwrap();
        assert!(error.starts_with("gone: Cannot read"), "{error}");
        assert!(error.ends_with("1 of 2 files are complete"), "{error}");
        assert!(agent.canceled.is_empty());
    }

    #[test]
    fn an_agent_can_be_missing() {
        let mut host = Host::new(ClipboardMode::Bidirectional);
        let path = host.file("a", b"data");
        let (mut agent, id) = host.offered(&path);
        assert!(host.copier.step(&mut host.engine).is_empty());
        let file = host.copier.current.as_mut().unwrap();
        file.step = Step::Offered(Instant::now().checked_sub(START_TIMEOUT).unwrap());
        let error = host.run(&mut agent).unwrap();
        assert!(error.contains("spice-vdagent"), "{error}");
        assert_eq!(agent.canceled, [id]);

        // It turns files off.
        let caps = [0, 1 << CAP_FILE_XFER_DISABLED];
        let caps = message_to_host(VD_AGENT_ANNOUNCE_CAPABILITIES, &caps);
        host.engine.on_guest_bytes(&caps);
        host.session.add(vec![path.clone()], false).unwrap();
        let error = host.run(&mut agent).unwrap();
        assert!(error.contains("does not allow"), "{error}");

        // It never came, or it leaves in the middle.
        host.engine.on_guest_connected();
        host.session.add(vec![path.clone()], false).unwrap();
        let error = host.run(&mut agent).unwrap();
        assert!(error.contains("Log in to its desktop"), "{error}");
        let caps = message_to_host(VD_AGENT_ANNOUNCE_CAPABILITIES, &[0, 0]);
        host.engine.on_guest_bytes(&caps);
        let _ = host.offered(&path);
        host.copier.guest_gone();
        host.engine.on_reset();
        let error = host.run(&mut agent).unwrap();
        assert!(error.contains("restarted its agent"), "{error}");
    }

    #[test]
    fn a_restored_guest_forgets_its_file() {
        let mut host = Host::new(ClipboardMode::Bidirectional);
        let path = host.file("a", &vec![1; 2 * BATCH]);
        let (_, id) = host.offered(&path);
        let mut engine = VdaEngine::new(ClipboardMode::Bidirectional);
        engine.restore(reload(host.engine.save()));
        assert_eq!(engine.transfer, Some(id));

        // A state from before v0.26 knows no files.
        let mut saved = serde_json::to_value(host.engine.save()).unwrap();
        let fields = saved.as_object_mut().unwrap();
        fields.remove("transfer").unwrap();
        fields.remove("guest_refuses_files").unwrap();
        engine.restore(serde_json::from_value(saved).unwrap());
        assert!(engine.transfer.is_none() && engine.takes_files());
    }

    #[test]
    fn jobs() {
        let host = Host::new(ClipboardMode::Bidirectional);
        let (a, b) = (host.file("a", b"123"), host.file("b", b"45"));
        let add = |paths: &[&PathBuf], join| {
            let paths = paths.iter().map(|p| p.to_path_buf()).collect();
            host.session.add(paths, join).map_err(|e| e.to_string())
        };
        let folder = host.dir.path().to_owned();
        assert!(
            add(&[&a, &folder], false)
                .unwrap_err()
                .contains("is a folder")
        );
        assert!(
            add(&[&folder.join("none")], false)
                .unwrap_err()
                .contains("open none")
        );
        assert!(add(&[], false).is_err());
        assert_eq!(host.session.status().0, CopyStatus::default());

        assert_eq!(add(&[&a], false), Ok(1));
        assert!(
            add(&[&b], false)
                .unwrap_err()
                .contains("still being copied")
        );
        assert_eq!(add(&[&b], true), Ok(1));
        let status = host.session.status().0;
        assert_eq!((status.files, status.total), (2, 5));
        assert!(!status.finished);

        // The next guest is there before the old one is gone.
        let Host {
            session, copier, ..
        } = host;
        let next = session.copier(Arc::new(|| ()));
        drop(copier);
        let status = session.status().0;
        assert!(status.error.unwrap().contains("stopped or restarted"));
        assert_eq!(session.add(vec![b.clone()], false).unwrap(), 2);
        let status = session.status().0;
        assert!(status.before.unwrap().contains("stopped or restarted"));
        drop(next);
        assert!(session.add(vec![b.clone()], false).is_err());

        for mode in [ClipboardMode::Off, ClipboardMode::GuestToHost] {
            let error = FileSession::new(mode, false).add(vec![b.clone()], false);
            assert!(
                error
                    .unwrap_err()
                    .to_string()
                    .contains("needs the clipboard")
            );
        }
    }

    /// Only GLib knows escapes, and it would drop the space without one.
    #[test]
    fn a_space_at_the_start_of_a_name() {
        let name = |windows| {
            let offer = offer("  a b", 7, windows);
            offer.lines().nth(1).unwrap().to_owned()
        };
        assert_eq!(name(false), "name=\\s\\sa b");
        assert_eq!(name(true), "name=  a b");
    }
}
