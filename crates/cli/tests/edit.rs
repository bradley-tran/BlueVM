use anyhow::Result;
use bluevm_core::{
    Library, Uuid,
    control::{self, Request},
};
use serde_json::{Value, json};
use std::{fs, path::Path, process::Command};

fn run(home: &Path, args: &[&str]) -> Result<std::process::Output> {
    Ok(Command::new(env!("CARGO_BIN_EXE_bluevm"))
        .env("BLUEVM_HOME", home)
        .current_dir(home)
        .args(args)
        .output()?)
}

fn answer(home: &Path, args: &[&str]) -> Result<Value> {
    let output = run(home, &[args, &["--json"]].concat())?;
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{args:?}: {error}");
    Ok(serde_json::from_slice(&output.stdout)?)
}

fn library(home: &Path) -> Result<(Library, Uuid)> {
    let lib = Library::at(home.join("VMs"))?;
    let id = Uuid::new_v4();
    let dir = lib.dir(id);
    fs::create_dir(&dir)?;
    let vm = json!({
        "id": id, "name": "Debian", "version": 1, "disk_gib": 16, "memory_mib": 4096,
        "iso": "unavailable.iso", "installed": true, "network": {"mode": "nat"},
    });
    fs::write(dir.join("vm.json"), vm.to_string())?;
    fs::create_dir(home.join("docs"))?;
    Ok((lib, id))
}

#[test]
fn stopped_vm_changes_from_the_next_start() -> Result<()> {
    let home = tempfile::tempdir()?;
    let home = home.path();
    let (lib, id) = library(home)?;
    let udp = json!({"protocol": "udp", "host": 5353, "guest": 53, "active": false});
    assert_eq!(
        answer(home, &["forward", "add", "debian", "5353:53/udp"])?,
        udp
    );
    answer(home, &["forward", "add", "Debian", "2222:22"])?;
    let list = answer(home, &["forward", "list", "Debian"])?;
    assert_eq!(list.as_array().unwrap().len(), 2);
    assert!(
        !run(home, &["forward", "add", "Debian", "2222:80"])?
            .status
            .success()
    );
    answer(home, &["forward", "remove", "Debian", "5353:53/udp"])?;
    assert_eq!(lib.get(id)?.network.forwards, ["2222:22".parse()?]);

    // Relative to the directory of the caller.
    let share = answer(home, &["share", "add", "Debian", "docs", "docs"])?;
    assert_eq!(share["read_only"], true);
    assert_eq!(share["active"], false);
    assert!(Path::new(share["path"].as_str().unwrap()).is_absolute());
    let share = answer(home, &["share", "set", "Debian", "Docs", "--read-write"])?;
    assert_eq!(share["read_only"], false);
    let output = run(home, &["share", "remove", "Debian", "docs"])?;
    let output = String::from_utf8(output.stdout)?;
    assert!(output.contains("from the next start"), "{output}");
    assert!(lib.get(id)?.shares.is_empty());

    answer(home, &["rename", "Debian", "Work"])?;
    let output = run(home, &["rename", "Work", "-x"])?;
    assert!(!output.status.success());
    let output = run(home, &["rename", "Work", "Debian"])?;
    let output = String::from_utf8(output.stdout)?;
    assert_eq!(output.trim(), "Renamed Work to Debian");

    let vm = answer(home, &["network", "Debian", "off"])?;
    assert_eq!(vm["network"]["forwards"][0]["host"], 2222);
    let output = run(home, &["forward", "remove", "Debian", "2222:22"])?;
    let output = String::from_utf8(output.stdout)?;
    assert!(output.contains("network is off"), "{output}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn running_vm_changes_at_once() -> Result<()> {
    let home = tempfile::tempdir()?;
    let home = home.path();
    let (lib, id) = library(home)?;
    // Like a runner, which alone writes the configuration.
    let lease = std::sync::Mutex::new(lib.acquire(id)?);
    let server = tokio::spawn(control::serve(id, move |request| {
        let Request::Edit(edit) = request else {
            return Ok(Vec::new());
        };
        let mut lease = lease.lock().unwrap();
        lease.vm = lease.vm.edited(edit, &lease.dir)?;
        lease.save()?;
        Ok(match lease.vm.shares.is_empty() {
            true => Vec::new(),
            false => b"Restart the guest.".to_vec(),
        })
    }));
    tokio::task::yield_now().await;
    let forward = answer(home, &["forward", "add", "Debian", "2222:22"])?;
    assert_eq!(forward["active"], true);
    let output = run(home, &["forward", "remove", "Debian", "1:1"])?;
    let error = String::from_utf8(output.stderr)?;
    assert!(error.contains("no forward 127.0.0.1:1"), "{error}");
    let output = run(home, &["network", "Debian", "nat", "--clear-forwards"])?;
    let output = String::from_utf8(output.stdout)?;
    assert!(output.starts_with("The change is active now."), "{output}");
    assert!(lib.get(id)?.network.forwards.is_empty());

    let output = run(home, &["share", "add", "Debian", "docs", "docs", "--json"])?;
    let share: Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(share["active"], false);
    let warning: Value = serde_json::from_slice(&output.stderr)?;
    assert_eq!(warning["warning"], "Restart the guest.");
    let renamed = answer(home, &["rename", "Debian", "Work"])?;
    assert_eq!(renamed, json!({"id": id, "name": "Work"}));
    answer(home, &["rename", "work", "Debian"])?;
    // Other settings still need a stopped VM.
    let output = run(home, &["set", "Debian", "--cpus", "2"])?;
    assert!(!output.status.success());
    server.abort();
    Ok(())
}
