use anyhow::{Result, ensure};
use bluevm_core::{
    Edit, Library, SNAPSHOT_WARNING, Snapshot, Vm,
    control::{self, State},
    size_label,
};
use clap::Subcommand;
use serde_json::{Value, json};
use std::io::{self, Write};

#[derive(Subcommand)]
pub(super) enum Command {
    /// Save the disk of an installed VM, and its memory unless it is shut down.
    /// A running guest pauses for some seconds. First use requires BlueVM 0.5+.
    Create { vm: String, name: String },
    /// Show the newest snapshot first. Also works while running.
    List { vm: String },
    /// Go back to a snapshot, and keep the current state as another one. A VM
    /// that was running runs again afterwards.
    Restore {
        vm: String,
        snapshot: String,
        /// Permanently discard the current state. A running VM loses its power.
        #[arg(long)]
        discard_current: bool,
        /// Skip confirmation. Does not imply --discard-current.
        #[arg(long, short)]
        yes: bool,
    },
    /// Remove a snapshot, also while the VM runs. Shared layers remain in use.
    Delete {
        vm: String,
        snapshot: String,
        #[arg(long, short)]
        yes: bool,
    },
    /// Combine active layers of a stopped or suspended VM. All snapshots are
    /// preserved.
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

fn entry(lib: &Library, vm: &Vm, s: &Snapshot) -> Value {
    let memory = s.memory.as_ref();
    json!({
        "id":s.id,
        "name":s.name,
        "created_utc":s.created_utc,
        "memory_bytes":memory.map(|m| m.bytes),
        // Nothing if the file is missing.
        "memory_encrypted":memory.and_then(|m| m.is_unencrypted(&lib.dir(vm.id)).ok()).map(|un| !un),
    })
}

/// What happens to the VM, for the question before it does.
fn effect(vm: &Vm, s: &Snapshot, state: State, discard: bool) -> String {
    let mut effect = match (discard, state) {
        (false, State::Stopped) => "The current disk will be kept as a snapshot.",
        (false, _) => "The current disk and memory will be kept as a snapshot.",
        (true, State::Stopped) => "Changes unique to the current disk will be permanently lost.",
        (true, State::Suspended) => {
            "The saved memory and changes unique to the current disk will be permanently lost."
        }
        (true, _) => {
            "The VM loses its power. Its memory and changes unique to the current disk will be permanently lost."
        }
    }
    .to_owned();
    let changes = vm.restored_settings(s);
    if !changes.is_empty() {
        effect += &format!(" Settings that also go back: {}.", changes.join(", "));
    }
    effect
}

pub(super) async fn execute(lib: &Library, command: Command, json: bool) -> Result<()> {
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
                    let memory = s.memory.as_ref().map(|m| {
                        let unencrypted = m.is_unencrypted(&lib.dir(vm.id)).unwrap_or(false);
                        let note = if unencrypted { ", not encrypted" } else { "" };
                        format!("  (with memory, {}{note})", size_label(m.bytes))
                    });
                    println!(
                        "{}  {}  {}{}",
                        s.created_utc,
                        s.id,
                        s.name,
                        memory.unwrap_or_default()
                    );
                }
            }
            json!(
                vm.snapshots()
                    .iter()
                    .map(|s| entry(lib, &vm, s))
                    .collect::<Vec<_>>()
            )
        }
        Command::Create { name, .. } => {
            if vm.storage.is_none() && vm.installed {
                warn(SNAPSHOT_WARNING);
            }
            if !json && control::state(lib, vm.id).await == State::Running {
                eprintln!("Saving {}, which pauses meanwhile…", vm.name);
            }
            let s = control::snapshot(lib, vm.id, name, |_| ()).await?;
            if !json {
                println!("Created {}  [{}]", s.name, s.id);
            }
            entry(lib, &vm, &s)
        }
        Command::Restore {
            snapshot,
            discard_current,
            yes,
            ..
        } => {
            let s = vm.snapshot(&snapshot)?;
            let state = control::state(lib, vm.id).await;
            let effect = effect(&vm, s, state, discard_current);
            confirm(
                yes,
                json,
                &vm.name,
                &format!("Restore {} to {}? {effect}", vm.name, s.name),
            )?;
            let kept = control::restore(lib, vm.id, s.id, !discard_current).await?;
            let state = control::state(lib, vm.id).await.label();
            if !json {
                println!("Restored {} to {}. The VM is {state}.", vm.name, s.name);
                if let Some(k) = &kept {
                    println!("Saved {}  [{}]", k.name, k.id);
                }
            }
            json!({"restored":s.id,"kept":kept.as_ref().map(|k| entry(lib, &vm, k)),"state":state})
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
            control::edit(lib, vm.id, Edit::DeleteSnapshot(s.id)).await?;
            if !json {
                println!("Deleted snapshot {}.", s.name);
            }
            json!({"deleted":s.id})
        }
        Command::Compact { .. } => {
            warn(&format!(
                "Consolidation may need another {} GiB plus metadata. Do not start the VM meanwhile.",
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
