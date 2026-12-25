use anyhow::Result;
use bluevm_core::{
    AudioMode, CLONE_WARNING, ClipboardMode, CloneOptions, DisplayMode, Library, MAX_CPUS,
    NetworkMode, Resolution, Vm,
};
use std::{
    io::{self, Write},
    ops::ControlFlow,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

#[derive(clap::Args)]
#[command(after_help = CLONE_WARNING)]
pub(super) struct Args {
    /// Source VM name or UUID.
    source: String,
    /// Unique name for the new VM.
    name: String,
    /// Copy this snapshot name or UUID. Defaults to the current disk.
    #[arg(long)]
    snapshot: Option<String>,
    /// Override the source's virtual CPU count.
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..=i64::from(MAX_CPUS)))]
    cpus: Option<u32>,
    /// Override memory in MiB.
    #[arg(long, value_parser = clap::value_parser!(u32).range(2048..=16384))]
    memory: Option<u32>,
    /// Override the display adapter.
    #[arg(long, value_name = "gpu|framebuffer")]
    display: Option<DisplayMode>,
    /// Override the initial guest resolution.
    #[arg(long, value_name = "1280x720|1600x900|1920x1080")]
    resolution: Option<Resolution>,
    /// Override audio playback.
    #[arg(long, value_name = "on|off")]
    audio: Option<AudioMode>,
    /// Override shared clipboard access.
    #[arg(long, value_name = "bidirectional|host-to-guest|guest-to-host|off")]
    clipboard: Option<ClipboardMode>,
    /// Override the network adapter mode.
    #[arg(long, value_name = "nat|off")]
    network: Option<NetworkMode>,
}

pub(super) async fn execute(lib: &Library, args: Args, json: bool) -> Result<Vm> {
    let source = lib.find(&args.source)?;
    let options = CloneOptions {
        name: args.name,
        snapshot: args
            .snapshot
            .as_deref()
            .map(|s| source.snapshot(s).map(|s| s.id))
            .transpose()?,
        cpus: args.cpus,
        memory_mib: args.memory,
        display: args.display,
        resolution: args.resolution,
        audio: args.audio,
        clipboard: args.clipboard,
        network: args.network,
    };
    let warning = source.clone_warning();
    if json {
        eprintln!("{}", serde_json::json!({"warning": warning}));
    } else {
        eprintln!(
            "{warning} Allow up to {} GiB free. Press Ctrl+C to cancel.",
            source.disk_gib
        );
    }
    let mut interrupt = tokio::signal::windows::ctrl_c()?;
    let cancel = Arc::new(AtomicBool::new(false));
    let worker_cancel = cancel.clone();
    let lib = lib.clone();
    let mut worker = tokio::task::spawn_blocking(move || {
        let mut last = None;
        let result = lib.clone_vm(source.id, options, |p| {
            if worker_cancel.load(Ordering::Relaxed) {
                return ControlFlow::Break(());
            }
            let percent = p.processed * 100 / p.total;
            if !json && last != Some(percent) {
                last = Some(percent);
                let _ = write!(
                    io::stderr(),
                    "\rCloning {percent:3}%   {} / {} MiB",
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
