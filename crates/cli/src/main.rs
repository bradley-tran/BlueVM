use anyhow::{Result, ensure};
use bluevm_core::{
    ERROR, Library, Vm,
    control::{self, Action},
};
use clap::{Parser, Subcommand};
use serde_json::json;
use std::{
    io::{self, Write},
    path::PathBuf,
};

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
    /// Verify the offline Debian installer and provision an empty VM.
    Create {
        name: String,
        #[arg(long)]
        iso: PathBuf,
        /// RAM in MiB.
        #[arg(long, default_value_t = 4096)]
        memory: u32,
        /// Sparse disk capacity in GiB.
        #[arg(long, default_value_t = 32)]
        disk: u32,
    },
    List,
    Info {
        name: String,
    },
    Start {
        name: String,
    },
    /// Show the running VM's graphical console.
    Console {
        name: String,
    },
    /// Request ACPI shutdown. Force can cause guest data loss.
    Stop {
        name: String,
        #[arg(long)]
        force: bool,
    },
    /// Request ACPI shutdown followed by a fresh boot.
    Restart {
        name: String,
    },
    /// Remove the VM and its disk permanently.
    Delete {
        name: String,
        #[arg(long, short)]
        yes: bool,
    },
}
fn details(lib: &Library, vm: &Vm) -> serde_json::Value {
    let dir = lib.dir(vm.id);
    let mut item = json!(vm);
    item["state"] = json!(if lib.busy(vm.id) {
        "running"
    } else {
        "stopped"
    });
    item["directory"] = json!(dir);
    item["last_error"] = json!(std::fs::read_to_string(dir.join(ERROR)).ok());
    item
}
fn show(lib: &Library, vm: &Vm, json: bool) {
    let item = details(lib, vm);
    if json {
        println!("{item}");
        return;
    }
    println!(
        "{}  [{}]  {}\n1 vCPU   {} MiB   {} GiB\n{}\nInstaller  {}",
        vm.name,
        item["state"].as_str().unwrap(),
        vm.id,
        vm.memory_mib,
        vm.disk_gib,
        lib.dir(vm.id).display(),
        vm.iso.display()
    );
    if let Some(e) = item["last_error"].as_str() {
        println!("Last error  {e}")
    }
}
async fn execute(args: Args) -> Result<()> {
    let json = args.json;
    if matches!(args.command, Command::Doctor) {
        control::doctor()?;
        if json {
            println!("{}", json!({"whp":true,"guest_serial":true}))
        } else {
            println!("Windows Hypervisor Platform ready. Serial guest test passed.")
        }
        return Ok(());
    }
    let lib = Library::open()?;
    match args.command {
        Command::Doctor => unreachable!(),
        Command::Create {
            name,
            iso,
            memory,
            disk,
        } => {
            let vm = lib.create(name, iso, memory, disk)?;
            show(&lib, &vm, json)
        }
        Command::List => {
            let machines = lib.list()?;
            if json {
                println!(
                    "{}",
                    json!(
                        machines
                            .iter()
                            .map(|vm| details(&lib, vm))
                            .collect::<Vec<_>>()
                    )
                )
            } else {
                println!(
                    "{:<28} {:<10} {:>9} {:>9}   ID",
                    "NAME", "STATE", "RAM/MiB", "DISK/GiB"
                );
                for vm in machines {
                    println!(
                        "{:<28} {:<10} {:>9} {:>9}   {}",
                        vm.name,
                        if lib.busy(vm.id) {
                            "running"
                        } else {
                            "stopped"
                        },
                        vm.memory_mib,
                        vm.disk_gib,
                        vm.id
                    );
                }
            }
        }
        Command::Info { name } => show(&lib, &lib.find(&name)?, json),
        cmd => {
            let name = match &cmd {
                Command::Start { name }
                | Command::Console { name }
                | Command::Stop { name, .. }
                | Command::Restart { name }
                | Command::Delete { name, .. } => name,
                _ => unreachable!(),
            };
            let vm = lib.find(name)?;
            let id = vm.id;
            let message = match cmd {
                Command::Start { .. } => {
                    control::start(&lib, id).await?;
                    "Started"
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
                            "Permanently delete {} and its {} GiB disk? Type the name to confirm: ",
                            vm.name, vm.disk_gib
                        );
                        io::stderr().flush()?;
                        let mut input = String::new();
                        io::stdin().read_line(&mut input)?;
                        ensure!(input.trim() == vm.name, "deletion canceled");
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
                    println!("Confirm shutdown in Debian if prompted.");
                }
            }
        }
    }
    Ok(())
}
#[tokio::main(flavor = "current_thread")]
async fn main() -> std::process::ExitCode {
    let args = Args::parse();
    let json = args.json;
    bluevm_core::log_to(std::io::stderr);
    if let Err(e) = execute(args).await {
        if json {
            eprintln!("{}", json!({"error":format!("{e:#}")}))
        } else {
            eprintln!("BlueVM: {e:#}")
        }
        return std::process::ExitCode::FAILURE;
    }
    std::process::ExitCode::SUCCESS
}
