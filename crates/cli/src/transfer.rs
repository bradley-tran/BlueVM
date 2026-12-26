use crate::{password, progress, warn};
use anyhow::{Result, ensure};
use bluevm_core::{
    EXPORT_NOTE, ExportFile, InventoryError, Library, Vm, export_warning, size_label,
};
use serde_json::json;
use std::path::PathBuf;

#[derive(clap::Args)]
#[command(after_help = EXPORT_NOTE)]
pub(super) struct Export {
    /// VM name or UUID. It must be shut down.
    vm: String,
    /// The new file, usually with the ending .bluevm.
    file: PathBuf,
    /// Replace an existing file.
    #[arg(long)]
    force: bool,
    /// Read the password from the first line of standard input.
    #[arg(long, conflicts_with = "no_password")]
    password_stdin: bool,
    /// Let everybody read the file. Not possible for a VM with a TPM.
    #[arg(long)]
    no_password: bool,
}

#[derive(clap::Args)]
pub(super) struct Import {
    /// A file from `export`.
    file: PathBuf,
    /// Give the VM another name.
    #[arg(long, conflicts_with = "check")]
    name: Option<String>,
    /// Read and verify the whole file, without creating a VM.
    #[arg(long)]
    check: bool,
    /// Read the password from the first line of standard input.
    #[arg(long)]
    password_stdin: bool,
}

pub(super) async fn export(lib: &Library, args: Export, json: bool) -> Result<()> {
    let vm = lib.find(&args.vm)?;
    let path = std::path::absolute(&args.file)?;
    // Nobody should type a password first to learn about this.
    ensure!(
        args.force || !path.try_exists()?,
        "{} already exists. Use --force to replace it",
        path.display()
    );
    ensure!(
        !args.no_password || !vm.has_tpm(),
        "this VM has a TPM, whose keys must not be readable. Choose a password"
    );
    ensure!(!lib.busy(vm.id), "shut down {} first", vm.name);
    ensure!(
        vm.suspended.is_none(),
        "{} is suspended. Resume it and shut it down first",
        vm.name
    );
    if let Some(warning) = export_warning(&lib.dir(vm.id), &path) {
        warn(&warning, json);
    }
    if !json {
        eprintln!("{EXPORT_NOTE}");
    }
    let password = if args.no_password {
        warn("Everybody who has the file can read the VM's disk.", json);
        None
    } else {
        if !json && !args.password_stdin {
            eprintln!("Nobody can recover a lost password.");
        }
        Some(password::read(args.password_stdin, true)?)
    };
    let (lib, id, target) = (lib.clone(), vm.id, path.clone());
    let bytes = progress::run("Exporting", json, move |report| {
        lib.export(id, &target, password.as_deref(), args.force, report)
    })
    .await?;
    if json {
        println!("{}", json!({"id":id,"file":path,"bytes":bytes}));
    } else {
        println!(
            "Exported {} to {}  ({})",
            vm.name,
            path.display(),
            size_label(bytes)
        );
    }
    Ok(())
}

/// Returns the new VM, if there is one.
pub(super) async fn import(lib: &Library, args: Import, json: bool) -> Result<Option<Vm>> {
    let file = ExportFile::open(&args.file)?;
    let password = file
        .needs_password()
        .then(|| password::read(args.password_stdin, false))
        .transpose()?;
    if args.check {
        let found = progress::run("Checking", json, move |report| {
            file.check(password.as_deref(), report)
        })
        .await?;
        let vm = found.vm;
        let snapshots = vm.snapshots().len();
        if json {
            println!(
                "{}",
                json!({
                    "result":"Complete",
                    "id":vm.id,
                    "name":vm.name,
                    "guest":vm.guest_name(),
                    "created_utc":found.created_utc,
                    "bytes":found.bytes,
                    "snapshot_count":snapshots,
                })
            );
        } else {
            println!("The file is complete and undamaged.");
            println!(
                "{}  {}\nExported   {}\nNeeds      {}\nSnapshots  {snapshots}",
                vm.name,
                vm.guest_name(),
                found.created_utc,
                size_label(found.bytes)
            );
        }
        return Ok(None);
    }
    let lib = lib.clone();
    let vm = progress::run("Importing", json, move |report| {
        lib.import(file, password.as_deref(), args.name, report)
    })
    .await
    .map_err(|error| match error.downcast_ref() {
        Some(InventoryError::Duplicate(_)) => {
            anyhow::anyhow!("{error}. Choose another name with --name")
        }
        _ => error,
    })?;
    if !json {
        println!("Imported {}", vm.name);
    }
    Ok(Some(vm))
}
