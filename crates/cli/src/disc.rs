use crate::report;
use anyhow::{Context, Result};
use bluevm_core::{Edit, Library, control};
use clap::Subcommand;
use serde_json::json;
use std::path::PathBuf;

#[derive(Subcommand)]
pub(super) enum Command {
    /// Put an ISO into the drive, instead of the present one. Also works while running.
    Insert {
        vm: String,
        iso: PathBuf,
        /// Replace the present disc even if the guest uses it.
        #[arg(long)]
        force: bool,
    },
    /// Empty the drive. Also works while running.
    Eject {
        vm: String,
        /// Take the disc out even if the guest uses it.
        #[arg(long)]
        force: bool,
    },
}

pub(super) async fn execute(lib: &Library, command: Command, json: bool) -> Result<()> {
    let (vm, path, force) = match command {
        Command::Insert { vm, iso, force } => (vm, Some(iso), force),
        Command::Eject { vm, force } => (vm, None, force),
    };
    let vm = lib.find(&vm)?;
    if path.is_none() && vm.disc.is_none() {
        if json {
            println!("{}", json!({"id":vm.id,"disc":null,"active":false}));
        } else {
            println!("The DVD drive of {} is empty.", vm.name);
        }
        return Ok(());
    }
    let edit = Edit::Disc { path, force };
    let applied = control::edit(lib, vm.id, edit).await;
    let applied = applied.map_err(|error| match error.to_string() {
        text if !force && text.contains(bluevm_core::DISC_IN_USE) => {
            anyhow::anyhow!("{text}, or use --force")
        }
        _ => error,
    })?;
    // The path is complete now.
    let disc = lib.get(vm.id).context("the VM is gone")?.disc;
    if !json {
        match &disc {
            Some(path) => println!("Inserted  {}", path.display()),
            None => println!("Ejected the disc of {}", vm.name),
        }
    }
    let active = report(&applied, json);
    if json {
        println!("{}", json!({"id":vm.id,"disc":disc,"active":active}));
    }
    Ok(())
}
