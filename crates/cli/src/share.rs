use crate::report;
use anyhow::{Context, Result, ensure};
use bluevm_core::{Edit, Library, SharedFolder, Vm, control};
use clap::Subcommand;
use serde_json::{Value, json};
use std::path::PathBuf;

#[derive(Subcommand)]
pub(super) enum Command {
    /// List shared folders for a VM. Also works while running.
    List { vm: String },
    /// Share a Windows directory with a VM (read-only by default). Also works while running.
    Add {
        vm: String,
        name: String,
        path: PathBuf,
        /// Allow the guest to modify and delete files in this folder.
        #[arg(long = "read-write", alias = "rw")]
        read_write: bool,
    },
    /// Change a shared folder's access mode or host path. Also works while running.
    Set {
        vm: String,
        name: String,
        /// Replace the host directory path.
        #[arg(long)]
        path: Option<PathBuf>,
        /// Mount the folder read-only in the guest.
        #[arg(long = "read-only", alias = "ro", conflicts_with = "read_write")]
        read_only: bool,
        /// Allow the guest to modify and delete files in this folder.
        #[arg(long = "read-write", alias = "rw", conflicts_with = "read_only")]
        read_write: bool,
    },
    /// Stop sharing a folder. While the VM runs, its programs lose their open files there.
    /// Host files are never deleted.
    Remove { vm: String, name: String },
}

/// Where the guest sees the folder. Windows chooses the drive letter itself.
fn guest_path(vm: &Vm, share: &SharedFolder) -> Option<String> {
    vm.windows.is_none().then(|| share.guest_path())
}

pub(super) fn line(vm: &Vm, share: &SharedFolder) -> String {
    guest_path(vm, share).map_or_else(|| share.to_string(), |path| format!("{share} → {path}"))
}

fn entry(vm: &Vm, share: &SharedFolder) -> Value {
    json!({
        "name": share.name,
        "path": share.path,
        "read_only": share.read_only,
        "guest_path": guest_path(vm, share),
    })
}

pub(super) async fn execute(lib: &Library, command: Command, json: bool) -> Result<()> {
    let vm = lib.find(match &command {
        Command::List { vm }
        | Command::Add { vm, .. }
        | Command::Set { vm, .. }
        | Command::Remove { vm, .. } => vm,
    })?;
    let (name, word, edit) = match command {
        Command::List { .. } => {
            if json {
                let shares = vm.shares.iter().map(|share| entry(&vm, share));
                println!("{}", json!(shares.collect::<Vec<_>>()));
            } else if vm.shares.is_empty() {
                println!("No shared folders for {}.", vm.name);
            }
            for share in vm.shares.iter().filter(|_| !json) {
                println!("{}", line(&vm, share));
            }
            return Ok(());
        }
        Command::Add {
            name,
            path,
            read_write,
            ..
        } => {
            let share = SharedFolder {
                name: name.clone(),
                path,
                read_only: !read_write,
            };
            (name, "Added", Edit::AddShare(share))
        }
        Command::Set {
            name,
            path,
            read_only,
            read_write,
            ..
        } => {
            ensure!(
                path.is_some() || read_only || read_write,
                "specify --path, --read-only or --read-write"
            );
            let edit = Edit::UpdateShare {
                name: name.clone(),
                path,
                read_only: (read_only || read_write).then_some(read_only),
            };
            (name, "Updated", edit)
        }
        Command::Remove { name, .. } => (name.clone(), "Removed", Edit::RemoveShare(name)),
    };
    let removed = matches!(edit, Edit::RemoveShare(_));
    let applied = control::edit(lib, vm.id, edit).await?;
    let mut result = if removed {
        if !json {
            println!("{word} share  {name}");
        }
        json!({"removed": name})
    } else {
        // The path is complete now.
        let vm = lib.get(vm.id)?;
        let mut shares = vm.shares.iter();
        let share = shares
            .find(|s| s.name.to_lowercase() == name.to_lowercase())
            .context("the shared folder was removed again")?;
        if !json {
            println!("{word} share  {}", line(&vm, share));
        }
        entry(&vm, share)
    };
    result["active"] = json!(report(&applied, json));
    if json {
        println!("{result}");
    }
    Ok(())
}
