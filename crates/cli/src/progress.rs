use anyhow::Result;
use bluevm_core::Progress;
use std::{
    io::{self, Write},
    ops::ControlFlow,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

pub(super) type Report<'a> = &'a mut dyn FnMut(Progress) -> ControlFlow<()>;

/// Do long work with a line about its progress. Ctrl+C cancels it cleanly.
pub(super) async fn run<T: Send + 'static>(
    label: &'static str,
    json: bool,
    work: impl FnOnce(Report) -> Result<T> + Send + 'static,
) -> Result<T> {
    let mut interrupt = tokio::signal::windows::ctrl_c()?;
    let cancel = Arc::new(AtomicBool::new(false));
    let worker_cancel = cancel.clone();
    let mut worker = tokio::task::spawn_blocking(move || {
        let mut last = None;
        let result = work(&mut |p| {
            if worker_cancel.load(Ordering::Relaxed) {
                return ControlFlow::Break(());
            }
            let percent = p.processed * 100 / p.total.max(1);
            if !json && last != Some(percent) {
                last = Some(percent);
                let _ = write!(
                    io::stderr(),
                    "\r{label} {percent:3}%   {} / {} MiB",
                    p.processed >> 20,
                    p.total >> 20
                );
            }
            ControlFlow::Continue(())
        });
        if last.is_some() {
            let _ = writeln!(io::stderr());
        }
        result
    });
    tokio::select! {
        result = &mut worker => result?,
        _ = interrupt.recv() => {
            cancel.store(true, Ordering::Relaxed);
            worker.await?
        }
    }
}
