//! Host side of the QEMU guest agent. BlueVM asks it to correct the guest's
//! clock after a resume, to discard what its file systems do not use, and, when
//! the user wants that, to read files and run commands (`guest.rs`). Replies
//! come from the guest, so nothing here trusts them.
use crate::lock;
use std::{
    collections::VecDeque,
    fmt,
    sync::{
        Arc, Mutex,
        mpsc::{Receiver, SyncSender, sync_channel},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

pub const PORT_NAME: &[u8] = b"org.qemu.guest_agent.0";
const MAX_REPLY: usize = 64 << 10;
const REPLY_TIMEOUT: Duration = Duration::from_secs(5);
/// A large and fragmented file system can take minutes.
const TRIM_TIMEOUT: Duration = Duration::from_secs(15 * 60);
/// A drive or a network folder of the guest can be slow to answer.
pub const CALL_TIMEOUT: Duration = Duration::from_secs(60);
const ATTEMPTS: u32 = 5;
const RESTARTED: &str = "The guest stopped or restarted first";
pub const NOT_RUNNING: &str = "The guest agent is not running";
pub const SILENT: &str = "The guest agent did not answer";

pub type Wake = Arc<dyn Fn() + Send + Sync>;

/// How the request to free unused disk space is going.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum Reclaim {
    #[default]
    Idle,
    Running,
    Done,
    Failed(String),
}

/// Why a call has no result.
#[derive(Clone, Debug, PartialEq)]
pub enum Failure {
    /// The agent refused it, for example because a file does not exist.
    Refused(String),
    /// Nobody answers. Other calls would fail as well.
    Gone(String),
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (Self::Refused(reason) | Self::Gone(reason)) = self;
        f.write_str(reason)
    }
}

impl std::error::Error for Failure {}

/// A command from the thread of a job, which gets the reply as it is.
struct Call {
    command: Vec<u8>,
    /// The longest reply that makes sense.
    largest: usize,
    limit: Duration,
    reply: SyncSender<Result<Vec<u8>, Failure>>,
}

#[derive(Default)]
struct Inbox {
    calls: VecDeque<Call>,
    /// Gets the attention of the device while the VM runs.
    wake: Option<Wake>,
}

/// Lets other threads call the agent of a VM, across restarts of the guest.
#[derive(Clone, Default)]
pub struct AgentSession(Arc<Mutex<Inbox>>);

/// The reply to a call that is on its way.
pub struct Pending(Receiver<Result<Vec<u8>, Failure>>);

impl Pending {
    /// Wait for the reply, a line of JSON.
    pub fn wait(self) -> Result<Vec<u8>, Failure> {
        let gone = |_| Err(Failure::Gone(RESTARTED.into()));
        self.0.recv().unwrap_or_else(gone)
    }
}

impl AgentSession {
    /// Send a command. The agent works on one after the other, and `limit` is the
    /// time for this one.
    pub fn call(&self, command: &serde_json::Value, largest: usize, limit: Duration) -> Pending {
        let (reply, pending) = sync_channel(1);
        let mut inbox = lock(&self.0);
        // Without a running VM, `reply` is dropped here, and `wait` says so.
        if let Some(wake) = inbox.wake.clone() {
            inbox.calls.push_back(Call {
                command: format!("{command}\n").into_bytes(),
                largest,
                limit,
                reply,
            });
            drop(inbox);
            wake();
        }
        Pending(pending)
    }

    fn next(&self) -> Option<Call> {
        lock(&self.0).calls.pop_front()
    }
}

enum Command {
    SetTime,
    Trim,
    Call(Call),
}

#[derive(Default, Debug, PartialEq)]
enum Step {
    /// Waiting for the guest to open the port.
    #[default]
    Wanted,
    Syncing(Instant),
    Running(Instant),
}

#[derive(Default)]
pub struct Agent {
    /// The first command is the current one.
    queue: VecDeque<Command>,
    session: AgentSession,
    /// Tells this connection to the session from that of the next guest.
    wake: Option<Wake>,
    step: Step,
    attempts: u32,
    /// Number of the last synchronization, which its answer repeats.
    sync: u32,
    /// Nothing but the reply to the next command can arrive.
    synced: bool,
    reply: Vec<u8>,
    /// News about `Command::Trim`.
    report: Option<Reclaim>,
    /// It answered at least once. An open port alone does not mean that an
    /// agent runs, because UEFI firmware also opens it.
    pub answered: bool,
}

impl Drop for Agent {
    fn drop(&mut self) {
        let mut inbox = lock(&self.session.0);
        if let (Some(own), Some(present)) = (&self.wake, &inbox.wake)
            && Arc::ptr_eq(own, present)
        {
            // Nobody answers the remaining calls, which their threads notice.
            *inbox = Inbox::default();
        }
    }
}

impl Agent {
    /// Take calls from other threads.
    pub fn connect(&mut self, session: AgentSession, wake: Wake) {
        *lock(&session.0) = Inbox {
            calls: VecDeque::new(),
            wake: Some(wake.clone()),
        };
        self.session = session;
        self.wake = Some(wake);
    }

    pub fn correct_clock(&mut self) {
        if !self.queue.iter().any(|c| matches!(c, Command::SetTime)) {
            self.queue.push_back(Command::SetTime);
        }
    }

    fn is_trimming(&self) -> bool {
        self.queue.iter().any(|c| matches!(c, Command::Trim))
    }

    /// Discard unused blocks. `take_report` tells how it went.
    pub fn trim(&mut self, connected: bool) {
        if !connected {
            self.fail_trim(NOT_RUNNING);
        } else if !self.is_trimming() {
            self.queue.push_back(Command::Trim);
        }
    }

    pub fn take_report(&mut self) -> Option<Reclaim> {
        self.report.take()
    }

    /// The guest reset the device and forgets every command.
    pub fn reset(&mut self) {
        if self.is_trimming() {
            self.fail_trim(RESTARTED);
        }
        self.refuse_calls(RESTARTED);
        self.queue.clear();
        self.step = Step::Wanted;
        self.attempts = 0;
        self.synced = false;
        self.reply.clear();
    }

    /// Answer all calls, because the guest has no agent to do it.
    pub fn refuse_calls(&mut self, reason: &str) {
        if matches!(self.queue.front(), Some(Command::Call(_))) {
            self.fail(reason);
        }
        while let Some(call) = self.session.next() {
            let _ = call.reply.send(Err(Failure::Gone(reason.into())));
        }
    }

    /// The guest stood still, which is not the fault of the agent.
    pub fn restart_clock(&mut self) {
        if let Step::Syncing(since) | Step::Running(since) = &mut self.step {
            *since = Instant::now();
        }
    }

    fn fail_trim(&mut self, reason: &str) {
        tracing::warn!(reason, "cannot free unused disk space");
        self.report = Some(Reclaim::Failed(reason.into()));
    }

    /// Give up the current command.
    fn fail(&mut self, reason: &str) {
        match self.queue.front() {
            Some(Command::Trim) => self.fail_trim(reason),
            Some(Command::Call(call)) => {
                let _ = call.reply.send(Err(Failure::Gone(reason.into())));
            }
            _ => tracing::warn!(reason, "the guest's clock may be behind"),
        }
        // The reply can still come.
        self.synced = false;
        self.finish();
    }

    fn finish(&mut self) {
        self.queue.pop_front();
        self.step = Step::Wanted;
        self.attempts = 0;
    }

    /// The guest opened or closed the port, so earlier commands are void.
    pub fn reconnect(&mut self) {
        self.reply.clear();
        self.synced = false;
        if let (Step::Running(_), Some(Command::Call(_))) = (&self.step, self.queue.front()) {
            // Doing it twice could do harm.
            self.fail("The guest stopped or restarted its agent first");
        }
        self.step = Step::Wanted;
    }

    /// The next command that is due while the guest has the port open.
    pub fn poll(&mut self) -> Option<Vec<u8>> {
        if self.queue.is_empty() {
            self.queue.push_back(Command::Call(self.session.next()?));
        }
        let command = self.queue.front()?;
        match self.step {
            Step::Wanted => (),
            Step::Running(since) if !matches!(command, Command::SetTime) => {
                let (limit, reason) = match command {
                    Command::Trim => (TRIM_TIMEOUT, "The guest did not finish in time"),
                    Command::Call(call) => (call.limit, SILENT),
                    Command::SetTime => (REPLY_TIMEOUT, SILENT),
                };
                if since.elapsed() >= limit {
                    self.fail(reason);
                }
                return None;
            }
            Step::Syncing(since) | Step::Running(since) => {
                if since.elapsed() < REPLY_TIMEOUT {
                    return None;
                }
            }
        }
        if let (true, Command::Call(call)) = (self.synced, command) {
            self.step = Step::Running(Instant::now());
            return Some(call.command.clone());
        }
        if self.attempts == ATTEMPTS {
            self.fail(SILENT);
            return None;
        }
        self.attempts += 1;
        self.sync = self.sync.wrapping_add(1);
        self.step = Step::Syncing(Instant::now());
        self.reply.clear();
        // The first byte makes the agent drop a command that was cut off.
        let command = format!(
            "\n{{\"execute\":\"guest-sync-delimited\",\"arguments\":{{\"id\":{}}}}}\n",
            self.sync
        );
        let mut bytes = command.into_bytes();
        bytes[0] = 0xff;
        Some(bytes)
    }

    /// Take bytes from the guest. Returns the command that follows them.
    pub fn receive(&mut self, bytes: &[u8]) -> Option<Vec<u8>> {
        let mut next = None;
        for part in bytes.split_inclusive(|&b| b == b'\n') {
            let (running, largest) = match (&self.step, self.queue.front()) {
                (Step::Running(_), Some(Command::Call(call))) => (true, call.largest),
                (Step::Running(_), _) => (true, MAX_REPLY),
                _ => (false, MAX_REPLY),
            };
            if self.reply.len() + part.len() > largest {
                self.reply.clear();
                if running {
                    self.fail("The guest agent sent an oversized reply");
                    continue;
                }
                // The rest of a reply from before a restore can have any size.
                // What counts begins with a marker, after the end of a line.
                if part.len() > largest {
                    continue;
                }
            }
            self.reply.extend_from_slice(part);
            if part.ends_with(b"\n") {
                let line = std::mem::take(&mut self.reply);
                next = self.line(line).or(next);
            }
        }
        next
    }

    fn line(&mut self, line: Vec<u8>) -> Option<Vec<u8>> {
        let command = self.queue.front()?;
        if let (Step::Running(_), Command::Call(call)) = (&self.step, command) {
            // Its thread reads the reply. That can take a while, and the vCPU
            // should not wait for it.
            let _ = call.reply.send(Ok(line));
            self.finish();
            return self.poll();
        }
        let start = line.iter().rposition(|&b| b == 0xff).map_or(0, |i| i + 1);
        let reply: serde_json::Value = serde_json::from_slice(&line[start..]).ok()?;
        match self.step {
            // Anything else answers an earlier command.
            Step::Syncing(_) if reply["return"] == self.sync => {
                self.answered = true;
                self.synced = true;
                let bytes = match command {
                    Command::SetTime => {
                        let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?;
                        format!(
                            "{{\"execute\":\"guest-set-time\",\"arguments\":{{\"time\":{}}}}}\n",
                            now.as_nanos()
                        )
                        .into_bytes()
                    }
                    Command::Trim => b"{\"execute\":\"guest-fstrim\"}\n".into(),
                    Command::Call(call) => call.command.clone(),
                };
                self.step = Step::Running(Instant::now());
                Some(bytes)
            }
            Step::Running(_) => {
                let error = reply["error"]["desc"].as_str();
                match (command, error) {
                    // The agent sets the system clock first. Debian does not
                    // install the tool that then sets the hardware clock.
                    (Command::SetTime, Some(error)) if !error.contains("hardware clock") => {
                        self.fail(&printable(error));
                        return None;
                    }
                    (Command::SetTime, _) => tracing::info!("the guest agent corrected the clock"),
                    (_, Some(error)) => {
                        self.fail(&printable(error));
                        return None;
                    }
                    (_, None) => self.trimmed(&reply["return"]["paths"]),
                }
                self.finish();
                None
            }
            _ => None,
        }
    }

    /// File systems that cannot discard, such as `/boot/efi`, are normal.
    fn trimmed(&mut self, paths: &serde_json::Value) {
        let paths = paths.as_array().map_or(&[][..], |paths| paths);
        let done = paths.iter().filter(|path| path["error"].is_null());
        if done.clone().count() == 0 {
            let error = paths.iter().find_map(|path| path["error"].as_str());
            self.fail_trim(&printable(
                error.unwrap_or("The guest found no file system"),
            ));
            return;
        }
        let bytes: u64 = done
            .filter_map(|path| path["trimmed"].as_u64())
            .fold(0, u64::saturating_add);
        tracing::info!(bytes, "the guest discarded its unused blocks");
        self.report = Some(Reclaim::Done);
    }
}

/// The guest chose this text, and people read it.
pub fn printable(text: &str) -> String {
    let text = text.chars().filter(|c| !c.is_control());
    text.take(200).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn time(command: &[u8]) -> u128 {
        let v: serde_json::Value = serde_json::from_slice(command).unwrap();
        assert_eq!(v["execute"], "guest-set-time");
        v["arguments"]["time"].as_u64().unwrap().into()
    }

    /// Answer the synchronization that is due and return the command after it.
    fn answer(agent: &mut Agent) -> String {
        let sync = String::from_utf8_lossy(&agent.poll().unwrap()[1..]).into_owned();
        let sync: serde_json::Value = serde_json::from_str(&sync).unwrap();
        let reply = format!("\u{ff}{{\"return\": {}}}\n", sync["arguments"]["id"]);
        let reply: Vec<u8> = reply.chars().map(|c| c as u8).collect();
        String::from_utf8(agent.receive(&reply).unwrap()).unwrap()
    }

    #[test]
    fn corrects_the_clock_once() {
        let mut agent = Agent::default();
        assert_eq!(agent.poll(), None);
        agent.correct_clock();
        let sync = agent.poll().unwrap();
        assert_eq!(sync[0], 0xff);
        assert!(sync.ends_with(b"\"id\":1}}\n"));
        assert_eq!(agent.poll(), None);
        // Stale output, a parse error for the marker, then a split answer.
        assert_eq!(agent.receive(b"{\"return\": {}}\r\n"), None);
        assert_eq!(
            agent.receive(b"{\"error\": {\"desc\": \"x\"}}\n\xff{\"ret"),
            None
        );
        let before = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
        let command = agent.receive(b"urn\": 1}\n").unwrap();
        assert!(time(&command) >= before.as_nanos());
        assert_eq!(agent.receive(b"{\"return\": {}}\n"), None);
        assert!(agent.queue.is_empty());
        assert_eq!(agent.poll(), None);
        assert_eq!(agent.take_report(), None);
    }

    #[test]
    fn trims_after_the_clock_and_reports() {
        for (reply, expected) in [
            (
                r#"{"return": {"paths": [{"path": "/boot/efi", "error": "trim not supported"}, {"path": "/", "minimum": 0, "trimmed": 9000}]}}"#,
                Reclaim::Done,
            ),
            (
                r#"{"return": {"paths": [{"path": "/", "error": "trim not supported"}]}}"#,
                Reclaim::Failed("trim not supported".into()),
            ),
            (
                r#"{"return": {"paths": []}}"#,
                Reclaim::Failed("The guest found no file system".into()),
            ),
            (
                r#"[]"#,
                Reclaim::Failed("The guest found no file system".into()),
            ),
            (
                r#"{"error": {"desc": "Command guest-fstrim\u0007 has been disabled"}}"#,
                Reclaim::Failed("Command guest-fstrim has been disabled".into()),
            ),
        ] {
            let mut agent = Agent::default();
            agent.correct_clock();
            agent.trim(true);
            agent.trim(true);
            assert!(answer(&mut agent).contains("guest-set-time"));
            agent.receive(b"{\"return\": {}}\n");
            assert_eq!(answer(&mut agent), "{\"execute\":\"guest-fstrim\"}\n");
            // It takes longer than any other reply.
            agent.step = Step::Running(Instant::now() - REPLY_TIMEOUT * 2);
            assert_eq!((agent.poll(), agent.take_report()), (None, None));
            assert_eq!(agent.receive(format!("{reply}\n").as_bytes()), None);
            assert_eq!(agent.take_report(), Some(expected));
            assert_eq!((agent.take_report(), agent.poll()), (None, None));
        }
    }

    #[test]
    fn a_trim_that_cannot_finish_is_reported() {
        let failed = |agent: &mut Agent, reason: &str| match agent.take_report() {
            Some(Reclaim::Failed(text)) => assert!(text.contains(reason), "{text}"),
            other => panic!("{reason}: {other:?}"),
        };
        let mut agent = Agent::default();
        agent.trim(false);
        failed(&mut agent, "not running");
        assert_eq!(agent.poll(), None);

        agent.trim(true);
        answer(&mut agent);
        agent.reset();
        failed(&mut agent, "restarted");
        assert_eq!(agent.poll(), None);

        agent.trim(true);
        answer(&mut agent);
        if let Some(past) = Instant::now().checked_sub(TRIM_TIMEOUT) {
            agent.step = Step::Running(past);
            assert_eq!(agent.poll(), None);
            failed(&mut agent, "in time");
        } else {
            agent.reset();
            agent.take_report();
        }

        agent.trim(true);
        for _ in 0..ATTEMPTS {
            assert!(agent.poll().is_some());
            agent.reconnect();
        }
        assert_eq!(agent.poll(), None);
        failed(&mut agent, "did not answer");
    }

    #[test]
    fn retries_and_gives_up() {
        let mut agent = Agent::default();
        agent.correct_clock();
        for _ in 0..ATTEMPTS {
            assert!(agent.poll().is_some());
            // The agent restarted.
            agent.reconnect();
        }
        assert_eq!(agent.poll(), None);
        assert!(agent.queue.is_empty());
    }

    #[test]
    fn hostile_replies() {
        let mut agent = Agent::default();
        agent.receive(&vec![b'['; MAX_REPLY + 1]);
        agent.correct_clock();
        agent.poll().unwrap();
        for bytes in [
            &b"\n\n\xff\n"[..],
            b"null\n[]\n\"\"\n",
            b"{\"return\": 2}\n",
        ] {
            assert_eq!(agent.receive(bytes), None);
        }
        assert!(matches!(agent.step, Step::Syncing(_)));
        agent.receive(b"{\"return\": 1}\n").unwrap();
        assert_eq!(agent.receive(&vec![b'['; MAX_REPLY]), None);
        assert_eq!(agent.receive(b"["), None);
        assert_eq!((agent.reply.len(), agent.queue.len()), (0, 0));
    }

    /// An agent that a session calls, with a counter for its wakes.
    fn connected() -> (Agent, AgentSession, Arc<std::sync::atomic::AtomicU32>) {
        let (mut agent, session) = (Agent::default(), AgentSession::default());
        let wakes = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let count = wakes.clone();
        let wake = move || {
            count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        };
        agent.connect(session.clone(), Arc::new(wake));
        (agent, session, wakes)
    }

    fn call(session: &AgentSession, number: u32) -> Pending {
        session.call(&serde_json::json!({ "execute": number }), 100, CALL_TIMEOUT)
    }

    fn gone(pending: Pending, reason: &str) {
        match pending.wait() {
            Err(Failure::Gone(text)) => assert!(text.contains(reason), "{text}"),
            other => panic!("{reason}: {other:?}"),
        }
    }

    #[test]
    fn calls_get_their_replies() {
        let (mut agent, session, wakes) = connected();
        let first = call(&session, 1);
        let second = call(&session, 2);
        assert_eq!(wakes.load(std::sync::atomic::Ordering::Relaxed), 2);
        assert_eq!(answer(&mut agent), "{\"execute\":1}\n");
        assert_eq!((agent.poll(), agent.receive(b"{\"a")), (None, None));
        // The next one follows at once, without another synchronization.
        assert_eq!(agent.receive(b"\": 1}\n").unwrap(), b"{\"execute\":2}\n");
        assert_eq!(first.wait().unwrap(), b"{\"a\": 1}\n");
        // The clock comes next, and does not end the call that runs.
        agent.correct_clock();
        let third = call(&session, 3);
        let sync = agent.receive(b"x\n").unwrap();
        assert_eq!((second.wait().unwrap(), sync[0]), (b"x\n".to_vec(), 0xff));
        let id = agent.sync;
        let time = agent.receive(format!("{{\"return\": {id}}}\n").as_bytes());
        assert!(
            String::from_utf8(time.unwrap())
                .unwrap()
                .contains("set-time")
        );
        assert_eq!(agent.receive(b"{\"return\": {}}\n"), None);
        assert_eq!(agent.poll().unwrap(), b"{\"execute\":3}\n");
        // Nobody waits for this one any more.
        drop(third);
        assert_eq!(agent.receive(b"y\n"), None);
        assert_eq!((agent.poll(), agent.queue.len()), (None, 0));
    }

    #[test]
    fn calls_without_a_reply_end() {
        gone(call(&AgentSession::default(), 1), "stopped");
        let (mut agent, session, _) = connected();
        type End = (&'static str, fn(&mut Agent));
        let ends: [End; 5] = [
            ("not running", |agent| agent.refuse_calls("not running")),
            ("restarted", Agent::reset),
            ("restarted its agent", Agent::reconnect),
            ("oversized", |agent| {
                assert_eq!(agent.receive(&[b'x'; 101]), None);
            }),
            ("did not answer", |agent| {
                if let Some(past) = Instant::now().checked_sub(CALL_TIMEOUT) {
                    agent.step = Step::Running(past);
                    // The guest did not run for most of that time.
                    agent.restart_clock();
                    assert_eq!((agent.poll(), agent.queue.len()), (None, 1));
                    agent.step = Step::Running(past);
                    assert_eq!(agent.poll(), None);
                } else {
                    agent.fail(SILENT);
                }
            }),
        ];
        for (reason, end) in ends {
            agent.synced = false;
            let pending = call(&session, 1);
            answer(&mut agent);
            end(&mut agent);
            gone(pending, reason);
            // What still arrives does not count as the next reply.
            let next = call(&session, 2);
            agent.receive(b"late\n");
            assert_eq!(answer(&mut agent), "{\"execute\":2}\n", "{reason}");
            agent.receive(b"z\n");
            assert_eq!(next.wait().unwrap(), b"z\n");
        }
        // Calls that wait end as well, and those of the next guest go on.
        let (old, waits) = (call(&session, 1), call(&session, 2));
        assert_eq!(agent.poll().unwrap(), b"{\"execute\":1}\n");
        let mut next = Agent::default();
        next.connect(session.clone(), Arc::new(|| ()));
        gone(waits, "stopped");
        let new = call(&session, 3);
        drop(agent);
        gone(old, "stopped");
        assert_eq!(answer(&mut next), "{\"execute\":3}\n");
        drop(next);
        gone(new, "stopped");
        gone(call(&session, 4), "stopped");
    }

    /// A snapshot can contain the rest of a reply, which arrives after a restore.
    #[test]
    fn old_data_does_not_stop_the_clock() {
        for size in [10, MAX_REPLY, 5 * MAX_REPLY] {
            for chunk in [1000, 32 << 10, size + 100] {
                let mut agent = Agent::default();
                agent.correct_clock();
                let sync = agent.poll().unwrap();
                assert!(sync.starts_with(b"\xff{"));
                let mut old = vec![b'A'; size];
                old.extend(b"\"}}\n{\"error\": {}}\n\xff{\"return\": 1}\n");
                let next = old.chunks(chunk).filter_map(|part| agent.receive(part));
                let next = next.collect::<Vec<_>>();
                assert_eq!(next.len(), 1, "{size} {chunk}");
                time(&next[0]);
            }
        }
    }
}
