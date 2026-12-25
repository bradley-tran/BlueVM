//! Host side of the QEMU guest agent. BlueVM asks it to correct the guest's
//! clock after a resume and, when the user wants space back, to discard what its
//! file systems do not use. It sends no other command. Replies come from the
//! guest and are only compared, logged or shown.
use std::{
    collections::VecDeque,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

pub const PORT_NAME: &[u8] = b"org.qemu.guest_agent.0";
const MAX_REPLY: usize = 64 << 10;
const REPLY_TIMEOUT: Duration = Duration::from_secs(5);
/// A large and fragmented file system can take minutes.
const TRIM_TIMEOUT: Duration = Duration::from_secs(15 * 60);
const ATTEMPTS: u32 = 5;

/// How the request to free unused disk space is going.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum Reclaim {
    #[default]
    Idle,
    Running,
    Done,
    Failed(String),
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Command {
    SetTime,
    Trim,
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
    step: Step,
    attempts: u32,
    /// Number of the last synchronization, which its answer repeats.
    sync: u32,
    reply: Vec<u8>,
    /// News about `Command::Trim`.
    report: Option<Reclaim>,
    /// It answered at least once. An open port alone does not mean that an
    /// agent runs, because UEFI firmware also opens it.
    pub answered: bool,
}

impl Agent {
    pub fn correct_clock(&mut self) {
        self.push(Command::SetTime);
    }

    /// Discard unused blocks. `take_report` tells how it went.
    pub fn trim(&mut self, connected: bool) {
        if connected {
            self.push(Command::Trim);
        } else {
            self.fail_trim("The guest agent is not running");
        }
    }

    pub fn take_report(&mut self) -> Option<Reclaim> {
        self.report.take()
    }

    /// The guest reset the device and forgets every command.
    pub fn reset(&mut self) {
        let trimming = self.queue.contains(&Command::Trim);
        *self = Self {
            report: self.report.take(),
            answered: self.answered,
            ..Default::default()
        };
        if trimming {
            self.fail_trim("The guest stopped or restarted first");
        }
    }

    fn push(&mut self, command: Command) {
        if !self.queue.contains(&command) {
            self.queue.push_back(command);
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
            _ => tracing::warn!(reason, "the guest's clock may be behind"),
        }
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
        self.step = Step::Wanted;
    }

    /// The next command that is due while the guest has the port open.
    pub fn poll(&mut self) -> Option<Vec<u8>> {
        let command = *self.queue.front()?;
        match self.step {
            Step::Wanted => (),
            Step::Running(since) if command == Command::Trim => {
                if since.elapsed() >= TRIM_TIMEOUT {
                    self.fail("The guest did not finish in time");
                }
                return None;
            }
            Step::Syncing(since) | Step::Running(since) => {
                if since.elapsed() < REPLY_TIMEOUT {
                    return None;
                }
            }
        }
        if self.attempts == ATTEMPTS {
            self.fail("The guest agent did not answer");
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
            if self.reply.len() + part.len() > MAX_REPLY {
                self.reply.clear();
                if !self.queue.is_empty() {
                    self.fail("The guest agent sent an oversized reply");
                }
                return None;
            }
            self.reply.extend_from_slice(part);
            if part.ends_with(b"\n") {
                let line = std::mem::take(&mut self.reply);
                next = self.line(&line).or(next);
            }
        }
        next
    }

    fn line(&mut self, line: &[u8]) -> Option<Vec<u8>> {
        let start = line.iter().rposition(|&b| b == 0xff).map_or(0, |i| i + 1);
        let reply: serde_json::Value = serde_json::from_slice(&line[start..]).ok()?;
        let command = *self.queue.front()?;
        match self.step {
            // Anything else answers an earlier command.
            Step::Syncing(_) if reply["return"] == self.sync => {
                self.answered = true;
                self.step = Step::Running(Instant::now());
                let command = match command {
                    Command::SetTime => {
                        let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?;
                        format!(
                            "{{\"execute\":\"guest-set-time\",\"arguments\":{{\"time\":{}}}}}\n",
                            now.as_nanos()
                        )
                    }
                    Command::Trim => "{\"execute\":\"guest-fstrim\"}\n".into(),
                };
                Some(command.into_bytes())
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
                    (Command::Trim, Some(error)) => {
                        self.fail(&printable(error));
                        return None;
                    }
                    (Command::Trim, None) => self.trimmed(&reply["return"]["paths"]),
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
fn printable(text: &str) -> String {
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
        assert_eq!(agent.receive(&vec![b'['; MAX_REPLY]), None);
        assert_eq!(agent.receive(b"["), None);
        assert_eq!((agent.reply.len(), agent.queue.len()), (0, 0));
    }
}
