// OpenSSL comes without the debug information that its objects name.
#![allow(linker_messages)]
#![windows_subsystem = "windows"]
mod console;
mod memory;
mod session;
mod signin;
use anyhow::{Context, Result, bail, ensure};
use bluevm_core::{
    AudioMode, ClipboardMode, Desktop, DisplayMode, ERROR, Edit, Firmware, Lease, Library,
    Resolution, Uuid,
    control::{self, Action, CopyStatus, MemoryStatus, Request},
};
use bluevm_vmm::{
    CursorUpdate, DisplayState, Exit, FileSession, GuestSession, Input, LiveSnapshot,
    MemoryReclaim, Microphone, MicrophoneState, NoPicture, Reclaim, Rect, Started,
};
use bytes::Bytes;
use std::{
    fs::{self, File},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};
use tokio::sync::Notify;

// Return the storage only when the preview and iced have both released it.
// The VM thread never waits for the renderer, even when the console is closed.
struct Pixels(Vec<u8>, mpsc::SyncSender<Vec<u8>>);
impl AsRef<[u8]> for Pixels {
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}
impl Drop for Pixels {
    fn drop(&mut self) {
        let _ = self.1.try_send(std::mem::take(&mut self.0));
    }
}

struct Pool(mpsc::SyncSender<Vec<u8>>, mpsc::Receiver<Vec<u8>>);
impl Pool {
    fn new() -> Self {
        let (tx, rx) = mpsc::sync_channel(3);
        Self(tx, rx)
    }

    /// Swap a finished picture for free storage.
    fn exchange(&self, frame: &mut Vec<u8>) -> Bytes {
        let free = self.1.try_recv().unwrap_or_default();
        Bytes::from_owner(Pixels(std::mem::replace(frame, free), self.0.clone()))
    }
}

const PREVIEW_W: usize = 320;
const PREVIEW_H: usize = 180;

#[derive(Clone, Debug)]
pub(crate) struct Frame {
    pub width: u32,
    pub height: u32,
    pub pixels: Bytes,
    /// Goes up with every frame, also across restarts of the guest.
    pub serial: u64,
    /// The frames from this one on differ from `serial` only in `changed`.
    pub since: u64,
    pub changed: Rect,
}

#[derive(Clone, Default)]
pub(crate) struct CursorState {
    pub visible: bool,
    pub x: i32,
    pub y: i32,
    pub generation: u64,
    pub width: u32,
    pub height: u32,
    pub pixels: Option<Bytes>,
}

fn preview(frame: &Frame) -> Vec<u8> {
    let mut out = vec![0u8; PREVIEW_W * PREVIEW_H * 4];
    for px in out.as_chunks_mut::<4>().0.iter_mut() {
        *px = [0, 0, 0, 255];
    }
    let w = frame.width as usize;
    let h = frame.height as usize;
    if w == 0 || h == 0 || frame.pixels.len() < w * h * 4 {
        return out;
    }
    let scale = (PREVIEW_W as f32 / w as f32).min(PREVIEW_H as f32 / h as f32);
    let dst_w = ((w as f32 * scale).round() as usize).clamp(1, PREVIEW_W);
    let dst_h = ((h as f32 * scale).round() as usize).clamp(1, PREVIEW_H);
    let ox = (PREVIEW_W - dst_w) / 2;
    let oy = (PREVIEW_H - dst_h) / 2;
    let src = &frame.pixels;
    for dy in 0..dst_h {
        let sy = (dy * h / dst_h).min(h - 1);
        for dx in 0..dst_w {
            let sx = (dx * w / dst_w).min(w - 1);
            let si = (sy * w + sx) * 4;
            let di = ((oy + dy) * PREVIEW_W + (ox + dx)) * 4;
            out[di..di + 4].copy_from_slice(&src[si..si + 4]);
        }
    }
    out
}

const RECLAIM_HELP: &str = "The guest needs the package qemu-guest-agent. You can also run this in the guest: sudo fstrim -av";
const RECLAIM_HELP_WINDOWS: &str =
    "You can also open the drive's properties in the guest, and there Tools > Optimize";

/// How long the console shows the result of a copy.
const COPIED_TIME: Duration = Duration::from_secs(5);
const COPY_ERROR_TIME: Duration = Duration::from_secs(30);

/// What the console says about files on their way into the guest.
#[derive(Clone, Debug, PartialEq)]
struct CopyNote {
    text: String,
    running: bool,
}

/// The start and the end of a long file name.
fn shorten(name: &str) -> String {
    let chars: Vec<char> = name.chars().collect();
    match chars.len() {
        ..=40 => name.to_owned(),
        n => chars[..24]
            .iter()
            .chain(['…'].iter())
            .chain(&chars[n - 15..])
            .collect(),
    }
}

struct Shared {
    name: Mutex<String>,
    desktop: Option<Desktop>,
    windows: bool,
    bsd: bool,
    has_network: bool,
    firmware: bool,
    display_mode: DisplayMode,
    resolution: Resolution,
    audio: AudioMode,
    muted: Arc<AtomicBool>,
    /// Missing if the guest cannot record.
    microphone: Option<Arc<Microphone>>,
    clipboard: ClipboardMode,
    clipboard_paused: Arc<AtomicBool>,
    typing: Arc<AtomicBool>,
    files: FileSession,
    guest: GuestSession,
    /// Why the console could not copy what the user dropped, and since when.
    refused: Mutex<Option<(String, Instant)>>,
    /// The last job whose result the user has closed.
    closed_job: AtomicU64,
    display: DisplayState,
    boot: AtomicU64,
    frame: Mutex<Option<Frame>>,
    /// The number of frames so far.
    frames: AtomicU64,
    /// The last frame that reached the console's graphics card.
    drawn: Arc<AtomicU64>,
    cursor: Mutex<CursorState>,
    /// Wakes the console for a new frame or pointer.
    news: Notify,
    /// The console has been told about news and has not looked yet.
    told: AtomicBool,
    show: AtomicBool,
    ready: AtomicBool,
    /// Set from the request until the VM has stopped or has to continue.
    suspending: AtomicBool,
    /// Whether that is because Windows ends the session.
    signing_out: AtomicBool,
    done: AtomicBool,
    restart: AtomicBool,
    tx: mpsc::Sender<Input>,
}
impl Shared {
    /// Also valid before the guest runs, which then suspends as it starts.
    fn suspend(&self, signing_out: bool) -> Result<()> {
        if !self.suspending.swap(true, Ordering::SeqCst) {
            self.signing_out.store(signing_out, Ordering::SeqCst);
            self.ready.store(false, Ordering::SeqCst);
            self.tx.send(Input::Suspend)?;
        }
        Ok(())
    }

    /// The guest runs, but it is only ready if it does not stop again at once.
    fn started(&self, reason: Started) {
        match reason {
            Started::New => {
                self.boot.fetch_add(1, Ordering::Release);
            }
            Started::NotSuspended => self.suspending.store(false, Ordering::SeqCst),
            // Windows can have asked for a suspend meanwhile, which comes next.
            Started::Snapshot | Started::Paused => (),
        }
        self.ready.store(true, Ordering::SeqCst);
        if self.suspending.load(Ordering::SeqCst) {
            self.ready.store(false, Ordering::SeqCst);
        }
    }

    fn name(&self) -> String {
        self.name.lock().unwrap().clone()
    }

    /// What the VM waits for while it is saved.
    fn saving(&self) -> Option<String> {
        if self.suspending.load(Ordering::Acquire) {
            // Zero until the first part of the state is written.
            return Some(match self.display.suspending.load(Ordering::Acquire) {
                0 => "Suspending…".to_owned(),
                n => format!("Suspending…  {}%", n - 1),
            });
        }
        match *self.display.snapshot.lock().unwrap() {
            LiveSnapshot::Saving(percent) => Some(format!("Saving snapshot…  {percent}%")),
            _ => None,
        }
    }

    fn copy_note(&self) -> Option<CopyNote> {
        let (status, ended) = self.files.status();
        let ended_text = |text| CopyNote {
            text,
            running: false,
        };
        let Some(ended) = ended else {
            let CopyStatus {
                job,
                file,
                files,
                done_files,
                copied,
                total,
                ..
            } = status;
            if job == 0 {
                return self.refusal().map(ended_text);
            }
            let percent = copied * 100 / total.max(1);
            let mut text = format!("Copying {}   {percent}%", shorten(&file));
            if files > 1 {
                text += &format!("   ({} of {files} files)", (done_files + 1).min(files));
            }
            return Some(CopyNote {
                text,
                running: true,
            });
        };
        if let Some(refusal) = self.refusal() {
            return Some(ended_text(refusal));
        }
        let (text, time) = match status.error {
            Some(error) => (error, COPY_ERROR_TIME),
            None if status.files == 1 => (
                format!("Copied {} into the guest", shorten(&status.file)),
                COPIED_TIME,
            ),
            None => (
                format!("Copied {} files into the guest", status.files),
                COPIED_TIME,
            ),
        };
        let closed = self.closed_job.load(Ordering::Acquire) == status.job;
        (ended < time && !closed).then(|| ended_text(text))
    }

    fn refusal(&self) -> Option<String> {
        let refused = self.refused.lock().unwrap();
        let (text, since) = refused.as_ref()?;
        (since.elapsed() < COPY_ERROR_TIME).then(|| text.clone())
    }

    /// Copy what the user dropped onto the console.
    fn drop_files(&self, files: Vec<std::path::PathBuf>) {
        let result = self
            .check_ready()
            .and_then(|()| self.files.add(files, true));
        *self.refused.lock().unwrap() = result.err().map(|e| (format!("{e:#}"), Instant::now()));
    }

    /// Cancel the copy that runs, or take the note about the last one away.
    fn close_copy_note(&self) {
        let (status, ended) = self.files.status();
        self.refused.lock().unwrap().take();
        match ended {
            Some(_) => self.closed_job.store(status.job, Ordering::Release),
            None => self.files.cancel(),
        }
    }

    /// Show a frame in the console and the preview. `changed` is `None` if the
    /// display adapter cannot tell which part is new.
    fn publish(
        &self,
        (width, height): (u32, u32),
        changed: Option<Rect>,
        pixels: &mut Vec<u8>,
        pool: &Pool,
    ) {
        let mut slot = self.frame.lock().unwrap();
        let before = slot
            .as_ref()
            .filter(|f| (f.width, f.height) == (width, height));
        if changed.is_none() && before.is_some_and(|f| f.pixels == *pixels) {
            return;
        }
        let serial = self.frames.fetch_add(1, Ordering::Relaxed) + 1;
        let (since, changed) = match (before, changed) {
            (Some(f), Some(part)) if self.drawn.load(Ordering::Acquire) >= f.serial => {
                (f.serial, part)
            }
            // The console has skipped the frame before, so it needs both parts.
            (Some(f), Some(part)) => (f.since, f.changed.union(part)),
            _ => (serial, Rect::full(width, height)),
        };
        *slot = Some(Frame {
            width,
            height,
            pixels: pool.exchange(pixels),
            serial,
            since,
            changed,
        });
        drop(slot);
        self.news.notify_one();
    }

    fn check_ready(&self) -> Result<()> {
        ensure!(
            !self.suspending.load(Ordering::Acquire),
            "the VM is being suspended"
        );
        ensure!(self.ready.load(Ordering::Acquire), "still booting");
        Ok(())
    }

    fn snapshot(&self, name: String) -> Result<()> {
        self.check_ready()?;
        let mut state = self.display.snapshot.lock().unwrap();
        ensure!(!state.is_pending(), "another snapshot is being saved");
        *state = LiveSnapshot::Requested(name);
        self.tx.send(Input::Snapshot)?;
        Ok(())
    }

    /// Also answers while the VM is being suspended, because Windows can ask
    /// for that as soon as the snapshot is complete.
    fn snapshot_status(&self) -> Result<Vec<u8>> {
        match &*self.display.snapshot.lock().unwrap() {
            LiveSnapshot::Requested(_) => Ok(vec![1]),
            LiveSnapshot::Saving(percent) => Ok(vec![1 + *percent as u8]),
            LiveSnapshot::Failed(reason) => bail!("{reason}"),
            LiveSnapshot::Idle | LiveSnapshot::Done => Ok(Vec::new()),
        }
    }

    /// `DisplayState::memory` gets the result. A second request waits for the
    /// same one.
    fn reclaim_memory(&self) -> Result<()> {
        let mut state = self.display.memory.lock().unwrap();
        if *state != MemoryReclaim::Running {
            *state = MemoryReclaim::Running;
            self.tx.send(Input::ReclaimMemory)?;
        }
        Ok(())
    }

    fn memory_status(&self) -> MemoryStatus {
        let state = self.display.memory.lock().unwrap().clone();
        MemoryStatus {
            used: bluevm_vmm::memory_in_use(),
            running: state == MemoryReclaim::Running,
            returned: match state {
                MemoryReclaim::Done(bytes) => bytes,
                _ => 0,
            },
            error: match state {
                MemoryReclaim::Failed(reason) => Some(reason),
                _ => None,
            },
        }
    }

    fn handle(&self, action: Action) -> Result<Vec<u8>> {
        if matches!(action, Action::SnapshotStatus) {
            return self.snapshot_status();
        }
        self.check_ready()?;
        match action {
            Action::Status => return Ok(std::process::id().to_le_bytes().to_vec()),
            Action::Show => self.show.store(true, Ordering::Release),
            Action::Force => {
                self.restart.store(false, Ordering::Release);
                self.tx.send(Input::Force)?;
            }
            Action::Restart | Action::Shutdown => {
                self.show.store(true, Ordering::Release);
                self.restart
                    .store(matches!(action, Action::Restart), Ordering::Release);
                self.tx.send(Input::Shutdown)?;
            }
            Action::Suspend => self.suspend(false)?,
            Action::Reclaim => {
                let mut state = self.display.reclaim.lock().unwrap();
                // A second request waits for the same result.
                if *state != Reclaim::Running {
                    *state = Reclaim::Running;
                    self.tx.send(Input::Reclaim)?;
                }
            }
            Action::ReclaimStatus => match &*self.display.reclaim.lock().unwrap() {
                Reclaim::Running => return Ok(vec![1]),
                Reclaim::Failed(reason) => {
                    let help = match self.windows {
                        true => RECLAIM_HELP_WINDOWS,
                        false => RECLAIM_HELP,
                    };
                    bail!("{}. {help}", reason.trim_end_matches('.'))
                }
                Reclaim::Idle | Reclaim::Done => (),
            },
            Action::SnapshotStatus => return self.snapshot_status(),
            Action::CopyStatus => return self.files.status().0.encode(),
            Action::CancelCopy => self.files.cancel(),
            Action::CopyOutStatus => return self.guest.copy_status().encode(),
            Action::CancelCopyOut => self.guest.cancel_copy(),
            Action::ReclaimMemory => self.reclaim_memory()?,
            Action::MemoryStatus => return self.memory_status().encode(),
            Action::Preview => {
                let frame = self.frame.lock().unwrap().clone();
                return Ok(frame.map(|f| preview(&f)).unwrap_or_default());
            }
        }
        Ok(Vec::new())
    }
}

/// The parts of the VM that can change while it runs. Only the VM thread and
/// the control server hold them, because the next runner needs the lease as soon
/// as the VM has stopped. The console can stay open longer.
struct Live {
    lease: Mutex<Lease>,
    network: bluevm_vmm::NetworkSession,
    shares: bluevm_vmm::ShareSession,
    discs: bluevm_vmm::DiscSession,
}

fn run() -> Result<()> {
    let arg = std::env::args().nth(1).context("missing VM id")?;
    if arg == signin::STARTER {
        return signin::start(std::env::args_os().skip(2));
    }
    if arg == "--doctor" {
        bluevm_vmm::smoke_test()?;
        if let Err(error) = bluevm_vmm::hyper_v_features() {
            println!("{error:#}");
        }
        return Ok(());
    }
    let id: Uuid = arg.parse()?;
    let option = std::env::args().nth(2);
    let from_disc = option.as_deref() == Some(control::FROM_DISC);
    let background = option.as_deref() == Some(signin::BACKGROUND);
    let lib = Library::open()?;
    let turn = match background {
        true => {
            // The session can end again before it is this VM's turn.
            let _ = signin::remember(id);
            Some(lib.wait_for_turn()?)
        }
        false => None,
    };
    signin::forget(id);
    let lease = match lib.acquire(id) {
        // The user was faster, or has changed the setting meanwhile.
        Ok(lease)
            if background && (lease.vm.suspended.is_none() || !lease.vm.resume_after_sign_in) =>
        {
            return Ok(());
        }
        Err(_) if background => return Ok(()),
        lease => lease?,
    };
    let dir = lease.dir.clone();
    let _ = fs::remove_file(dir.join(ERROR));
    bluevm_core::log_to(Mutex::new(File::create(dir.join("runner.log"))?));
    let (tx, rx) = mpsc::channel();
    let state = Arc::new(Shared {
        name: lease.vm.name.clone().into(),
        desktop: lease.vm.desktop(),
        windows: lease.vm.windows.is_some(),
        bsd: lease.vm.bsd,
        has_network: lease.vm.network.mode != bluevm_core::NetworkMode::Off,
        firmware: lease.vm.firmware() != Firmware::Direct,
        display_mode: lease.vm.display,
        resolution: lease.vm.resolution,
        audio: lease.vm.audio,
        muted: Arc::new(AtomicBool::new(false)),
        microphone: lease.vm.has_microphone().then(Default::default),
        clipboard: lease.vm.clipboard,
        clipboard_paused: Arc::new(AtomicBool::new(false)),
        typing: Arc::new(AtomicBool::new(false)),
        files: FileSession::new(lease.vm.clipboard, lease.vm.windows.is_some()),
        guest: GuestSession::new(lease.vm.windows.is_some()),
        refused: Default::default(),
        closed_job: 0.into(),
        display: DisplayState {
            dpi: console::system_dpi().into(),
            ..Default::default()
        },
        boot: 0.into(),
        frame: Mutex::new(None),
        frames: 0.into(),
        drawn: Default::default(),
        cursor: Mutex::new(CursorState::default()),
        news: Notify::new(),
        told: false.into(),
        show: false.into(),
        ready: false.into(),
        suspending: false.into(),
        signing_out: false.into(),
        done: false.into(),
        restart: false.into(),
        tx,
    });
    // The VM is still useful if it cannot be suspended at sign-out.
    let exit = || std::process::exit(0);
    if let Err(error) = session::listen(state.clone(), exit) {
        tracing::error!(%error, "cannot suspend the VM when Windows signs out");
    }
    if let Err(error) = memory::watch(state.clone(), lib.clone()) {
        tracing::error!(%error, "cannot return memory when Windows needs it");
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let live = Arc::new(OnceLock::<Live>::new());
    let ipc = state.clone();
    let target = live.clone();
    let server = runtime.spawn(async move {
        let handler = ipc.clone();
        let handle = move |request| match request {
            Request::Action(action) => handler.handle(action),
            Request::Snapshot(name) => handler.snapshot(name).map(|()| Vec::new()),
            Request::Copy(files) => {
                handler.check_ready()?;
                let job = handler.files.add(files, false)?;
                Ok(job.to_le_bytes().to_vec())
            }
            Request::CopyOut(files) => {
                handler.check_ready()?;
                Ok(handler.guest.copy(files)?.to_le_bytes().to_vec())
            }
            Request::Exec(command) => {
                handler.check_ready()?;
                Ok(handler.guest.exec(command)?.to_le_bytes().to_vec())
            }
            Request::ExecResult(id) => {
                let result = handler.guest.exec_result(id)?;
                Ok(result.map(|r| r.encode()).unwrap_or_default())
            }
            Request::CancelExec(id) => {
                handler.guest.cancel_exec(id);
                Ok(Vec::new())
            }
            Request::Edit(edit) => {
                let live = target.get().context("still booting")?;
                let name = match &edit {
                    Edit::Rename(name) => Some(name.clone()),
                    _ => None,
                };
                let later =
                    bluevm_vmm::edit(&live.lease, &live.network, &live.shares, &live.discs, edit)?;
                if let Some(name) = name {
                    *handler.name.lock().unwrap() = name;
                    handler.news.notify_one();
                }
                Ok(later.unwrap_or_default().into_bytes())
            }
        };
        if let Err(e) = control::serve(id, handle).await {
            tracing::error!(error=%e,"control server failed");
            let _ = ipc.tx.send(Input::Force);
            return Err(e);
        }
        Ok(())
    });
    let worker = state.clone();
    let library = lib.clone();
    let thread = std::thread::spawn(move || -> Result<()> {
        struct Completion(Arc<Shared>);
        impl Drop for Completion {
            fn drop(&mut self) {
                self.0.done.store(true, Ordering::Release);
            }
        }
        let _completion = Completion(worker.clone());
        let result = (|| {
            let network = bluevm_vmm::NetworkSession::new(&library, &lease.vm)?;
            let audio = bluevm_vmm::AudioSession::new(
                &lease.vm,
                worker.muted.clone(),
                worker.microphone.clone(),
            );
            let shares = bluevm_vmm::ShareSession::new(&lease.vm)?;
            let clipboard = bluevm_vmm::ClipboardSession::new(
                &lease.vm,
                worker.clipboard_paused.clone(),
                worker.files.clone(),
                &worker.guest,
            );
            let live = live.get_or_init(|| Live {
                lease: Mutex::new(lease),
                network,
                shares,
                discs: bluevm_vmm::DiscSession::new(from_disc),
            });
            let pool = Pool::new();
            loop {
                let exit = bluevm_vmm::run(
                    &live.lease,
                    &live.network,
                    &audio,
                    &live.shares,
                    &live.discs,
                    &clipboard,
                    &rx,
                    &worker.display,
                    |width, height, changed, frame| {
                        worker.publish((width, height), changed, frame, &pool);
                    },
                    |update: CursorUpdate| {
                        let mut cur = worker.cursor.lock().unwrap();
                        cur.visible = update.visible;
                        cur.x = update.x;
                        cur.y = update.y;
                        if let Some(shape) = update.shape {
                            cur.generation = shape.generation;
                            cur.width = shape.width;
                            cur.height = shape.height;
                            cur.pixels = Some(Bytes::from(shape.rgba));
                        }
                        drop(cur);
                        worker.news.notify_one();
                    },
                    |started| worker.started(started),
                )?;
                worker.ready.store(false, Ordering::Release);
                let restart = worker.restart.swap(false, Ordering::AcqRel);
                if exit == Exit::Suspended {
                    let resume = live.lease.lock().unwrap().vm.resume_after_sign_in;
                    if resume && worker.signing_out.load(Ordering::SeqCst) {
                        signin::remember(id)?;
                    }
                    break;
                }
                if exit == Exit::Off && !restart {
                    break;
                }
                *worker.frame.lock().unwrap() = None;
                *worker.cursor.lock().unwrap() = CursorState::default();
                let (mut off, mut suspend) = (false, false);
                for event in rx.try_iter() {
                    off |= matches!(event, Input::Force);
                    suspend |= matches!(event, Input::Suspend);
                }
                worker.display.cancel_requests();
                if off {
                    break;
                }
                if suspend {
                    // The guest rebooted first. Suspend it as it starts again.
                    worker.tx.send(Input::Suspend)?;
                }
                tracing::info!("rebooting");
            }
            Ok::<(), anyhow::Error>(())
        })();
        let result = if server.is_finished() {
            runtime.block_on(server)?.and(result)
        } else {
            result
        };
        worker.guest.finish();
        // Close the control pipe before releasing the VM lease, even if
        // the console is still exiting when the next start arrives.
        drop(runtime);
        if let Err(ref e) = result {
            tracing::error!(error=?e,"guest stopped");
            let _ = fs::write(dir.join(ERROR), format!("{e:#}"));
        }
        result
    });
    while !state.ready.load(Ordering::Acquire) && !thread.is_finished() {
        std::thread::sleep(Duration::from_millis(50));
    }
    // The next VM can load its memory now.
    drop(turn);
    // Nobody has asked for the console after a sign-in.
    while background && !state.show.load(Ordering::Acquire) && !thread.is_finished() {
        std::thread::sleep(Duration::from_millis(100));
    }
    let console_result = if thread.is_finished() {
        Ok(())
    } else {
        console::run(state.clone()).context("open the VM console")
    };
    if let Err(e) = &console_result {
        tracing::error!(error=%e,"console failed");
        let _ = fs::write(lib.dir(id).join(ERROR), format!("{e:#}"));
        let _ = state.tx.send(Input::Force);
    }
    let result = thread
        .join()
        .map_err(|_| anyhow::anyhow!("vCPU thread panicked"))?;
    console_result.and(result)
}
fn main() -> std::process::ExitCode {
    if let Err(e) = run() {
        eprintln!("{e:#}");
        tracing::error!(error=?e,"runner failed");
        return std::process::ExitCode::FAILURE;
    }
    std::process::ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;

    impl Frame {
        /// A frame that has nothing in common with the ones before.
        pub(crate) fn sample(serial: u64, width: u32, height: u32, pixels: Bytes) -> Self {
            Self {
                width,
                height,
                pixels,
                serial,
                since: serial,
                changed: Rect::full(width, height),
            }
        }
    }

    impl Shared {
        /// A running VM with a GPU, audio and a clipboard.
        pub(crate) fn sample(tx: mpsc::Sender<Input>) -> Self {
            Self {
                name: Mutex::new("Debian".into()),
                desktop: None,
                windows: false,
                bsd: false,
                has_network: true,
                firmware: false,
                display_mode: DisplayMode::Gpu,
                resolution: Resolution::HdPlus,
                audio: AudioMode::On,
                muted: Arc::new(AtomicBool::new(false)),
                microphone: Some(Default::default()),
                clipboard: ClipboardMode::Bidirectional,
                clipboard_paused: Arc::new(AtomicBool::new(false)),
                typing: Arc::new(AtomicBool::new(false)),
                files: FileSession::new(ClipboardMode::Bidirectional, false),
                guest: GuestSession::new(false),
                refused: Default::default(),
                closed_job: 0.into(),
                display: DisplayState::default(),
                boot: 0.into(),
                frame: Mutex::new(None),
                frames: 0.into(),
                drawn: Default::default(),
                cursor: Mutex::new(CursorState::default()),
                news: Notify::new(),
                told: false.into(),
                show: false.into(),
                ready: true.into(),
                suspending: false.into(),
                signing_out: false.into(),
                done: false.into(),
                restart: false.into(),
                tx,
            }
        }
    }

    #[test]
    fn frames_know_what_the_console_still_needs() {
        let part = |x, y, width, height| Rect {
            x,
            y,
            width,
            height,
        };
        let shared = Shared::sample(mpsc::channel().0);
        let pool = Pool::new();
        let publish = |size: (u32, u32), changed, value: u8| {
            let mut pixels = vec![value; (size.0 * size.1 * 4) as usize];
            shared.publish(size, changed, &mut pixels, &pool);
            let frame = shared.frame.lock().unwrap().clone().unwrap();
            assert_eq!(frame.pixels[0], value);
            (frame.serial, frame.since, frame.changed)
        };
        let drawn = |serial| shared.drawn.store(serial, Ordering::Release);
        let (size, small) = ((20, 10), part(1, 2, 3, 4));
        // Nothing to build on, whatever the guest says.
        assert_eq!(publish(size, Some(small), 1), (1, 1, Rect::full(20, 10)));
        drawn(1);
        assert_eq!(publish(size, Some(small), 2), (2, 1, small));
        // The console has not drawn frame 2, so frame 3 has to include it.
        let other = part(10, 1, 2, 2);
        assert_eq!(publish(size, Some(other), 3), (3, 1, part(1, 1, 11, 5)));
        drawn(3);
        assert_eq!(publish(size, Some(other), 4), (4, 3, other));
        // Another size, and a restarted guest.
        assert_eq!(publish((5, 5), Some(small), 5), (5, 5, Rect::full(5, 5)));
        drawn(5);
        *shared.frame.lock().unwrap() = None;
        assert_eq!(publish((5, 5), Some(small), 6), (6, 6, Rect::full(5, 5)));

        // Without help from the guest, only the same picture is left out.
        drawn(6);
        assert_eq!(publish((5, 5), None, 6), (6, 6, Rect::full(5, 5)));
        assert_eq!(publish((5, 5), None, 7), (7, 7, Rect::full(5, 5)));
    }

    #[test]
    fn storage_goes_around() {
        let shared = Shared::sample(mpsc::channel().0);
        let pool = Pool::new();
        let mut pixels = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for value in 0..50 {
            pixels.resize(400, 0);
            pixels.fill(value);
            seen.insert(pixels.as_ptr());
            shared.publish((10, 10), None, &mut pixels, &pool);
        }
        assert!(seen.len() <= 4, "{} buffers", seen.len());
    }

    #[test]
    fn suspend_requests() {
        let (tx, rx) = mpsc::channel();
        let shared = Shared::sample(tx);
        shared.handle(Action::Suspend).unwrap();
        assert!(matches!(rx.try_recv(), Ok(Input::Suspend)));
        // Clients see a busy VM, and signing out does not suspend it twice.
        for action in [Action::Status, Action::Suspend, Action::Force] {
            let error = shared.handle(action).unwrap_err().to_string();
            assert!(error.contains("being suspended"), "{error}");
        }
        shared.suspend(true).unwrap();
        assert!(rx.try_recv().is_err());
        // The user wanted this one, so the VM stays suspended after sign-in.
        assert!(!shared.signing_out.load(Ordering::SeqCst));
        // The guest starts, but it is about to stop.
        shared.started(Started::New);
        assert!(shared.handle(Action::Status).is_err());
        // A snapshot that began before does not cancel the request.
        shared.started(Started::Snapshot);
        assert!(shared.suspending.load(Ordering::SeqCst));
        assert!(shared.handle(Action::Status).is_err());
        assert!(shared.snapshot("late".into()).is_err());
        // It has to continue.
        shared.started(Started::NotSuspended);
        assert!(shared.handle(Action::Status).is_ok());
    }

    #[test]
    fn snapshot_requests() {
        let (tx, rx) = mpsc::channel();
        let shared = Shared::sample(tx);
        let status = || shared.handle(Action::SnapshotStatus);
        assert!(status().unwrap().is_empty());
        shared.snapshot("one".into()).unwrap();
        assert!(matches!(rx.try_recv(), Ok(Input::Snapshot)));
        assert_eq!((status().unwrap(), shared.saving()), (vec![1], None));
        let error = shared.snapshot("two".into()).unwrap_err().to_string();
        assert!(error.contains("another snapshot"), "{error}");

        // The VM still counts as running while its memory is saved.
        *shared.display.snapshot.lock().unwrap() = LiveSnapshot::Saving(43);
        assert_eq!(status().unwrap(), [44]);
        assert_eq!(shared.saving().unwrap(), "Saving snapshot…  43%");
        assert!(shared.handle(Action::Status).is_ok());
        // Windows signs out. The snapshot is still completed and reported.
        shared.suspend(true).unwrap();
        assert!(shared.handle(Action::Status).is_err());
        assert_eq!(status().unwrap(), [44]);
        *shared.display.snapshot.lock().unwrap() = LiveSnapshot::Done;
        assert!(status().unwrap().is_empty());
        shared.started(Started::NotSuspended);

        shared.snapshot("two".into()).unwrap();
        shared.display.cancel_requests();
        let error = status().unwrap_err().to_string();
        assert!(error.contains("stopped or restarted"), "{error}");
        shared.snapshot("three".into()).unwrap();
    }

    #[test]
    fn preview_preserves_protocol_and_arbitrary_aspect() {
        for (w, h) in [
            (1280u32, 720u32),
            (1600, 900),
            (1920, 1080),
            (1360, 768),
            (1440, 900),
            (1024, 576),
            (800, 600),
            (720, 1280),
        ] {
            let mut data = vec![0u8; (w * h * 4) as usize];
            for px in data.as_chunks_mut::<4>().0.iter_mut() {
                *px = [10, 20, 30, 255];
            }
            let set = |data: &mut [u8], x: u32, y: u32, v: u8| {
                let i = ((y * w + x) * 4) as usize;
                data[i] = v;
                data[i + 1] = 200;
                data[i + 2] = 100;
                data[i + 3] = 255;
            };
            let scale = (PREVIEW_W as f32 / w as f32).min(PREVIEW_H as f32 / h as f32);
            let dst_w = ((w as f32 * scale).round() as usize).clamp(1, PREVIEW_W);
            let dst_h = ((h as f32 * scale).round() as usize).clamp(1, PREVIEW_H);
            let ox = (PREVIEW_W - dst_w) / 2;
            let oy = (PREVIEW_H - dst_h) / 2;
            let cx = dst_w / 2;
            let cy = dst_h / 2;
            let sx = (cx * w as usize / dst_w).min(w as usize - 1) as u32;
            let sy = (cy * h as usize / dst_h).min(h as usize - 1) as u32;
            set(&mut data, sx, sy, 2);
            let result = preview(&Frame::sample(1, w, h, data.into()));
            assert_eq!(result.len(), 320 * 180 * 4);
            assert_eq!(
                result[((oy + cy) * PREVIEW_W + (ox + cx)) * 4],
                2,
                "{w}x{h}"
            );
            // Non-16:9 frames get opaque black letterbox/pillarbox bars.
            if ox > 0 || oy > 0 {
                assert_eq!(&result[..4], &[0, 0, 0, 255], "{w}x{h}");
            } else if dst_w < PREVIEW_W {
                assert_eq!(
                    &result[(PREVIEW_W - 1) * 4..PREVIEW_W * 4],
                    &[0, 0, 0, 255],
                    "{w}x{h}"
                );
            }
        }
        // Empty/malformed frame returns opaque black without panicking.
        let empty = preview(&Frame::sample(1, 0, 0, Bytes::new()));
        assert_eq!(empty.len(), 320 * 180 * 4);
        assert_eq!(&empty[..4], &[0, 0, 0, 255]);
    }
}
