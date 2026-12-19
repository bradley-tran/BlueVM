#![windows_subsystem = "windows"]
mod console;
use anyhow::{Context, Result, ensure};
use bluevm_core::{
    AudioMode, ERROR, Library, Resolution, Uuid,
    control::{self, Action},
};
use bluevm_vmm::{DisplayState, Exit, Input};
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

fn preview(mode: Resolution, frame: &[u8]) -> Vec<u8> {
    let (w, h) = mode.dimensions();
    let mut pixels = Vec::with_capacity(320 * 180 * 4);
    for row in frame.chunks_exact(w * 4).step_by(h / 180) {
        for pixel in row.as_chunks::<4>().0.iter().step_by(w / 320) {
            pixels.extend_from_slice(pixel);
        }
    }
    pixels
}

struct Shared {
    resolution: Resolution,
    audio: AudioMode,
    muted: Arc<AtomicBool>,
    display: DisplayState,
    boot: AtomicU64,
    frame: Mutex<Option<Bytes>>,
    show: AtomicBool,
    ready: AtomicBool,
    done: AtomicBool,
    restart: AtomicBool,
    tx: mpsc::Sender<Input>,
}
impl Shared {
    fn handle(&self, action: Action) -> Result<Vec<u8>> {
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
            Action::Preview => {
                let frame = self.frame.lock().unwrap().clone();
                return Ok(frame
                    .map(|f| preview(self.resolution, &f))
                    .unwrap_or_default());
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
        resolution: lease.vm.resolution,
        audio: lease.vm.audio,
        muted: Arc::new(AtomicBool::new(false)),
        display: DisplayState::default(),
        boot: 0.into(),
        frame: Mutex::new(None),
        show: false.into(),
        ready: false.into(),
        done: false.into(),
        restart: false.into(),
        tx,
    });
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
            let (recycle, pool) = mpsc::sync_channel(3);
            loop {
                let exit = bluevm_vmm::run(
                    &mut lease,
                    &network,
                    &audio,
                    &shares,
                    &rx,
                    &worker.display,
                    |frame| {
                        let mut slot = worker.frame.lock().unwrap();
                        if slot.as_deref() != Some(frame.as_slice()) {
                            *slot = Some(Bytes::from_owner(Pixels(
                                std::mem::take(frame),
                                recycle.clone(),
                            )));
                            *frame = pool.try_recv().unwrap_or_default();
                        }
                    },
                    || {
                        worker.boot.fetch_add(1, Ordering::Release);
                        worker.ready.store(true, Ordering::Release);
                    },
                )?;
                worker.ready.store(false, Ordering::Release);
                let restart = worker.restart.swap(false, Ordering::AcqRel);
                if exit == Exit::Off && !restart {
                    break;
                }
                *worker.frame.lock().unwrap() = None;
                if rx.try_iter().any(|event| matches!(event, Input::Force)) {
                    break;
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
    #[test]
    fn preview_preserves_protocol() {
        for mode in Resolution::ALL {
            let (w, h) = mode.dimensions();
            let mut data = vec![0; w * h * 4];
            let set = |data: &mut [u8], x, y, v| data[(y * w + x) * 4] = v;
            set(&mut data, 0, 0, 1);
            set(&mut data, w / 2, h / 2, 2);
            set(&mut data, w - w / 320, h - h / 180, 3);
            let result = preview(mode, &data);
            assert_eq!(result.len(), 320 * 180 * 4);
            assert_eq!(
                (
                    result[0],
                    result[(90 * 320 + 160) * 4],
                    result[result.len() - 4]
                ),
                (1, 2, 3)
            );
        }
    }
}
