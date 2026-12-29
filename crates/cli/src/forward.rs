use crate::report;
use anyhow::Result;
use bluevm_core::{Edit, Forward, LAN_NOTE, Library, NetworkMode, control};
use clap::Subcommand;
use serde_json::{Value, json};

#[derive(Subcommand)]
pub(super) enum Command {
    /// List a VM's port forwards.
    List { vm: String },
    /// Forward a port of this computer to a VM. Also works while running.
    ///
    /// Only programs on this PC can use it. With lan: in front, other devices in
    /// your network can use it too. Add the same ports again to change that.
    Add {
        vm: String,
        /// TCP unless it ends in /udp, e.g. 2222:22, 5300:53/udp or lan:8080:80.
        #[arg(value_name = "[lan:]HOST:GUEST[/udp]")]
        rule: Forward,
    },
    /// Remove a port forward. Open TCP connections continue until they end.
    Remove {
        vm: String,
        #[arg(value_name = "[lan:]HOST:GUEST[/udp]")]
        rule: Forward,
    },
}

pub(super) async fn execute(lib: &Library, command: Command, json: bool) -> Result<()> {
    let vm = lib.find(match &command {
        Command::List { vm } | Command::Add { vm, .. } | Command::Remove { vm, .. } => vm,
    })?;
    let off = vm.network.mode == NetworkMode::Off;
    let (word, rule, edit) = match command {
        Command::List { .. } => {
            if json {
                println!("{}", json!(vm.network.forwards));
            } else if vm.network.forwards.is_empty() {
                println!("No port forwards for {}.", vm.name);
            }
            for rule in vm.network.forwards.iter().filter(|_| !json) {
                println!("{rule}{}", if off { " (disabled)" } else { "" });
            }
            return Ok(());
        }
        Command::Add { rule, .. } => ("Added", rule, Edit::AddForward(rule)),
        Command::Remove { rule, .. } => ("Removed", rule, Edit::RemoveForward(rule)),
    };
    let applied = control::edit(lib, vm.id, edit).await?;
    if !json {
        println!("{word} forward  {rule}");
        if rule.lan && word == "Added" {
            println!("{LAN_NOTE}");
        }
    }
    let active = if off {
        if !json {
            println!("The VM's network is off, so its forwards have no effect.");
        }
        false
    } else {
        report(&applied, json)
    };
    if json {
        let mut result: Value = json!(rule);
        result["active"] = json!(active);
        println!("{result}");
    }
    Ok(())
}
