//! Host side of the QEMU guest agent, which corrects the guest's clock after a
//! resume. BlueVM sends no other command. Replies come from the guest and are
//! only compared or logged.
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const PORT_NAME: &[u8] = b"org.qemu.guest_agent.0";
const MAX_REPLY: usize = 64 << 10;
const REPLY_TIMEOUT: Duration = Duration::from_secs(5);
const ATTEMPTS: u32 = 5;

#[derive(Default, Debug, PartialEq)]
enum Step {
    #[default]
    Idle,
    /// Waiting for the guest to open the port.
    Wanted,
    Syncing(Instant),
    Setting(Instant),
}

#[derive(Default)]
pub struct Agent {
    step: Step,
    attempts: u32,
    reply: Vec<u8>,
}

impl Agent {
    pub fn correct_clock(&mut self) {
        self.step = Step::Wanted;
        self.attempts = 0;
    }

    /// The guest opened or closed the port, so earlier commands are void.
    pub fn reconnect(&mut self) {
        self.reply.clear();
        if self.step != Step::Idle {
            self.step = Step::Wanted;
        }
    }

    /// The next command that is due while the guest has the port open.
    pub fn poll(&mut self) -> Option<Vec<u8>> {
        match self.step {
            Step::Wanted => (),
            Step::Syncing(since) | Step::Setting(since) if since.elapsed() >= REPLY_TIMEOUT => (),
            _ => return None,
        }
        if self.attempts == ATTEMPTS {
            tracing::warn!("the guest agent did not answer. The guest's clock may be behind");
            self.step = Step::Idle;
            return None;
        }
        self.attempts += 1;
        self.step = Step::Syncing(Instant::now());
        self.reply.clear();
        // The first byte makes the agent drop a command that was cut off.
        let command = format!(
            "\n{{\"execute\":\"guest-sync-delimited\",\"arguments\":{{\"id\":{}}}}}\n",
            self.attempts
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
                tracing::warn!("ignoring an oversized guest agent reply");
                self.reply.clear();
                self.step = Step::Idle;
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
        match self.step {
            // Anything else answers a command from before the resume.
            Step::Syncing(_) if reply["return"] == self.attempts => {
                self.step = Step::Setting(Instant::now());
                let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?;
                Some(
                    format!(
                        "{{\"execute\":\"guest-set-time\",\"arguments\":{{\"time\":{}}}}}\n",
                        now.as_nanos()
                    )
                    .into_bytes(),
                )
            }
            Step::Setting(_) => {
                self.step = Step::Idle;
                match reply["error"]["desc"].as_str() {
                    // The agent sets the system clock first. Debian does not
                    // install the tool that then sets the hardware clock.
                    Some(error) if !error.contains("hardware clock") => {
                        let error: String = error.chars().take(200).collect();
                        tracing::warn!(?error, "the guest agent could not set the clock");
                    }
                    _ => tracing::info!("the guest agent corrected the clock"),
                }
                None
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn time(command: &[u8]) -> u128 {
        let v: serde_json::Value = serde_json::from_slice(command).unwrap();
        assert_eq!(v["execute"], "guest-set-time");
        v["arguments"]["time"].as_u64().unwrap().into()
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
        assert_eq!(agent.step, Step::Idle);
        assert_eq!(agent.poll(), None);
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
        assert_eq!(agent.step, Step::Idle);
    }

    #[test]
    fn hostile_replies() {
        let mut agent = Agent::default();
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
        assert_eq!((agent.reply.len(), &agent.step), (0, &Step::Idle));
    }
}
