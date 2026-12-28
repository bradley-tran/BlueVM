use crate::progress;
use anyhow::Result;
use bluevm_core::{
    AudioMode, CLONE_WARNING, ClipboardMode, CloneOptions, DisplayMode, Join, Library, MAX_CPUS,
    NetworkMode, Resolution, Vm,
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
    /// Override whether the guest can record from the microphone.
    #[arg(long, value_name = "on|off", value_parser = super::on_or_off)]
    microphone: Option<bool>,
    /// Override shared clipboard access.
    #[arg(long, value_name = "bidirectional|host-to-guest|guest-to-host|off")]
    clipboard: Option<ClipboardMode>,
    /// Override the network adapter mode.
    #[arg(long, value_name = "nat|private|off")]
    network: Option<NetworkMode>,
    /// Put the new VM in another network than the source.
    #[arg(long, value_name = "NETWORK")]
    join: Option<String>,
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
        microphone: args.microphone,
        clipboard: args.clipboard,
        network: args.network,
        join: args.join.map_or(Join::Keep, Join::Network),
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
    let lib = lib.clone();
    progress::run("Cloning", json, move |report| {
        lib.clone_vm(source.id, options, report)
    })
    .await
}
