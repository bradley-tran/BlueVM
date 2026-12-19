use anyhow::{Result, ensure};
use bluevm_core::{Library, SNAPSHOT_WARNING, Snapshot};
use clap::Subcommand;
use serde_json::{Value, json};
use std::io::{self, Write};

#[derive(Subcommand)]
pub(super) enum Command {
    /// Save the disk of a stopped, installed VM. First use requires BlueVM 0.5+.
    Create { vm: String, name: String },
    /// Show the newest snapshot first. Also works while running.
    List { vm: String },
    /// Start a new disk branch at this snapshot. Keep the current disk by default.
    Restore {
        vm: String,
        snapshot: String,
        /// Permanently discard changes unique to the current disk.
        #[arg(long)]
        discard_current: bool,
        /// Skip confirmation. Does not imply --discard-current.
        #[arg(long, short)]
        yes: bool,
    },
    /// Remove a snapshot. Shared layers remain in use.
    Delete {
        vm: String,
        snapshot: String,
        #[arg(long, short)]
        yes: bool,
    },
    /// Combine active layers while stopped. All snapshots are preserved.
    Compact { vm: String },
}

fn confirm(yes: bool, json: bool, name: &str, message: &str) -> Result<()> {
    if !yes {
        ensure!(!json, "supply --yes to confirm with --json");
        eprint!("{message} Type {name} to confirm: ");
        io::stderr().flush()?;
        let mut input = String::new();
        io::stdin().read_line(&mut input)?;
        ensure!(input.trim() == name, "canceled");
    }
    Ok(())
}

fn entry(s: &Snapshot) -> Value {
    json!({"id":s.id,"name":s.name,"created_utc":s.created_utc})
}

pub(super) fn execute(lib: &Library, command: Command, json: bool) -> Result<()> {
    let vm = lib.find(match &command {
        Command::Create { vm, .. }
        | Command::List { vm }
        | Command::Restore { vm, .. }
        | Command::Delete { vm, .. }
        | Command::Compact { vm } => vm,
    })?;
    let warn = |message: &str| {
        if json {
            eprintln!("{}", json!({"warning":message}))
        } else {
            eprintln!("{message}")
        }
    };
    let result = match command {
        Command::List { .. } => {
            if !json && vm.snapshots().is_empty() {
                println!("No snapshots for {}.", vm.name);
            }
            if !json {
                for s in vm.snapshots() {
                    println!("{}  {}  {}", s.created_utc, s.id, s.name);
                }
            }
            json!(vm.snapshots().iter().map(entry).collect::<Vec<_>>())
        }
        Command::Create { name, .. } => {
            if vm.storage.is_none() && vm.installed {
                warn(SNAPSHOT_WARNING);
            }
            let s = lib.create_snapshot(vm.id, name)?;
            if !json {
                println!("Created {}  [{}]", s.name, s.id);
            }
            entry(&s)
        }
        Command::Restore {
            snapshot,
            discard_current,
            yes,
            ..
        } => {
            let s = vm.snapshot(&snapshot)?;
            let effect = if discard_current {
                "Changes unique to the current disk will be permanently lost."
            } else {
                "The current disk will be kept as a snapshot."
            };
            confirm(
                yes,
                json,
                &vm.name,
                &format!("Restore {} to {}? {effect}", vm.name, s.name),
            )?;
            let kept = lib.restore_snapshot(vm.id, s.id, !discard_current)?;
            if !json {
                println!("Restored {} to {}. The VM is stopped.", vm.name, s.name);
                if let Some(k) = &kept {
                    println!("Saved {}  [{}]", k.name, k.id);
                }
            }
            json!({"restored":s.id,"kept":kept.as_ref().map(entry)})
        }
        Command::Delete { snapshot, yes, .. } => {
            let s = vm.snapshot(&snapshot)?;
            confirm(
                yes,
                json,
                &s.name,
                &format!(
                    "Delete snapshot {} from {}? Shared data will remain.",
                    s.name, vm.name
                ),
            )?;
            lib.delete_snapshot(vm.id, s.id)?;
            if !json {
                println!("Deleted snapshot {}.", s.name);
            }
            json!({"deleted":s.id})
        }
        Command::Compact { .. } => {
            warn(&format!(
                "Consolidation may need another {} GiB plus metadata. Keep the VM stopped.",
                vm.disk_gib
            ));
            lib.compact(vm.id)?;
            if !json {
                println!("Consolidated {}. All snapshots preserved.", vm.name);
            }
            json!({"id":vm.id,"layer_depth":1})
        }
    };
    if json {
        println!("{result}");
    }
    Ok(())
}
