#![windows_subsystem = "windows"]
mod console;
mod session;
use anyhow::{Context, Result, bail, ensure};
use bluevm_core::{
    AudioMode, ClipboardMode, Desktop, DisplayMode, ERROR, Library, Resolution, Uuid,
    control::{self, Action},
};
use bluevm_vmm::{CursorUpdate, DisplayState, Exit, Input, Reclaim};
use bytes::Bytes;
use std::{
    fs::{self, File},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
    time::Duration,
};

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

const PREVIEW_W: usize = 320;
const PREVIEW_H: usize = 180;

#[derive(Clone)]
pub(crate) struct Frame {
    pub width: u32,
    pub height: u32,
    pub pixels: Bytes,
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

struct Shared {
    desktop: Option<Desktop>,
    display_mode: DisplayMode,
    resolution: Resolution,
    audio: AudioMode,
    muted: Arc<AtomicBool>,
    clipboard: ClipboardMode,
    clipboard_paused: Arc<AtomicBool>,
    display: DisplayState,
    boot: AtomicU64,
    frame: Mutex<Option<Frame>>,
    cursor: Mutex<CursorState>,
    show: AtomicBool,
    ready: AtomicBool,
    /// Set from the request until the VM has stopped or has to continue.
    suspending: AtomicBool,
    done: AtomicBool,
    restart: AtomicBool,
    tx: mpsc::Sender<Input>,
}
impl Shared {
    /// Also valid before the guest runs, which then suspends as it starts.
    fn suspend(&self) -> Result<()> {
        if !self.suspending.swap(true, Ordering::SeqCst) {
            self.ready.store(false, Ordering::SeqCst);
            self.tx.send(Input::Suspend)?;
        }
        Ok(())
    }

    /// The guest runs, but it is only ready if it does not stop again at once.
    fn set_ready(&self) {
        self.ready.store(true, Ordering::SeqCst);
        if self.suspending.load(Ordering::SeqCst) {
            self.ready.store(false, Ordering::SeqCst);
        }
    }

    fn handle(&self, action: Action) -> Result<Vec<u8>> {
        ensure!(
            !self.suspending.load(Ordering::Acquire),
            "the VM is being suspended"
        );
        ensure!(self.ready.load(Ordering::Acquire), "still booting");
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
            Action::Suspend => self.suspend()?,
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
                Reclaim::Failed(reason) => bail!("{reason}. {RECLAIM_HELP}"),
                Reclaim::Idle | Reclaim::Done => (),
            },
            Action::Preview => {
                let frame = self.frame.lock().unwrap().clone();
                return Ok(frame.map(|f| preview(&f)).unwrap_or_default());
            }
        }
        Ok(Vec::new())
    }
}

fn run() -> Result<()> {
    let arg = std::env::args().nth(1).context("missing VM id")?;
    if arg == "--doctor" {
        return bluevm_vmm::smoke_test();
    }
    let id: Uuid = arg.parse()?;
    let lib = Library::open()?;
    let mut lease = lib.acquire(id)?;
    let dir = lease.dir.clone();
    let name = lease.vm.name.clone();
    let _ = fs::remove_file(dir.join(ERROR));
    bluevm_core::log_to(Mutex::new(File::create(dir.join("runner.log"))?));
    let (tx, rx) = mpsc::channel();
    let state = Arc::new(Shared {
        desktop: lease.vm.desktop(),
        display_mode: lease.vm.display,
        resolution: lease.vm.resolution,
        audio: lease.vm.audio,
        muted: Arc::new(AtomicBool::new(false)),
        clipboard: lease.vm.clipboard,
        clipboard_paused: Arc::new(AtomicBool::new(false)),
        display: DisplayState {
            dpi: console::system_dpi().into(),
            ..Default::default()
        },
        boot: 0.into(),
        frame: Mutex::new(None),
        cursor: Mutex::new(CursorState::default()),
        show: false.into(),
        ready: false.into(),
        suspending: false.into(),
        done: false.into(),
        restart: false.into(),
        tx,
    });
    // The VM is still useful if it cannot be suspended at sign-out.
    let exit = || std::process::exit(0);
    if let Err(error) = session::listen(name.clone(), state.clone(), exit) {
        tracing::error!(%error, "cannot suspend the VM when Windows signs out");
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let ipc = state.clone();
    let server = runtime.spawn(async move {
        let handler = ipc.clone();
        if let Err(e) = control::serve(id, move |a| handler.handle(a)).await {
            tracing::error!(error=%e,"control server failed");
            let _ = ipc.tx.send(Input::Force);
            return Err(e);
        }
        Ok(())
    });
    let worker = state.clone();
    let thread = std::thread::spawn(move || -> Result<()> {
        struct Completion(Arc<Shared>);
        impl Drop for Completion {
            fn drop(&mut self) {
                self.0.done.store(true, Ordering::Release);
            }
        }
        let _completion = Completion(worker.clone());
        let result = (|| {
            let network = bluevm_vmm::NetworkSession::new(&lease.vm)?;
            let audio = bluevm_vmm::AudioSession::new(&lease.vm, worker.muted.clone());
            let shares = bluevm_vmm::ShareSession::new(&lease.vm)?;
            let clipboard =
                bluevm_vmm::ClipboardSession::new(&lease.vm, worker.clipboard_paused.clone());
            let (recycle, pool) = mpsc::sync_channel(3);
            loop {
                let mut started = false;
                let exit = bluevm_vmm::run(
                    &mut lease,
                    &network,
                    &audio,
                    &shares,
                    &clipboard,
                    &rx,
                    &worker.display,
                    |width, height, frame| {
                        let mut slot = worker.frame.lock().unwrap();
                        let unchanged = slot.as_ref().is_some_and(|prev| {
                            prev.width == width
                                && prev.height == height
                                && prev.pixels.as_ref() == frame.as_slice()
                        });
                        if !unchanged {
                            *slot = Some(Frame {
                                width,
                                height,
                                pixels: Bytes::from_owner(Pixels(
                                    std::mem::take(frame),
                                    recycle.clone(),
                                )),
                            });
                            *frame = pool.try_recv().unwrap_or_default();
                        }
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
                    },
                    || {
                        if std::mem::replace(&mut started, true) {
                            // The VM could not be suspended, so it continues.
                            worker.suspending.store(false, Ordering::SeqCst);
                        } else {
                            worker.boot.fetch_add(1, Ordering::Release);
                        }
                        worker.set_ready();
                    },
                )?;
                worker.ready.store(false, Ordering::Release);
                let restart = worker.restart.swap(false, Ordering::AcqRel);
                if exit == Exit::Suspended || (exit == Exit::Off && !restart) {
                    break;
                }
                *worker.frame.lock().unwrap() = None;
                *worker.cursor.lock().unwrap() = CursorState::default();
                let (mut off, mut suspend) = (false, false);
                for event in rx.try_iter() {
                    off |= matches!(event, Input::Force);
                    suspend |= matches!(event, Input::Suspend);
                }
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
    let console_result = if thread.is_finished() {
        Ok(())
    } else {
        console::run(name, state.clone()).context("open the VM console")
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

    impl Shared {
        /// A running VM with a GPU, audio and a clipboard.
        pub(crate) fn sample(tx: mpsc::Sender<Input>) -> Self {
            Self {
                desktop: None,
                display_mode: DisplayMode::Gpu,
                resolution: Resolution::HdPlus,
                audio: AudioMode::On,
                muted: Arc::new(AtomicBool::new(false)),
                clipboard: ClipboardMode::Bidirectional,
                clipboard_paused: Arc::new(AtomicBool::new(false)),
                display: DisplayState::default(),
                boot: 0.into(),
                frame: Mutex::new(None),
                cursor: Mutex::new(CursorState::default()),
                show: false.into(),
                ready: true.into(),
                suspending: false.into(),
                done: false.into(),
                restart: false.into(),
                tx,
            }
        }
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
        shared.suspend().unwrap();
        assert!(rx.try_recv().is_err());
        // The guest starts, but it is about to stop.
        shared.set_ready();
        assert!(shared.handle(Action::Status).is_err());
        // It has to continue.
        shared.suspending.store(false, Ordering::SeqCst);
        shared.set_ready();
        assert!(shared.handle(Action::Status).is_ok());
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
            let result = preview(&Frame {
                width: w,
                height: h,
                pixels: Bytes::from(data),
            });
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
        let empty = preview(&Frame {
            width: 0,
            height: 0,
            pixels: Bytes::new(),
        });
        assert_eq!(empty.len(), 320 * 180 * 4);
        assert_eq!(&empty[..4], &[0, 0, 0, 255]);
    }
}
