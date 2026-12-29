//! `bluevm exec` runs a command in a guest.
use anyhow::Result;
use bluevm_core::{Library, control};
use serde_json::json;
use std::{
    io::{self, IsTerminal, Write},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

/// What `ssh` returns too if it could not run the command.
pub(super) const FAILED: u8 = 255;

/// Returns the exit code of the command.
pub(super) async fn run(lib: Library, name: &str, command: &[String], json: bool) -> Result<i32> {
    let vm = lib.find(name)?;
    let mut interrupt = tokio::signal::windows::ctrl_c()?;
    let canceled = Arc::new(AtomicBool::new(false));
    let cancel = canceled.clone();
    tokio::spawn(async move {
        interrupt.recv().await;
        cancel.store(true, Ordering::Relaxed);
        // The guest might not answer any more.
        interrupt.recv().await;
        std::process::exit(FAILED.into());
    });
    let canceled = move || canceled.load(Ordering::Relaxed);
    let result = control::exec(&lib, vm.id, command, canceled).await?;
    if json {
        println!(
            "{}",
            json!({
                "id": vm.id,
                "exit_code": result.exit_code,
                "stdout": String::from_utf8_lossy(&result.stdout),
                "stderr": String::from_utf8_lossy(&result.stderr),
                "truncated": result.truncated,
            })
        );
    } else {
        write(io::stdout(), &result.stdout)?;
        write(io::stderr(), &result.stderr)?;
        if result.truncated {
            eprintln!("BlueVM: the output was longer than 16 MiB, so the rest is missing");
        }
    }
    Ok(result.exit_code)
}

fn write(mut to: impl Write + IsTerminal, output: &[u8]) -> io::Result<()> {
    let written = match to.is_terminal() {
        // Windows refuses anything but Unicode there.
        true => to.write_all(String::from_utf8_lossy(output).as_bytes()),
        false => to.write_all(output),
    };
    match written.and_then(|()| to.flush()) {
        // Whoever reads this has seen enough.
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        result => result,
    }
}
