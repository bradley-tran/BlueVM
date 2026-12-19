use anyhow::{Result, ensure};
use bluevm_core::{Library, SharedFolder};
use clap::Subcommand;
use serde_json::{Value, json};
use std::path::PathBuf;

#[derive(Subcommand)]
pub(super) enum Command {
    /// List shared folders for a VM. Also works while running.
    List { vm: String },
    /// Share a Windows directory with a stopped VM (read-only by default).
    Add {
        vm: String,
        name: String,
        path: PathBuf,
        /// Allow the guest to modify and delete files in this folder.
        #[arg(long = "read-write", alias = "rw")]
        read_write: bool,
    },
    /// Change a shared folder's access mode or host path while stopped.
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
    /// Stop sharing a folder with a stopped VM. Host files are never deleted.
    Remove { vm: String, name: String },
}

fn entry(share: &SharedFolder) -> Value {
    json!({
        "name": share.name,
        "path": share.path,
        "read_only": share.read_only,
        "guest_path": share.guest_path(),
    })
}

pub(super) fn execute(lib: &Library, command: Command, json: bool) -> Result<()> {
    let vm = lib.find(match &command {
        Command::List { vm }
        | Command::Add { vm, .. }
        | Command::Set { vm, .. }
        | Command::Remove { vm, .. } => vm,
    })?;
    let result = match command {
        Command::List { .. } => {
            if !json {
                if vm.shares.is_empty() {
                    println!("No shared folders for {}.", vm.name);
                } else {
                    for share in &vm.shares {
                        println!("{share}");
                    }
                }
            }
            json!(vm.shares.iter().map(entry).collect::<Vec<_>>())
        }
        Command::Add {
            name,
            path,
            read_write,
            ..
        } => {
            let updated = lib.add_share(
                vm.id,
                SharedFolder {
                    name: name.clone(),
                    path,
                    read_only: !read_write,
                },
            )?;
            let added = updated
                .shares
                .iter()
                .find(|s| s.name.to_lowercase() == name.to_lowercase())
                .unwrap();
            if !json {
                println!("Added share  {added}");
            }
            entry(added)
        }
        Command::Set {
            name,
            path,
            read_only,
            read_write,
            ..
        } => {
            let mode = if read_only {
                Some(true)
            } else if read_write {
                Some(false)
            } else {
                None
            };
            ensure!(
                path.is_some() || mode.is_some(),
                "specify --path, --read-only or --read-write"
            );
            let updated = lib.update_share(vm.id, &name, path, mode)?;
            let changed = updated
                .shares
                .iter()
                .find(|s| s.name.to_lowercase() == name.to_lowercase())
                .unwrap();
            if !json {
                println!("Updated share  {changed}");
            }
            entry(changed)
        }
        Command::Remove { name, .. } => {
            lib.remove_share(vm.id, &name)?;
            if !json {
                println!("Removed share  {name}");
            }
            json!({"removed": name})
        }
    };
    if json {
        println!("{result}");
    }
    Ok(())
}
