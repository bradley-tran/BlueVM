use anyhow::Result;
use bluevm_core::{Disk, Library, Uuid};
use serde_json::{Value, json};
use std::{fs, process::Command};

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
