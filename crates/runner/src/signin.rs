//! Resumes a VM when the user signs in, if it was suspended because Windows
//! ended the session before.
//!
//! Windows runs the commands under `RunOnce` at the next sign-in and removes
//! them. The desktop can wait for them, so the command only starts another
//! runner, which then loads the VM.
use anyhow::{Context, Result, bail, ensure};
use bluevm_core::Uuid;
use std::{
    ffi::OsString,
    io,
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};
use windows_sys::Win32::{
    Foundation::{ERROR_ACCESS_DENIED, ERROR_FILE_NOT_FOUND},
    System::{
        Registry::{HKEY_CURRENT_USER, REG_SZ, RegDeleteKeyValueW, RegSetKeyValueW},
        Threading::{CREATE_BREAKAWAY_FROM_JOB, CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW},
    },
};

const RUN_ONCE: &str = r"Software\Microsoft\Windows\CurrentVersion\RunOnce";
/// What Windows calls, with a VM and optionally the folder of its library.
pub const STARTER: &str = "--signed-in";
/// Tells the runner that nobody waits for the VM.
pub const BACKGROUND: &str = "--after-sign-in";
const HOME: &str = "BLUEVM_HOME";
/// Windows ignores longer commands.
const MAX_COMMAND: usize = 260;

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

fn value(id: Uuid) -> Vec<u16> {
    wide(&format!("BlueVM {id}"))
}

fn check(status: u32) -> Result<()> {
    match status {
        0 => Ok(()),
        code => Err(io::Error::from_raw_os_error(code as i32).into()),
    }
}

/// An argument as programs take it apart again. Paths have no quotes in them.
fn quoted(path: &Path) -> Result<String> {
    let path = path.to_str().context("a path is not valid Unicode")?;
    let end = &path[path.trim_end_matches('\\').len()..];
    Ok(format!("\"{path}{end}\""))
}

fn command(exe: &Path, id: Uuid, home: Option<&Path>) -> Result<String> {
    let mut command = format!("{} {STARTER} {id}", quoted(exe)?);
    if let Some(home) = home {
        command += " ";
        command += &quoted(home)?;
    }
    ensure!(
        command.encode_utf16().count() <= MAX_COMMAND,
        "the paths of BlueVM and its library are too long"
    );
    Ok(command)
}

/// Resume the VM at the next sign-in.
pub fn remember(id: Uuid) -> Result<()> {
    let home = std::env::var_os(HOME)
        .map(std::path::absolute)
        .transpose()?;
    let command = command(&std::env::current_exe()?, id, home.as_deref())?;
    set(RUN_ONCE, id, &command).context("cannot resume this VM after the next sign-in")
}

pub fn forget(id: Uuid) {
    if let Err(error) = remove(RUN_ONCE, id) {
        tracing::warn!(%error, "cannot change what happens after the next sign-in");
    }
}

fn set(key: &str, id: Uuid, command: &str) -> Result<()> {
    let data = wide(command);
    // SAFETY: all strings are NUL-terminated and outlive the call.
    check(unsafe {
        RegSetKeyValueW(
            HKEY_CURRENT_USER,
            wide(key).as_ptr(),
            value(id).as_ptr(),
            REG_SZ,
            data.as_ptr().cast(),
            size_of_val(&data[..]) as u32,
        )
    })
}

fn remove(key: &str, id: Uuid) -> Result<()> {
    // SAFETY: both strings are NUL-terminated and outlive the call.
    match unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, wide(key).as_ptr(), value(id).as_ptr()) } {
        ERROR_FILE_NOT_FOUND => Ok(()),
        status => check(status),
    }
}

/// Carry out the command from above.
pub fn start(mut args: impl Iterator<Item = OsString>) -> Result<()> {
    let id = args.next().context("missing VM id")?;
    let home = args.next().map(PathBuf::from);
    let launch = |flags| {
        let mut runner = Command::new(std::env::current_exe()?);
        runner
            .args([&id, &OsString::from(BACKGROUND)])
            .creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP | flags)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if let Some(home) = &home {
            runner.env(HOME, home);
        }
        runner.spawn()
    };
    // Windows can wait for all processes in the job of this one, but does not
    // always let them leave it.
    match launch(CREATE_BREAKAWAY_FROM_JOB) {
        Err(e) if e.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32) => launch(0)?,
        Err(e) => bail!(e),
        Ok(child) => child,
    };
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::System::Registry::{RRF_RT_REG_SZ, RegDeleteKeyW, RegGetValueW};

    #[test]
    fn commands_reach_the_runner_unchanged() -> Result<()> {
        let id = Uuid::new_v4();
        let exe = Path::new(r"C:\Program Files\BlueVM\bluevm-runner.exe");
        let short = format!(r#""C:\Program Files\BlueVM\bluevm-runner.exe" --signed-in {id}"#);
        assert_eq!(command(exe, id, None)?, short);
        for (home, expected) in [
            (r"D:\My VMs", r#""D:\My VMs""#),
            (r"E:\", r#""E:\\""#),
            (r"\\server\Größe 100%", r#""\\server\Größe 100%""#),
        ] {
            let line = command(exe, id, Some(Path::new(home)))?;
            assert_eq!(line, format!("{short} {expected}"));
        }
        let long = PathBuf::from(format!(r"C:\{}", "x".repeat(200)));
        assert!(command(exe, id, Some(&long)).is_err());
        Ok(())
    }

    #[test]
    fn entries_come_and_go() -> Result<()> {
        // Never the real key, or this PC would run the command.
        let key = format!(r"Software\BlueVM-test-{}", Uuid::new_v4());
        let id = Uuid::new_v4();
        let read = || {
            let mut data = [0u16; 300];
            let mut len = size_of_val(&data) as u32;
            // SAFETY: the buffer has the given length.
            let status = unsafe {
                RegGetValueW(
                    HKEY_CURRENT_USER,
                    wide(&key).as_ptr(),
                    value(id).as_ptr(),
                    RRF_RT_REG_SZ,
                    std::ptr::null_mut(),
                    data.as_mut_ptr().cast(),
                    &mut len,
                )
            };
            (status == 0).then(|| String::from_utf16_lossy(&data[..len as usize / 2 - 1]))
        };
        remove(&key, id)?;
        set(&key, id, "one")?;
        set(&key, id, "zwei ü")?;
        assert_eq!(read().as_deref(), Some("zwei ü"));
        remove(&key, id)?;
        remove(&key, id)?;
        assert_eq!(read(), None);
        // SAFETY: deletes the empty key from above.
        check(unsafe { RegDeleteKeyW(HKEY_CURRENT_USER, wide(&key).as_ptr()) })
    }
}
