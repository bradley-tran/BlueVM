use anyhow::{Result, ensure};
use bluevm_core::{
    AudioMode, Changes, ClipboardMode, DEFAULT_CPUS, DISCARD_WARNING, Detected, DisplayMode, ERROR,
    Edit, Firmware, Forward, GUEST_SHARE_ROOT, INSTALLERS, Join, Joined, Library, MAX_CPUS, Member,
    Network, NetworkMode, Resolution, Resources, Security, SharedFolder, TPM_OFF_WARNING, Vm,
    control::{self, Action, Applied},
    cpu_warning, detect_iso, size_label, windows,
};
use clap::{ArgAction, Parser, Subcommand};
use serde_json::json;
use std::{
    io::{self, Write},
    path::PathBuf,
};
mod cloning;
mod copy;
mod disc;
mod exec;
mod forward;
mod password;
mod progress;
mod share;
mod snapshot;
mod transfer;

#[derive(Parser)]
#[command(version, about = "Manage local BlueVM machines on Windows")]
struct Args {
    /// Print machine-readable output.
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: Command,
}
#[derive(Subcommand)]
enum Command {
    /// Check WHP by executing a small test guest.
    Doctor,
    /// Take and restore snapshots, also while the VM runs.
    #[command(subcommand)]
    Snapshot(snapshot::Command),
    /// Copy a stopped installation or snapshot to an independent VM.
    Clone(cloning::Args),
    /// Write a VM with its snapshots and TPM to one file, as a backup or for another PC.
    Export(transfer::Export),
    /// Create a VM from an exported file, or check the file.
    Import(transfer::Import),
    /// Change the ISO in the DVD drive of an installed VM.
    #[command(subcommand)]
    Disc(disc::Command),
    /// Manage host–guest shared folders (mounted at /mnt/shared in Linux guests).
    #[command(subcommand)]
    Share(share::Command),
    /// Manage port forwards from this PC or the LAN to the guest.
    #[command(subcommand)]
    Forward(forward::Command),
    /// List supported installation images, download links and checksums.
    Images,
    /// Check an installation ISO and provision an empty VM.
    Create {
        name: String,
        #[arg(long)]
        iso: PathBuf,
        /// ISO with the drivers for a Windows guest. `images` has its download link.
        #[arg(long, value_name = "ISO")]
        drivers: Option<PathBuf>,
        /// Use a Windows or Linux ISO that BlueVM cannot verify.
        #[arg(long)]
        allow_unverified: bool,
        /// Start Linux directly, or let UEFI or legacy BIOS firmware start what the disk has. Cannot change later. [default: uefi for Windows 8+, bios for Windows 7, direct for other guests]
        #[arg(long, value_name = "direct|uefi|bios")]
        firmware: Option<Firmware>,
        /// Give the VM a TPM, which can keep the key of an encrypted disk. Needs UEFI firmware. [default: on for Windows, off for other guests]
        #[arg(long, value_name = "on|off", value_parser = on_or_off)]
        tpm: Option<bool>,
        /// Only start systems that Microsoft has signed. Needs UEFI firmware. [default: on for Windows, off for other guests]
        #[arg(long, value_name = "on|off", value_parser = on_or_off)]
        secure_boot: Option<bool>,
        /// Use legacy PCI-IDE (PIIX3) drives instead of VirtIO (BIOS only). [default: on for ReactOS, off otherwise]
        #[arg(long, value_name = "on|off", value_parser = on_or_off)]
        ide: Option<bool>,
        /// Number of virtual CPUs (1–8). [default: 4 for Windows, 2 for other guests]
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..=i64::from(MAX_CPUS)))]
        cpus: Option<u32>,
        /// RAM in MiB. [default: 6144 for Windows and Ubuntu, 4096 for other guests]
        #[arg(long)]
        memory: Option<u32>,
        /// Virtual display adapter (gpu or framebuffer). [default: framebuffer for Windows 7, gpu for other guests]
        #[arg(long, value_name = "gpu|framebuffer")]
        display: Option<DisplayMode>,
        /// Initial guest desktop resolution (1280x720, 1600x900 or 1920x1080).
        #[arg(long, default_value_t = Resolution::default())]
        resolution: Resolution,
        /// Enable or disable virtual audio playback.
        #[arg(long, default_value = "on", value_name = "on|off")]
        audio: AudioMode,
        /// Let the guest record from the default microphone of Windows. Needs audio.
        #[arg(long, default_value = "off", value_name = "on|off", value_parser = on_or_off, action = ArgAction::Set)]
        microphone: bool,
        /// Shared clipboard mode between Windows and the guest.
        #[arg(
            long,
            default_value = "bidirectional",
            value_name = "bidirectional|host-to-guest|guest-to-host|off"
        )]
        clipboard: ClipboardMode,
        /// Sparse disk capacity in GiB. [default: 64 for Windows, 32 for other guests]
        #[arg(long)]
        disk: Option<u32>,
        /// Share the connection of this PC, reach only the VMs of its own network, or leave the VM offline.
        #[arg(long, default_value = "nat", value_name = "nat|private|off")]
        network: NetworkMode,
        /// Put the VM in the network with this name, where VMs reach each other.
        #[arg(long, value_name = "NETWORK")]
        join: Option<String>,
        /// Forward a port of this PC, or with lan: also for other devices. TCP unless it ends in /udp. Repeat for more ports.
        #[arg(long, value_name = "[lan:]HOST:GUEST[/udp]")]
        forward: Vec<Forward>,
        /// Share a Windows directory read-only at /mnt/shared/<NAME>. Repeat for more folders.
        #[arg(long, value_name = "NAME=PATH")]
        share: Vec<String>,
        /// Share a Windows directory read-write at /mnt/shared/<NAME>. Repeat for more folders.
        #[arg(long = "share-rw", value_name = "NAME=PATH")]
        share_rw: Vec<String>,
    },
    /// Change the hardware of a stopped VM, or whether it resumes after sign-in.
    Set {
        name: String,
        /// Number of virtual CPUs (1–8).
        #[arg(long, required_unless_present_any = ["memory", "display", "resolution", "audio", "microphone", "clipboard", "disk", "tpm", "secure_boot", "resume_after_sign_in"], value_parser = clap::value_parser!(u32).range(1..=i64::from(MAX_CPUS)))]
        cpus: Option<u32>,
        /// RAM in MiB.
        #[arg(long)]
        memory: Option<u32>,
        /// Virtual display adapter (gpu or framebuffer).
        #[arg(long, value_name = "gpu|framebuffer")]
        display: Option<DisplayMode>,
        /// Guest desktop resolution (1280x720, 1600x900 or 1920x1080).
        #[arg(long)]
        resolution: Option<Resolution>,
        /// Enable or disable virtual audio playback.
        #[arg(long, value_name = "on|off")]
        audio: Option<AudioMode>,
        /// Let the guest record from the default microphone of Windows. Needs audio.
        #[arg(long, value_name = "on|off", value_parser = on_or_off)]
        microphone: Option<bool>,
        /// Shared clipboard mode between Windows and the guest.
        #[arg(long, value_name = "bidirectional|host-to-guest|guest-to-host|off")]
        clipboard: Option<ClipboardMode>,
        /// Larger disk capacity in GiB. The guest uses it from its next start. A disk cannot shrink.
        #[arg(long)]
        disk: Option<u32>,
        /// Give the VM an empty TPM, or remove it with the keys in it. Needs UEFI firmware.
        #[arg(long, value_name = "on|off", value_parser = on_or_off)]
        tpm: Option<bool>,
        /// Only start systems that Microsoft has signed. Needs UEFI firmware.
        #[arg(long, value_name = "on|off", value_parser = on_or_off)]
        secure_boot: Option<bool>,
        /// Resume the VM when you sign in, if it was suspended because you signed out or Windows restarted. Also works while the VM runs.
        #[arg(long, value_name = "on|off", value_parser = on_or_off)]
        resume_after_sign_in: Option<bool>,
        /// Remove the TPM without asking.
        #[arg(long, short)]
        yes: bool,
    },
    /// Give a VM another name. Also works while it runs.
    Rename { name: String, new_name: String },
    /// Change a VM's network. What you leave out stays as it is.
    /// While the VM runs, only its forwards can change.
    Network {
        name: String,
        /// Share the connection of this PC, reach only the VMs of its own network, or nothing.
        #[arg(value_name = "nat|private|off")]
        mode: NetworkMode,
        /// Put the VM in the network with this name, where VMs reach each other.
        #[arg(long, value_name = "NETWORK")]
        join: Option<String>,
        /// Take the VM out of its network.
        #[arg(long, conflicts_with = "join")]
        leave: bool,
        /// Replace all port forwards. With lan: in front, other devices can use a port too. TCP unless it ends in /udp. Repeat for more ports.
        #[arg(long, value_name = "[lan:]HOST:GUEST[/udp]")]
        forward: Vec<Forward>,
        /// Remove all port forwards.
        #[arg(long, conflicts_with = "forward")]
        clear_forwards: bool,
    },
    /// List all VMs with their state and resources.
    List,
    /// Show the settings, files and network of a VM.
    Info { name: String },
    /// Start a VM, or resume it if it is suspended.
    Start {
        name: String,
        /// Start from the disc in the DVD drive this once.
        #[arg(long)]
        from_disc: bool,
    },
    /// Save a running VM's memory to disk and stop it. `start` resumes it.
    Suspend { name: String },
    /// Copy files into or out of a running guest
    ///
    /// bluevm copy Debian report.pdf photo.jpg
    /// puts files on the guest's desktop or into its downloads. The guest needs
    /// the agent that also shares the clipboard, and the VM a clipboard setting
    /// that allows Windows to guest.
    ///
    /// bluevm copy Debian:/home/me/report.pdf .
    /// gets files and folders into an existing folder on this PC. The guest needs
    /// the package qemu-guest-agent, which Windows guests have already.
    #[command(verbatim_doc_comment)]
    Copy {
        /// The VM, or <VM>:<PATH> to copy out of the guest.
        #[arg(value_name = "VM[:PATH]")]
        name: String,
        /// The files, or the folder on this PC as the last one.
        #[arg(required = true)]
        files: Vec<PathBuf>,
    },
    /// Run a command in a running guest as root or SYSTEM, and return its exit code.
    ///
    /// The output arrives when the command has ended, up to 16 MiB, or about
    /// 380 KB from a Windows guest. BlueVM returns 255 if it cannot run the command.
    /// The guest needs the package qemu-guest-agent, which Windows guests have
    /// already.
    Exec {
        name: String,
        /// The command and its arguments. A shell only takes part if you name it,
        /// as in: sh -c "df -h | tail -1"
        #[arg(last = true, required = true)]
        command: Vec<String>,
    },
    /// Free the space on Windows that a running guest does not use anymore.
    Reclaim {
        name: String,
        /// Return memory instead of disk space. The guest drops cached files.
        #[arg(long)]
        memory: bool,
    },
    /// Give up a suspended VM's saved memory, so that it boots normally.
    Discard {
        name: String,
        #[arg(long, short)]
        yes: bool,
    },
    /// Show the running VM's graphical console.
    Console { name: String },
    /// Request ACPI shutdown. Force can cause guest data loss.
    Stop {
        name: String,
        #[arg(long)]
        force: bool,
    },
    /// Request ACPI shutdown followed by a fresh boot.
    Restart { name: String },
    /// Remove the VM and its disk permanently.
    Delete {
        name: String,
        #[arg(long, short)]
        yes: bool,
    },
}
fn on_or_off(value: &str) -> Result<bool, &'static str> {
    match value {
        "on" => Ok(true),
        "off" => Ok(false),
        _ => Err("expected on or off"),
    }
}
/// The place of a VM in its network, and the other VMs there.
fn members(lib: &Library, vm: &Vm) -> Option<(Member, Vec<Member>)> {
    let members = lib.members(&vm.network.active()?.name).ok()?;
    let (own, others): (Vec<_>, _) = members.into_iter().partition(|m| m.id == vm.id);
    Some((own.into_iter().next()?, others))
}
async fn details(lib: &Library, vm: &Vm) -> serde_json::Value {
    let dir = lib.dir(vm.id);
    let mut item = json!(vm);
    let state = control::state(lib, vm.id).await;
    item["state"] = json!(state.label());
    let memory = match state {
        // Older runners do not know this.
        control::State::Running => control::memory(vm.id).await.ok(),
        _ => None,
    };
    item["memory_used_bytes"] = json!(memory.map(|memory| memory.used));
    item["firmware"] = json!(vm.firmware());
    item["tpm"] = json!(vm.security().tpm);
    item["secure_boot"] = json!(vm.security().secure_boot);
    item["snapshot_count"] = json!(vm.snapshots().len());
    item["layer_depth"] = json!(vm.depth());
    item["directory"] = json!(dir);
    item["disk_used_bytes"] = json!(lib.disk_usage(vm.id).ok());
    if let Some((own, others)) = members(lib, vm) {
        item["guest_hostname"] = json!(own.hostname());
        item["network_members"] = json!(others);
    }
    item["last_error"] = json!(std::fs::read_to_string(dir.join(ERROR)).ok());
    item
}
fn warn_resources(vm: &Vm, json: bool) {
    for warning in [
        cpu_warning(vm.cpus),
        vm.resource_warning().map(str::to_owned),
        vm.image_warning().map(str::to_owned),
    ]
    .into_iter()
    .flatten()
    {
        warn(&warning, json);
    }
}
fn warn(warning: &str, json: bool) {
    if json {
        eprintln!("{}", json!({"warning":warning}));
    } else {
        eprintln!("Warning: {warning}");
    }
}
/// Say when a change takes effect. Returns whether the guest already sees it.
fn report(applied: &Applied, json: bool) -> bool {
    match applied {
        Applied::Later(text) if json => eprintln!("{}", json!({"warning":text})),
        _ if json => (),
        Applied::Stopped => println!("The change applies from the next start."),
        Applied::Live => println!("The change is active now."),
        Applied::Later(text) => println!("{text}"),
    }
    *applied == Applied::Live
}
async fn show(lib: &Library, vm: &Vm, json: bool) {
    warn_resources(vm, json);
    let item = details(lib, vm).await;
    if json {
        println!("{item}");
        return;
    }
    println!(
        "{}  [{}]  {}\n{} vCPU{}   {} MiB   {} GiB\n{}\nInstaller  {}",
        vm.name,
        item["state"].as_str().unwrap(),
        vm.id,
        vm.cpus,
        if vm.cpus == 1 { "" } else { "s" },
        vm.memory_mib,
        vm.disk_gib,
        lib.dir(vm.id).display(),
        vm.iso.display()
    );
    if let Some(windows) = vm.windows.as_ref().filter(|w| !w.ready) {
        println!("Drivers    {}", windows.drivers.display());
    }
    println!("Guest      {}", vm.guest_name());
    if let Some(custom) = &vm.custom_iso {
        println!("SHA-256    {}  (unverified)", custom.sha256);
    }
    if let Some(used) = item["memory_used_bytes"].as_u64() {
        let used = size_label(used);
        println!("Memory     {} MiB  ({used} used on Windows)", vm.memory_mib);
    }
    if let Ok(used) = lib.disk_usage(vm.id) {
        let used = size_label(used);
        println!("Disk       {} GiB  ({used} used on Windows)", vm.disk_gib);
    }
    if let Some(disc) = &vm.disc {
        println!("DVD drive  {}", disc.display());
    }
    println!(
        "Firmware   {}{}",
        vm.firmware(),
        if vm.ide { " (IDE)" } else { "" }
    );
    if vm.firmware() == Firmware::Uefi {
        let label = |on| if on { "On" } else { "Off" };
        let Security { tpm, secure_boot } = vm.security();
        println!("TPM        {}", label(tpm));
        println!("SecureBoot {}", label(secure_boot));
    }
    println!("Display    {}  ({})", vm.resolution, vm.display);
    println!("Audio      {}", vm.audio);
    if vm.has_microphone() {
        println!("Microphone On");
    }
    println!("Clipboard  {}", vm.clipboard);
    if vm.resume_after_sign_in {
        println!("Sign-in    Resumes the VM");
    }
    println!(
        "Snapshots  {} saved   (layer depth {})",
        vm.snapshots().len(),
        vm.depth()
    );
    match &vm.network.joined {
        Some(joined) => println!("Network    {}, in {}", vm.network.mode, joined.name),
        None => println!("Network    {}", vm.network.mode),
    }
    if let Some((own, others)) = members(lib, vm) {
        println!("Address    {:<11}  {}", own.address, own.hostname());
        for other in &others {
            let name = other.hostname();
            println!("Reaches    {:<11}  {name}  ({})", other.address, other.name);
        }
    }
    for rule in &vm.network.forwards {
        let status = if vm.network.mode == NetworkMode::Off {
            " (disabled)"
        } else {
            ""
        };
        println!("Forward    {rule}{status}");
    }
    if vm.shares.is_empty() {
        println!("Shares     None");
    } else {
        println!(
            "Shares     {} configured  ({})",
            vm.shares.len(),
            match vm.windows {
                Some(_) => "needs WinFsp in the guest",
                None => GUEST_SHARE_ROOT,
            }
        );
        for share in &vm.shares {
            println!("Share      {}", share::line(vm, share));
        }
    }
    if let Some(saved) = &vm.suspended {
        let unencrypted = saved.is_unencrypted(&lib.dir(vm.id)).unwrap_or(false);
        println!(
            "Suspended  {}   ({} MiB saved{})",
            saved.created_utc,
            saved.bytes >> 20,
            if unencrypted { ", not encrypted" } else { "" }
        );
    }
    if let Some(e) = item["last_error"].as_str() {
        println!("Last error  {e}")
    }
}
fn confirm(name: &str, canceled: &'static str) -> Result<()> {
    io::stderr().flush()?;
    let mut input = String::new();
    io::stdin().read_line(&mut input)?;
    ensure!(input.trim() == name, canceled);
    Ok(())
}
/// Returns the exit code.
async fn execute(args: Args) -> Result<i32> {
    let json = args.json;
    if matches!(args.command, Command::Doctor) {
        let missing = control::doctor()?;
        if json {
            let windows = missing.is_none();
            println!(
                "{}",
                json!({"whp":true,"guest_serial":true,"windows_guests":windows})
            )
        } else {
            println!("Windows Hypervisor Platform ready. Serial guest test passed.");
            println!(
                "{}",
                missing.as_deref().unwrap_or("Windows guests can run.")
            );
        }
        return Ok(0);
    }
    if matches!(args.command, Command::Images) {
        if json {
            let images: Vec<_> = INSTALLERS.iter().chain([&windows::DRIVERS]).collect();
            println!("{}", json!(images));
        } else {
            for i in INSTALLERS.iter().chain([&windows::DRIVERS]) {
                println!(
                    "{}\n  {} ({} bytes)\n  SHA-256  {}\n  {}",
                    i.name, i.filename, i.size_bytes, i.sha256, i.download_url
                );
            }
            println!(
                "Windows 11\n  Download the x64 ISO from Microsoft, and the drivers above.\n  {}",
                windows::DOWNLOAD_PAGE
            );
        }
        return Ok(0);
    }
    let lib = Library::open()?;
    match args.command {
        Command::Doctor | Command::Images => unreachable!(),
        Command::Snapshot(command) => snapshot::execute(&lib, command, json).await?,
        Command::Clone(args) => {
            let vm = cloning::execute(&lib, args, json).await?;
            show(&lib, &vm, json).await
        }
        Command::Export(args) => transfer::export(&lib, args, json).await?,
        Command::Import(args) => {
            if let Some(vm) = transfer::import(&lib, args, json).await? {
                show(&lib, &vm, json).await
            }
        }
        Command::Disc(command) => disc::execute(&lib, command, json).await?,
        Command::Share(command) => share::execute(&lib, command, json).await?,
        Command::Forward(command) => forward::execute(&lib, command, json).await?,
        Command::Create {
            name,
            iso,
            drivers,
            allow_unverified,
            firmware,
            tpm,
            secure_boot,
            ide,
            cpus,
            memory,
            display,
            resolution,
            audio,
            microphone,
            clipboard,
            disk,
            network,
            join,
            forward,
            share,
            share_rw,
        } => {
            let mut shares = Vec::with_capacity(share.len() + share_rw.len());
            for spec in share {
                shares.push(SharedFolder::parse_spec(&spec, true)?);
            }
            for spec in share_rw {
                shares.push(SharedFolder::parse_spec(&spec, false)?);
            }
            // `create` reports what is wrong with a file.
            let detected = detect_iso(&iso).ok();
            let windows_media = detected.as_ref().and_then(|image| image.windows.as_ref());
            let is_windows = windows_media.is_some();
            let (default_firmware, default_cpus, default_disk) = match detected.as_ref() {
                Some(image) if image.windows.is_some() => (
                    image.firmware(),
                    windows::DEFAULT_CPUS,
                    windows::DEFAULT_DISK_GIB,
                ),
                Some(image) => (image.firmware(), DEFAULT_CPUS, 32),
                None => (Firmware::Direct, DEFAULT_CPUS, 32),
            };
            let firmware = firmware.unwrap_or(default_firmware);
            let ide = ide
                .unwrap_or(firmware == Firmware::Bios && detected.as_ref().is_some_and(|d| d.ide));
            let display = display.unwrap_or_else(|| {
                detected
                    .as_ref()
                    .map_or_else(DisplayMode::default, Detected::display)
            });
            let suggested = Security::suggested(is_windows && firmware == Firmware::Uefi);
            let security = Security {
                tpm: tpm.unwrap_or(suggested.tpm),
                secure_boot: secure_boot.unwrap_or(suggested.secure_boot),
            };
            for note in firmware.notes(security, windows_media) {
                warn(note, json);
            }
            let vm = lib.create(
                name,
                iso,
                drivers,
                allow_unverified,
                firmware,
                tpm,
                secure_boot,
                ide,
                Resources {
                    cpus: cpus.unwrap_or(default_cpus),
                    memory_mib: memory,
                    display,
                    resolution,
                    audio,
                    microphone,
                    clipboard,
                },
                disk.unwrap_or(default_disk),
                Network {
                    mode: network,
                    forwards: forward,
                    joined: join.map(Joined::new),
                },
                shares,
            )?;
            show(&lib, &vm, json).await
        }
        Command::Set {
            name,
            cpus,
            memory,
            display,
            resolution,
            audio,
            microphone,
            clipboard,
            disk,
            tpm,
            secure_boot,
            resume_after_sign_in,
            yes,
        } => {
            let mut vm = lib.find(&name)?;
            let old = vm.security();
            if old.tpm && tpm == Some(false) && !yes {
                ensure!(!json, "supply --yes to remove the TPM with --json");
                eprint!(
                    "Remove the TPM of {}? {TPM_OFF_WARNING} Type the name to confirm: ",
                    vm.name
                );
                confirm(&vm.name, "the TPM was kept")?;
            }
            let changes = Changes {
                cpus,
                memory_mib: memory,
                display,
                resolution,
                audio,
                microphone,
                clipboard,
                disk_gib: disk,
                tpm,
                secure_boot,
            };
            if changes != Changes::default() {
                vm = lib.set_resources(vm.id, changes)?;
            }
            if let Some(on) = resume_after_sign_in {
                control::edit(&lib, vm.id, Edit::ResumeAfterSignIn(on)).await?;
                vm = lib.get(vm.id)?;
            }
            for note in vm.security().notes(old, vm.windows.is_some()) {
                if note != TPM_OFF_WARNING {
                    warn(note, json);
                }
            }
            show(&lib, &vm, json).await
        }
        Command::Rename { name, new_name } => {
            let vm = lib.find(&name)?;
            control::edit(&lib, vm.id, Edit::Rename(new_name.clone())).await?;
            if json {
                println!("{}", json!({"id":vm.id,"name":new_name}));
            } else {
                println!("Renamed {} to {new_name}", vm.name);
            }
        }
        Command::Network {
            name,
            mode,
            join,
            leave,
            forward,
            clear_forwards,
        } => {
            let forwards = (clear_forwards || !forward.is_empty()).then_some(forward);
            let id = lib.find(&name)?.id;
            let edit = Edit::Network {
                mode,
                forwards,
                joined: match join {
                    None if leave => Join::Leave,
                    name => name.map_or(Join::Keep, Join::Network),
                },
            };
            let applied = control::edit(&lib, id, edit).await?;
            report(&applied, json);
            show(&lib, &lib.get(id)?, json).await
        }
        Command::List => {
            let found = lib.list()?;
            let machines = found.vms;
            if json {
                let mut entries = Vec::new();
                for vm in &machines {
                    entries.push(details(&lib, vm).await);
                }
                for vm in &found.unreadable {
                    entries.push(json!({
                        "id":vm.id,"name":vm.name,"state":"Unreadable","error":vm.reason
                    }));
                }
                println!("{}", json!(entries))
            } else {
                // An unverified ISO can have a longer name than the verified ones.
                let guest = machines
                    .iter()
                    .map(|vm| vm.guest_name().chars().count())
                    .fold(26, usize::max);
                println!(
                    "{:<28} {:<10} {:>5} {:>9} {:>9} {:>10}   {:<guest$} ID",
                    "NAME", "STATE", "vCPUs", "RAM/MiB", "DISK/GiB", "DISPLAY", "GUEST"
                );
                for vm in machines {
                    println!(
                        "{:<28} {:<10} {:>5} {:>9} {:>9} {:>10}   {:<guest$} {}",
                        vm.name,
                        control::state(&lib, vm.id).await.label(),
                        vm.cpus,
                        vm.memory_mib,
                        vm.disk_gib,
                        vm.resolution.to_string(),
                        vm.guest_name(),
                        vm.id
                    );
                }
                for vm in found.unreadable {
                    println!(
                        "{:<28} {:<10} {}  {}",
                        vm.label(),
                        "Unreadable",
                        vm.id,
                        vm.reason
                    );
                }
            }
        }
        Command::Info { name } => show(&lib, &lib.find(&name)?, json).await,
        Command::Copy { name, files } => copy::run(lib, name, files, json).await?,
        Command::Exec { name, command } => return exec::run(lib, &name, &command, json).await,
        Command::Reclaim { name, memory: true } => {
            let vm = lib.find(&name)?;
            if !json {
                eprintln!("Returning unused memory of {}…", vm.name);
            }
            let bytes = control::reclaim_memory(vm.id).await?;
            if json {
                println!("{}", json!({"id":vm.id,"result":"Reclaimed","bytes":bytes}));
            } else if bytes < 1 << 20 {
                println!("{} had no memory to return", vm.name);
            } else {
                println!(
                    "Windows got {} of memory back from {}",
                    size_label(bytes),
                    vm.name
                );
            }
        }
        Command::Reclaim { name, .. } => {
            let vm = lib.find(&name)?;
            if !json {
                eprintln!("Freeing unused disk space of {}…", vm.name);
            }
            let bytes = control::reclaim(&lib, vm.id).await?;
            if json {
                println!("{}", json!({"id":vm.id,"result":"Reclaimed","bytes":bytes}));
            } else if bytes < 1 << 20 {
                println!("{} had no unused disk space to free", vm.name);
            } else {
                println!("Windows got {} back from {}", size_label(bytes), vm.name);
            }
        }
        cmd => {
            let name = match &cmd {
                Command::Start { name, .. }
                | Command::Suspend { name }
                | Command::Discard { name, .. }
                | Command::Console { name }
                | Command::Stop { name, .. }
                | Command::Restart { name }
                | Command::Delete { name, .. } => name,
                _ => unreachable!(),
            };
            let vm = lib.find(name)?;
            let id = vm.id;
            let message = match cmd {
                Command::Start { from_disc, .. } => {
                    warn_resources(&vm, json);
                    if from_disc {
                        control::start_from_disc(&lib, id).await?;
                    } else {
                        control::start(&lib, id).await?;
                    }
                    if vm.suspended.is_some() {
                        "Resumed"
                    } else {
                        "Started"
                    }
                }
                Command::Suspend { .. } => {
                    if !json {
                        eprintln!("Suspending {}…", vm.name);
                    }
                    control::suspend(&lib, id).await?;
                    "Suspended"
                }
                Command::Discard { yes, .. } => {
                    ensure!(vm.suspended.is_some(), "{} is not suspended", vm.name);
                    if !yes {
                        ensure!(!json, "supply --yes to discard with --json");
                        eprint!(
                            "Discard the saved state of {}? {DISCARD_WARNING} Type the name to confirm: ",
                            vm.name
                        );
                        confirm(&vm.name, "the saved state was kept")?;
                    }
                    lib.discard_state(id)?;
                    "Discarded the saved state of"
                }
                Command::Console { .. } => {
                    control::request(id, Action::Show).await?;
                    "Console requested"
                }
                Command::Stop { force, .. } => {
                    control::request(
                        id,
                        if force {
                            Action::Force
                        } else {
                            Action::Shutdown
                        },
                    )
                    .await?;
                    if force {
                        "Power off requested"
                    } else {
                        "Shutdown requested"
                    }
                }
                Command::Restart { .. } => {
                    control::request(id, Action::Restart).await?;
                    "Restart requested"
                }
                Command::Delete { yes, .. } => {
                    if !yes {
                        ensure!(!json, "supply --yes to delete with --json");
                        eprint!(
                            "Permanently delete {}, its {} GiB disk and {} snapshots? Type the name to confirm: ",
                            vm.name,
                            vm.disk_gib,
                            vm.snapshots().len()
                        );
                        confirm(&vm.name, "deletion canceled")?;
                    }
                    lib.delete(id)?;
                    "Deleted"
                }
                _ => unreachable!(),
            };
            if json {
                println!("{}", json!({"id":id,"result":message}))
            } else {
                println!("{message}  {}", vm.name);
                if matches!(
                    cmd,
                    Command::Restart { .. } | Command::Stop { force: false, .. }
                ) {
                    println!("Confirm shutdown in the guest if prompted.");
                }
            }
        }
    }
    Ok(0)
}
#[tokio::main(flavor = "current_thread")]
async fn main() -> std::process::ExitCode {
    let args = Args::parse();
    let json = args.json;
    let failure = match args.command {
        // A command in the guest can also fail with 1.
        Command::Exec { .. } => exec::FAILED.into(),
        _ => std::process::ExitCode::FAILURE,
    };
    bluevm_core::log_to(std::io::stderr);
    match execute(args).await {
        Ok(0) => std::process::ExitCode::SUCCESS,
        // `ExitCode` has no room for the codes of Windows.
        Ok(code) => std::process::exit(code),
        Err(e) => {
            if json {
                eprintln!("{}", json!({"error":format!("{e:#}")}))
            } else {
                eprintln!("BlueVM: {e:#}")
            }
            failure
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_restore_requires_explicit_discard() {
        for (extra, expected) in [
            (&["--yes"][..], false),
            (&["--discard-current", "--yes"][..], true),
        ] {
            let args = Args::try_parse_from(
                ["bluevm", "snapshot", "restore", "Debian", "clean", "--json"]
                    .into_iter()
                    .chain(extra.iter().copied()),
            )
            .unwrap();
            assert!(args.json);
            assert!(
                matches!(args.command, Command::Snapshot(snapshot::Command::Restore{
                discard_current, yes:true, ..
            }) if discard_current == expected)
            );
        }
    }

    #[test]
    fn suspend_arguments() {
        let parse = |args: &[&str]| {
            Args::try_parse_from(["bluevm"].into_iter().chain(args.iter().copied()))
        };
        let args = parse(&["suspend", "Debian", "--json"]).unwrap();
        assert!(args.json && matches!(args.command, Command::Suspend { name } if name == "Debian"));
        for (extra, expected) in [(&[][..], false), (&["--yes"], true), (&["-y"], true)] {
            let args = parse(&[&["discard", "Debian"], extra].concat()).unwrap();
            assert!(matches!(args.command, Command::Discard { yes, .. } if yes == expected));
        }
        assert!(parse(&["suspend"]).is_err());
        assert!(parse(&["suspend", "Debian", "--yes"]).is_err());
    }

    #[test]
    fn catalog_and_explicit_memory() {
        let args = Args::try_parse_from(["bluevm", "images", "--json"]).unwrap();
        assert!(args.json && matches!(args.command, Command::Images));
        let args = Args::try_parse_from([
            "bluevm", "create", "Guest", "--iso", "renamed", "--memory", "4096",
        ])
        .unwrap();
        assert!(matches!(
            args.command,
            Command::Create {
                memory: Some(4096),
                ..
            }
        ));
    }

    #[test]
    fn windows_arguments() {
        let args = "bluevm create vm --iso win.iso --drivers virtio-win.iso --firmware uefi";
        let args = Args::try_parse_from(args.split(' ')).unwrap();
        assert!(matches!(
            args.command,
            Command::Create { drivers: Some(path), firmware: Some(Firmware::Uefi), .. }
                if path.as_os_str() == "virtio-win.iso"
        ));
        let bios = "bluevm create vm --iso old.iso --firmware bios --allow-unverified";
        let bios = Args::try_parse_from(bios.split(' ')).unwrap();
        assert!(matches!(
            bios.command,
            Command::Create {
                firmware: Some(Firmware::Bios),
                allow_unverified: true,
                ..
            }
        ));
    }

    #[test]
    fn security_arguments() {
        let parse = |args: &str| Args::try_parse_from(format!("bluevm {args}").split(' '));
        let args = parse("create vm --iso x --tpm on --secure-boot off").unwrap();
        assert!(matches!(
            args.command,
            Command::Create {
                tpm: Some(true),
                secure_boot: Some(false),
                ..
            }
        ));
        let args = parse("set vm --tpm off --yes").unwrap();
        assert!(matches!(
            args.command,
            Command::Set {
                tpm: Some(false),
                secure_boot: None,
                yes: true,
                ..
            }
        ));
        assert!(parse("set vm --secure-boot on").is_ok());
        assert!(matches!(
            parse("set vm --resume-after-sign-in off").unwrap().command,
            Command::Set {
                resume_after_sign_in: Some(false),
                tpm: None,
                ..
            }
        ));
        for wrong in ["set vm --yes", "set vm --tpm", "set vm --tpm yes"] {
            assert!(parse(wrong).is_err(), "{wrong}");
        }
    }

    #[test]
    fn resource_arguments() {
        let parse = |args: &[&str]| {
            Args::try_parse_from(["bluevm"].into_iter().chain(args.iter().copied()))
        };
        assert!(matches!(
            parse(&["create", "vm", "--iso", "x"]).unwrap().command,
            Command::Create {
                cpus: None,
                drivers: None,
                firmware: None,
                disk: None,
                memory: None,
                display: None,
                audio: AudioMode::On,
                clipboard: ClipboardMode::Bidirectional,
                ..
            }
        ));
        assert!(matches!(
            parse(&["create", "vm", "--iso", "x", "--display", "framebuffer"])
                .unwrap()
                .command,
            Command::Create {
                display: Some(DisplayMode::Framebuffer),
                ..
            }
        ));
        assert!(matches!(
            parse(&["set", "vm", "--display", "gpu"]).unwrap().command,
            Command::Set {
                display: Some(DisplayMode::Gpu),
                ..
            }
        ));
        assert!(matches!(
            parse(&["set", "vm", "--display", "framebuffer"])
                .unwrap()
                .command,
            Command::Set {
                display: Some(DisplayMode::Framebuffer),
                ..
            }
        ));
        assert!(matches!(
            parse(&[
                "create",
                "vm",
                "--iso",
                "x",
                "--firmware",
                "bios",
                "--ide",
                "on"
            ])
            .unwrap()
            .command,
            Command::Create {
                firmware: Some(Firmware::Bios),
                ide: Some(true),
                ..
            }
        ));
        assert!(parse(&["set", "vm", "--display", "vga"]).is_err());
        assert!(parse(&["create", "vm", "--iso", "x", "--display", "vga"]).is_err());
        assert!(matches!(
            parse(&["create", "vm", "--iso", "x", "--audio", "off"])
                .unwrap()
                .command,
            Command::Create {
                audio: AudioMode::Off,
                ..
            }
        ));
        assert!(matches!(
            parse(&["set", "vm", "--audio", "on"]).unwrap().command,
            Command::Set {
                audio: Some(AudioMode::On),
                ..
            }
        ));
        assert!(matches!(
            parse(&["set", "vm", "--audio", "off"]).unwrap().command,
            Command::Set {
                audio: Some(AudioMode::Off),
                ..
            }
        ));
        assert!(parse(&["set", "vm", "--audio", "alsa"]).is_err());
        let create = |more: &[&str]| {
            let args = [&["create", "vm", "--iso", "x"], more].concat();
            match parse(&args).unwrap().command {
                Command::Create { microphone, .. } => microphone,
                _ => unreachable!(),
            }
        };
        assert!(!create(&[]));
        assert!(create(&["--microphone", "on"]));
        assert!(matches!(
            parse(&["set", "vm", "--microphone", "off"])
                .unwrap()
                .command,
            Command::Set {
                audio: None,
                microphone: Some(false),
                ..
            }
        ));
        assert!(parse(&["set", "vm", "--microphone"]).is_err());
        assert!(parse(&["create", "vm", "--iso", "x", "--audio", "alsa"]).is_err());
        for (wire, expected) in [
            ("bidirectional", ClipboardMode::Bidirectional),
            ("host-to-guest", ClipboardMode::HostToGuest),
            ("guest-to-host", ClipboardMode::GuestToHost),
            ("off", ClipboardMode::Off),
        ] {
            assert!(matches!(
                parse(&["create", "vm", "--iso", "x", "--clipboard", wire])
                    .unwrap()
                    .command,
                Command::Create { clipboard, .. } if clipboard == expected
            ));
            assert!(matches!(
                parse(&["set", "vm", "--clipboard", wire]).unwrap().command,
                Command::Set { clipboard: Some(clipboard), .. } if clipboard == expected
            ));
        }
        assert!(parse(&["create", "vm", "--iso", "x", "--clipboard", "spice"]).is_err());
        assert!(parse(&["set", "vm", "--clipboard", "on"]).is_err());
        assert!(matches!(
            parse(&["create", "vm", "--iso", "x", "--cpus", "8"])
                .unwrap()
                .command,
            Command::Create { cpus: Some(8), .. }
        ));
        assert!(matches!(
            parse(&["set", "vm", "--cpus", "3"]).unwrap().command,
            Command::Set {
                cpus: Some(3),
                memory: None,
                ..
            }
        ));
        assert!(matches!(
            parse(&["set", "vm", "--memory", "4096"]).unwrap().command,
            Command::Set {
                cpus: None,
                memory: Some(4096),
                ..
            }
        ));
        assert!(matches!(
            parse(&["set", "vm", "--cpus", "1", "--memory", "8192"])
                .unwrap()
                .command,
            Command::Set {
                cpus: Some(1),
                memory: Some(8192),
                ..
            }
        ));
        assert!(parse(&["set", "vm"]).is_err());
        assert!(matches!(
            parse(&["set", "vm", "--disk", "64"]).unwrap().command,
            Command::Set {
                cpus: None,
                disk: Some(64),
                ..
            }
        ));
        assert!(matches!(
            parse(&["copy", "vm", "a b.txt", "c"]).unwrap().command,
            Command::Copy { name, files } if name == "vm" && files.len() == 2
        ));
        assert!(parse(&["copy", "vm"]).is_err());
        assert!(matches!(
            parse(&["reclaim", "vm"]).unwrap().command,
            Command::Reclaim { name, memory: false } if name == "vm"
        ));
        assert!(matches!(
            parse(&["reclaim", "vm", "--memory"]).unwrap().command,
            Command::Reclaim { name, memory: true } if name == "vm"
        ));
        assert!(matches!(
            parse(&["set", "vm", "--resolution", "1600x900"])
                .unwrap()
                .command,
            Command::Set {
                resolution: Some(Resolution::HdPlus),
                ..
            }
        ));
        assert!(matches!(
            parse(&[
                "set",
                "vm",
                "--resolution",
                "1920x1080",
                "--cpus",
                "2",
                "--memory",
                "4096"
            ])
            .unwrap()
            .command,
            Command::Set {
                resolution: Some(Resolution::FullHd),
                cpus: Some(2),
                memory: Some(4096),
                ..
            }
        ));
        assert!(parse(&["set", "vm", "--resolution", "1920x1200"]).is_err());
        assert!(parse(&["create", "vm", "--iso", "x", "--resolution", "invalid"]).is_err());
        for bad in ["0", "9", "-1", "2.5"] {
            assert!(parse(&["set", "vm", "--cpus", bad]).is_err());
            assert!(parse(&["create", "vm", "--iso", "x", "--cpus", bad]).is_err());
        }
    }

    #[test]
    fn network_arguments() {
        let args = Args::try_parse_from([
            "bluevm",
            "create",
            "vm",
            "--iso",
            "foo.iso",
            "--forward",
            "2222:22",
            "--forward",
            "8080:80",
        ])
        .unwrap();
        assert!(
            matches!(args.command, Command::Create { network: NetworkMode::Nat, forward, .. } if forward.len()==2)
        );
        let args = Args::try_parse_from(["bluevm", "network", "vm", "off"]).unwrap();
        assert!(
            matches!(args.command, Command::Network { mode: NetworkMode::Off, clear_forwards:false, forward, .. } if forward.is_empty())
        );
        let parse = |args: &str| Args::try_parse_from(format!("bluevm {args}").split(' '));
        for args in [
            "network vm private --join lab",
            "create vm --iso x --network private --join lab",
        ] {
            assert!(matches!(
                parse(args).unwrap().command,
                Command::Network { mode: NetworkMode::Private, join: Some(name), .. }
                | Command::Create { network: NetworkMode::Private, join: Some(name), .. }
                    if name == "lab"
            ));
        }
        assert!(matches!(
            parse("network vm nat --leave").unwrap().command,
            Command::Network {
                leave: true,
                join: None,
                ..
            }
        ));
        assert!(parse("clone vm copy --join lab").is_ok());
        assert!(parse("network vm nat --leave --join lab").is_err());
        for flags in [
            &["--forward", "0:22"][..],
            &["--forward", "2222:22", "--clear-forwards"],
        ] {
            assert!(
                Args::try_parse_from(
                    ["bluevm", "network", "vm", "nat"]
                        .into_iter()
                        .chain(flags.iter().copied())
                )
                .is_err()
            );
        }
        assert!(Args::try_parse_from(["bluevm", "network", "vm", "bridge"]).is_err());
    }

    #[test]
    fn transfer_and_disc_arguments() {
        let parse = |args: &[&str]| {
            let args = ["bluevm"].into_iter().chain(args.iter().copied());
            Args::try_parse_from(args).map(|args| args.command)
        };
        assert!(
            parse(&[
                "export",
                "Debian",
                "a.bluevm",
                "--force",
                "--password-stdin"
            ])
            .is_ok()
        );
        // Nobody can put the password itself into the command line.
        for bad in [
            &["export", "Debian", "a.bluevm", "--password", "x"][..],
            &[
                "export",
                "Debian",
                "a.bluevm",
                "--password-stdin",
                "--no-password",
            ],
            &["import", "a.bluevm", "--check", "--name", "x"],
            &["disc", "insert", "Debian"],
        ] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
        assert!(parse(&["import", "a.bluevm", "--check"]).is_ok());
        assert!(matches!(
            parse(&["disc", "eject", "Debian", "--force"]),
            Ok(Command::Disc(disc::Command::Eject { force: true, .. }))
        ));
        assert!(matches!(
            parse(&["start", "Debian", "--from-disc"]),
            Ok(Command::Start {
                from_disc: true,
                ..
            })
        ));
    }

    #[test]
    fn share_arguments() {
        let parse = |args: &[&str]| {
            Args::try_parse_from(["bluevm"].into_iter().chain(args.iter().copied()))
        };
        assert!(matches!(
            parse(&[
                "create",
                "vm",
                "--iso",
                "foo.iso",
                "--share",
                r"docs=C:\Users\me\My Docs",
                "--share-rw",
                r"work=D:\work",
            ])
            .unwrap()
            .command,
            Command::Create { share, share_rw, .. }
                if share == [r"docs=C:\Users\me\My Docs"] && share_rw == [r"work=D:\work"]
        ));
        assert!(matches!(
            parse(&["share", "list", "Debian"]).unwrap().command,
            Command::Share(share::Command::List { .. })
        ));
        assert!(matches!(
            parse(&["share", "add", "Debian", "docs", r"C:\Docs"])
                .unwrap()
                .command,
            Command::Share(share::Command::Add {
                read_write: false,
                ..
            })
        ));
        assert!(matches!(
            parse(&["share", "add", "Debian", "work", r"C:\Work", "--rw"])
                .unwrap()
                .command,
            Command::Share(share::Command::Add {
                read_write: true,
                ..
            })
        ));
        assert!(matches!(
            parse(&["share", "set", "Debian", "docs", "--read-write"])
                .unwrap()
                .command,
            Command::Share(share::Command::Set {
                read_only: false,
                read_write: true,
                path: None,
                ..
            })
        ));
        assert!(parse(&["share", "set", "Debian", "docs", "--ro", "--rw"]).is_err());
        assert!(matches!(
            parse(&["share", "remove", "Debian", "docs"])
                .unwrap()
                .command,
            Command::Share(share::Command::Remove { .. })
        ));
    }
}
