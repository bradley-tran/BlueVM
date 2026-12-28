//! Passwords come from the console without an echo, or from a program's output.
//! An argument could be read by every other program.
use anyhow::{Context, Result, bail, ensure};
use std::{
    io::{self, Write},
    os::windows::io::AsRawHandle,
    ptr::null,
};
use windows_sys::Win32::System::Console::{GetConsoleMode, ReadConsoleW, SetConsoleMode};

/// Keys arrive one by one, without an echo, and Ctrl+C is one of them.
struct Keys {
    console: io::Stdin,
    mode: u32,
}

impl Keys {
    fn open() -> Result<Self> {
        // A hidden console would let a script wait forever.
        let console = io::stdin();
        let mut mode = 0;
        // SAFETY: the handle is valid, and the output is writable.
        let is_console = unsafe { GetConsoleMode(console.as_raw_handle(), &mut mode) != 0 };
        ensure!(
            is_console,
            "there is no console to ask for the password. Use --password-stdin"
        );
        // SAFETY: the handle is a console.
        let ok = unsafe { SetConsoleMode(console.as_raw_handle(), 0) != 0 };
        ensure!(ok, io::Error::last_os_error());
        Ok(Self { console, mode })
    }

    fn read(&self) -> Result<u16> {
        let (mut unit, mut count) = (0u16, 0);
        let handle = self.console.as_raw_handle();
        // SAFETY: the handle is an open console, and there is room for the one
        // UTF-16 unit that it may write.
        let ok = unsafe { ReadConsoleW(handle, (&raw mut unit).cast(), 1, &mut count, null()) };
        ensure!(ok != 0 && count == 1, io::Error::last_os_error());
        Ok(unit)
    }
}

impl Drop for Keys {
    fn drop(&mut self) {
        // SAFETY: the handle is still open. The mode is the one from before.
        unsafe { SetConsoleMode(self.console.as_raw_handle(), self.mode) };
    }
}

/// Collect keys until Enter. Nothing if somebody presses Ctrl+C.
fn line(mut key: impl FnMut() -> Result<u16>) -> Result<Option<String>> {
    let mut units = Vec::new();
    loop {
        match key()? {
            3 => return Ok(None),
            0x0a | 0x0d => break,
            8 => {
                // A character can take two units.
                if let Some(0xdc00..=0xdfff) = units.pop() {
                    units.pop();
                }
            }
            unit if unit < 0x20 => (),
            unit => units.push(unit),
        }
    }
    let text = String::from_utf16(&units).context("the password has an invalid character")?;
    Ok(Some(text))
}

fn ask(prompt: &str) -> Result<String> {
    let keys = Keys::open()?;
    eprint!("{prompt}: ");
    io::stderr().flush()?;
    let text = line(|| keys.read());
    eprintln!();
    let Some(text) = text? else {
        bail!("canceled");
    };
    ensure!(!text.is_empty(), "enter a password");
    Ok(text)
}

/// The password of an existing file, or a new one, which nobody can recover.
pub(super) fn read(stdin: bool, new: bool) -> Result<String> {
    if stdin {
        let mut text = String::new();
        io::stdin()
            .read_line(&mut text)
            .context("read the password")?;
        let text = text.trim_end_matches(['\r', '\n']);
        ensure!(!text.is_empty(), "the password on stdin is empty");
        return Ok(text.into());
    }
    let text = ask("Password")?;
    if new {
        ensure!(
            ask("Repeat the password")? == text,
            "the passwords are different"
        );
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_become_a_password() {
        let typed = |text: &str| {
            let mut units = text.encode_utf16().collect::<Vec<_>>().into_iter();
            line(|| units.next().context("no more keys")).unwrap()
        };
        assert_eq!(typed("pä ss\r").as_deref(), Some("pä ss"));
        assert_eq!(
            typed("a🔑\u{8}b\u{8}\u{8}\u{8}\u{8}c\t\r").as_deref(),
            Some("c")
        );
        assert_eq!(typed("abc\u{3}"), None);
        assert_eq!(typed("\r").as_deref(), Some(""));
    }
}
