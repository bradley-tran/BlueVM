//! What a guest asks before it has a picture. An encrypted disk needs its
//! password early, and some systems load the driver for the virtio display only
//! from that disk. Until then the only trace of the question is a line on the
//! serial port that has no end yet.
use std::time::{Duration, Instant};

/// A guest that is just writing a line finishes it sooner.
const PAUSE: Duration = Duration::from_secs(1);
/// Most guests need less time to start their display.
const PATIENCE: Duration = Duration::from_secs(5);
const MAX_LINE: usize = 512;
const MAX_QUESTION: usize = 160;

/// What the console tells the user while the guest has no picture.
#[derive(Debug, Clone, Default, PartialEq)]
pub enum NoPicture {
    /// There is a picture, or there will be one soon.
    #[default]
    Fine,
    /// The guest has had enough time to start its display.
    Late,
    /// The guest waits for an answer to this.
    Question(String),
}

/// The line that the guest is writing to its serial port.
#[derive(Default)]
pub struct Line {
    bytes: Vec<u8>,
    written: Option<Instant>,
}

impl Line {
    pub fn restore(bytes: Vec<u8>) -> Self {
        Self {
            bytes,
            written: Some(Instant::now()),
        }
    }

    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub fn write(&mut self, byte: u8) {
        if byte == b'\n' {
            self.bytes.clear();
        } else if self.bytes.len() < MAX_LINE {
            self.bytes.push(byte);
        }
        self.written = Some(Instant::now());
    }

    fn question(&self, now: Instant) -> Option<String> {
        let paused = now.saturating_duration_since(self.written?) >= PAUSE;
        paused.then(|| plain(&self.bytes)).filter(|q| !q.is_empty())
    }

    /// `dark` is the time since when the guest has had no picture.
    pub fn explain(&self, dark: Instant, now: Instant) -> NoPicture {
        match self.question(now) {
            Some(question) => NoPicture::Question(question),
            None if now.saturating_duration_since(dark) >= PATIENCE => NoPicture::Late,
            None => NoPicture::Fine,
        }
    }
}

/// The text without colors and other instructions to a terminal.
fn plain(line: &[u8]) -> String {
    let line = String::from_utf8_lossy(line);
    let mut chars = line.chars();
    let mut text = String::new();
    while let Some(c) = chars.next() {
        match c {
            '\x1b' => {
                if chars.next() == Some('[') {
                    chars.by_ref().find(|c| ('@'..='~').contains(c));
                }
            }
            '\r' => text.clear(),
            '\x08' => {
                text.pop();
            }
            c if c.is_control() => (),
            c => text.push(c),
        }
    }
    text.trim().chars().take(MAX_QUESTION).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(text: &str) -> Line {
        let mut line = Line::default();
        text.bytes().for_each(|b| line.write(b));
        line
    }

    #[test]
    fn only_a_line_without_an_end_is_a_question() {
        // As Ubuntu 26.04 asks for the password of its disk.
        let ubuntu = "[    2.007965] systemd[1]: Reached target local-fs.target.\r\n\
            \x1b[0;1;39mPlease enter passphrase for disk dm_crypt-0: (press TAB for no echo) \x1b[0m";
        let now = Instant::now();
        let later = now + Duration::from_secs(2);
        let asked = line(ubuntu);
        assert_eq!(asked.explain(now, now), NoPicture::Fine);
        let question = NoPicture::Question(
            "Please enter passphrase for disk dm_crypt-0: (press TAB for no echo)".into(),
        );
        assert_eq!(asked.explain(now, later), question);
        // The question outlasts a suspend.
        let resumed = Line::restore(asked.bytes().to_vec());
        assert_eq!(resumed.explain(now, later), question);

        let late = now + Duration::from_secs(20);
        for silent in [
            "",
            "[    1.0] a kernel message\r\n",
            "\x1b[0m \r",
            "\x1b",
            "\x1b[",
        ] {
            assert_eq!(line(silent).explain(now, later), NoPicture::Fine);
            assert_eq!(line(silent).explain(now, late), NoPicture::Late);
        }
    }

    #[test]
    fn a_question_is_short_and_plain() {
        assert_eq!(plain(b"old\rPassword: **\x08 \x08"), "Password: *");
        assert_eq!(plain(b"a\x07\x00b\xff"), "ab\u{fffd}");
        let long = line(&"x".repeat(10_000));
        assert_eq!(long.bytes().len(), MAX_LINE);
        assert_eq!(plain(long.bytes()).len(), MAX_QUESTION);
    }
}
