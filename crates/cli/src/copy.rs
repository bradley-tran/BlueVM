//! `bluevm copy` sends files into a running guest.
use crate::progress;
use anyhow::{Context, Result};
use bluevm_core::{Library, control};
use serde_json::json;
use std::path::PathBuf;

pub(super) async fn run(lib: Library, name: String, files: Vec<PathBuf>, json: bool) -> Result<()> {
    let vm = lib.find(&name)?;
    // The VM's process has another working directory.
    let files = files
        .iter()
        .map(|path| std::path::absolute(path).with_context(|| format!("find {}", path.display())))
        .collect::<Result<Vec<_>>>()?;
    let handle = tokio::runtime::Handle::current();
    let done = progress::run("Copying", json, move |report| {
        handle.block_on(control::copy(&lib, vm.id, &files, report))
    })
    .await?;
    if json {
        println!(
            "{}",
            json!({"id":vm.id,"result":"Copied","files":done.done_files,"bytes":done.copied})
        );
    } else {
        let files = match done.done_files {
            1 => "1 file".to_owned(),
            n => format!("{n} files"),
        };
        println!("Copied {files} into {}", vm.name);
    }
    Ok(())
}
