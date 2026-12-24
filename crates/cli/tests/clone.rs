use anyhow::Result;
use bluevm_core::{Disk, Library, Uuid};
use serde_json::{Value, json};
use std::{fs, process::Command};

#[test]
fn snapshot_cli_reports_contents_and_state() -> Result<()> {
    let home = tempfile::tempdir()?;
    let lib = Library::at(home.path().join("VMs"))?;
    let id = Uuid::new_v4();
    let dir = lib.dir(id);
    fs::create_dir(&dir)?;
    let vm = json!({
        "id":id, "name":"Source", "version":1, "disk_gib":16,
        "memory_mib":4096, "iso":"unavailable.iso", "installed":true
    });
    fs::write(dir.join("vm.json"), vm.to_string())?;
    Disk::create_sparse(&dir, 16)?;
    let run = |args: &[&str]| -> Result<Value> {
        let output = Command::new(env!("CARGO_BIN_EXE_bluevm"))
            .env("BLUEVM_HOME", home.path())
            .arg("snapshot")
            .args(args)
            .args(
                ["--yes", "--json"]
                    .iter()
                    .skip(usize::from(args[0] != "restore")),
            )
            .output()?;
        let error = String::from_utf8_lossy(&output.stderr);
        anyhow::ensure!(output.status.success(), "{error}");
        Ok(serde_json::from_slice(&output.stdout)?)
    };
    assert_eq!(run(&["create", "Source", "Clean"])?["name"], "Clean");
    // A suspended VM keeps its memory in the snapshot.
    let mut lease = lib.acquire(id)?;
    fs::write(lease.new_state_file()?, b"BLUEVMST")?;
    lease.publish_state()?;
    lease.set_suspended(8)?;
    drop(lease);
    assert_eq!(run(&["create", "Source", "Busy"])?["memory_bytes"], 8);
    assert!(lib.get(id)?.suspended.is_some());
    let list = run(&["list", "Source"])?;
    assert_eq!(list[0]["memory_bytes"], 8);
    assert_eq!(list[1]["memory_bytes"], Value::Null);

    let restored = run(&["restore", "Source", "clean"])?;
    assert_eq!(restored["state"], "stopped");
    assert_eq!(restored["kept"]["memory_bytes"], 8);
    let restored = run(&["restore", "Source", "Busy", "--discard-current"])?;
    assert_eq!(restored["state"], "suspended");
    assert_eq!(restored["kept"], Value::Null);
    Ok(())
}

#[test]
fn clone_cli_returns_info_and_rejects_bad_options() -> Result<()> {
    let home = tempfile::tempdir()?;
    let lib = Library::at(home.path().join("VMs"))?;
    let id = Uuid::new_v4();
    let dir = lib.dir(id);
    fs::create_dir(&dir)?;
    fs::write(
        dir.join("vm.json"),
        json!({
            "id":id, "name":"Source", "version":1, "disk_gib":16,
            "memory_mib":4096, "iso":"unavailable.iso", "installed":true
        })
        .to_string(),
    )?;
    Disk::create_sparse(&dir, 16)?;
    let snap = lib.create_snapshot(id, "Clean".into())?;
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_bluevm"))
            .env("BLUEVM_HOME", home.path())
            .args(args)
            .arg("--json")
            .output()
    };
    let result = run(&[
        "clone",
        &id.to_string(),
        "Copy",
        "--snapshot",
        "clean",
        "--cpus",
        "3",
        "--memory",
        "6144",
        "--network",
        "nat",
        "--display",
        "gpu",
        "--resolution",
        "1600x900",
        "--clipboard",
        "host-to-guest",
        "--audio",
        "on",
    ])?;
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let warning: Value =
        serde_json::from_str(std::str::from_utf8(&result.stderr)?.lines().next().unwrap())?;
    assert!(warning["warning"].as_str().unwrap().contains("SSH"));
    let vm: Value = serde_json::from_slice(&result.stdout)?;
    assert_eq!(
        vm,
        serde_json::from_slice::<Value>(&run(&["info", "Copy"])?.stdout)?
    );
    assert_eq!(vm["state"], "stopped");
    assert_eq!(vm["layer_depth"], 0);
    assert_eq!(vm["snapshot_count"], 0);
    assert_eq!(vm["cpus"], 3);
    assert_eq!(vm["memory_mib"], 6144);
    assert_eq!(vm["display"], "gpu");
    assert_eq!(vm["resolution"], "1600x900");
    assert_eq!(vm["clipboard"], "host-to-guest");
    assert_eq!(vm["network"]["mode"], "nat");
    assert_eq!(vm["audio"], "on");
    for args in [
        &[
            "clone",
            "Source",
            "copy",
            "--snapshot",
            &snap.id.to_string(),
        ][..],
        &["clone", "Source", "missing", "--snapshot", "gone"],
        &["clone", "Source", "bad", "--disk", "64"],
        &["clone", "Source", "bad", "--cpus", "9"],
        &["clone", "Source", "bad", "--memory", "0"],
    ] {
        let failed = run(args)?;
        assert!(!failed.status.success() && failed.stdout.is_empty());
    }
    Ok(())
}
