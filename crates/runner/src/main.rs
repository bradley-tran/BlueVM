#![windows_subsystem = "windows"]
mod console;
use anyhow::{Context, Result, ensure};
use bluevm_core::{
    ERROR, Library, Uuid,
    control::{self, Action},
};
use bluevm_vmm::{Exit, Input, WIDTH};
use std::{
    fs::{self, File},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::Duration,
};

struct Shared {
    frame: Mutex<Option<Arc<Vec<u8>>>>,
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
                let mut pixels = Vec::with_capacity(320 * 180 * 4);
                if let Some(frame) = self.frame.lock().unwrap().as_ref() {
                    for row in frame.as_chunks::<{ WIDTH * 4 }>().0.iter().step_by(4) {
                        for pixel in row.as_chunks::<4>().0.iter().step_by(4) {
                            pixels.extend_from_slice(pixel)
                        }
                    }
                }
                return Ok(pixels);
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
            loop {
                let exit = bluevm_vmm::run(
                    &mut lease,
                    &network,
                    &rx,
                    |frame| {
                        // Keep one latest frame. A static desktop should not
                        // trigger a fresh texture upload on every UI tick.
                        let mut slot = worker.frame.lock().unwrap();
                        if slot.as_deref() != Some(&frame) {
                            *slot = Some(Arc::new(frame));
                        }
                    },
                    || worker.ready.store(true, Ordering::Release),
                )?;
                worker.ready.store(false, Ordering::Release);
                let restart = worker.restart.swap(false, Ordering::AcqRel);
                if exit == Exit::Off && !restart {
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
