//! Local runner protocol. Each connection carries a single request.
use crate::{ERROR, InventoryError, Library, Uuid};
use anyhow::{Context, Result, bail, ensure};
use std::{
    os::windows::process::CommandExt,
    process::{Command, Stdio},
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::windows::named_pipe::{ClientOptions, NamedPipeServer, ServerOptions},
    time::{sleep, timeout},
};
use windows_sys::Win32::{
    Foundation::LocalFree,
    Security::{Authorization::*, SECURITY_ATTRIBUTES},
    System::Threading::{CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW},
};

/// Bytes per second that a hard disk reads even when it is busy.
const SLOWEST_LOAD: u64 = 20 << 20;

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
            _ => bail!("invalid action"),
        })
    }
}
fn name(id: Uuid) -> String {
    format!(r"\\.\pipe\BlueVM-v1-{id}")
}
fn listen(id: Uuid, first: bool) -> Result<NamedPipeServer> {
    // Only the local object owner can connect to the control endpoint.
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
            .create_with_security_attributes_raw(name(id), std::ptr::from_mut(&mut sa).cast());
        LocalFree(sd);
        Ok(pipe?)
    }
}
pub async fn serve(
    id: Uuid,
    handler: impl Fn(Action) -> Result<Vec<u8>> + Sync + Send + 'static,
) -> Result<()> {
    let handler = std::sync::Arc::new(handler);
    let mut next = listen(id, true)?;
    loop {
        next.connect().await?;
        let mut client = next;
        next = listen(id, false)?;
        let handler = handler.clone();
        tokio::spawn(async move {
            let _ = timeout(Duration::from_secs(3), async {
                let action = Action::decode(client.read_u8().await?)?;
                let (status, body) = match handler(action) {
                    Ok(data) => (0, data),
                    Err(e) => (1, e.to_string().into_bytes()),
                };
                client.write_u8(status).await?;
                client.write_u32_le(body.len() as u32).await?;
                client.write_all(&body).await?;
                let _ = client.read_u8().await;
                Ok::<(), anyhow::Error>(())
            })
            .await;
        });
    }
}
pub async fn request(id: Uuid, action: Action) -> Result<Vec<u8>> {
    timeout(Duration::from_secs(3), async {
        let mut pipe = ClientOptions::new()
            .open(name(id))
            .context("VM not running or control pipe unavailable")?;
        pipe.write_u8(action.byte()).await?;
        let status = pipe.read_u8().await?;
        let len = pipe.read_u32_le().await? as usize;
        ensure!(len <= 320 * 180 * 4, "invalid runner response");
        let mut body = vec![0; len];
        pipe.read_exact(&mut body).await?;
        let _ = pipe.write_u8(0).await;
        ensure!(status == 0, "{}", String::from_utf8_lossy(&body));
        Ok(body)
    })
    .await
    .context("runner timed out")?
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
pub fn doctor() -> Result<()> {
    let output = runner()?.arg("--doctor").output()?;
    ensure!(
        output.status.success(),
        "WHP check failed ({}). Enable Windows Hypervisor Platform and CPU virtualization, then reboot. {}",
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(())
}

pub async fn start(lib: &Library, id: Uuid) -> Result<()> {
    if lib.busy(id) {
        return Err(InventoryError::Busy.into());
    }
    // Loading a large saved state from a hard disk can take minutes.
    let saved = lib.get(id)?.suspended.map_or(0, |s| s.bytes);
    let limit = Duration::from_secs(120 + saved / SLOWEST_LOAD);
    let mut child = runner()?
        .arg(id.to_string())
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

fn last_error(lib: &Library, id: Uuid) -> String {
    std::fs::read_to_string(lib.dir(id).join(ERROR)).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn local_control() -> Result<()> {
        let id = Uuid::new_v4();
        let task = tokio::spawn(serve(id, |a| {
            ensure!(matches!(a, Action::Status), "denied");
            Ok(vec![42])
        }));
        tokio::task::yield_now().await;
        assert_eq!(request(id, Action::Status).await?, vec![42]);
        assert!(request(id, Action::Force).await.is_err());
        task.abort();
        Ok(())
    }
}
