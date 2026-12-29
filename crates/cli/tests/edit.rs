use anyhow::Result;
use bluevm_core::{
    Disk, Library, Uuid,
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
fn vms_join_and_leave_networks() -> Result<()> {
    let home = tempfile::tempdir()?;
    let home = home.path();
    let (lib, id) = library(home)?;
    Disk::create_sparse(&lib.dir(id), 16)?;
    let vm = answer(home, &["info", "Debian"])?;
    assert!(vm.get("guest_hostname").is_none() && vm["network"].get("joined").is_none());
    answer(home, &["network", "Debian", "private", "--join", "lab"])?;
    let vm = answer(home, &["clone", "Debian", "My copy", "--network", "nat"])?;
    let joined = json!({"name": "lab", "address": "10.0.2.11"});
    assert_eq!(
        (&vm["network"]["joined"], &vm["version"]),
        (&joined, &json!(7))
    );
    assert_eq!(vm["guest_hostname"], "my-copy.internal");
    assert_eq!(vm["network_members"][0]["name"], "Debian");
    let output = run(home, &["info", "Debian"])?;
    let output = String::from_utf8(output.stdout)?;
    for line in [
        "Network    Private, in lab",
        "Address    10.0.2.10    debian.internal",
        "Reaches    10.0.2.11    my-copy.internal  (My copy)",
    ] {
        assert!(output.contains(line), "{output}");
    }

    let error = |args: &[&str]| -> Result<String> {
        let output = run(home, args)?;
        assert!(!output.status.success());
        Ok(String::from_utf8(output.stderr)?)
    };
    let output = error(&["network", "Debian", "private", "--leave"])?;
    assert!(output.contains("Enter the name of a network"), "{output}");
    let vm = answer(home, &["network", "Debian", "nat", "--leave"])?;
    assert_eq!(
        (&vm["network"], &vm["version"]),
        (&json!({"mode": "nat", "forwards": []}), &json!(1))
    );

    let vm = answer(home, &["set", "Debian", "--resume-after-sign-in", "on"])?;
    assert_eq!(vm["resume_after_sign_in"], true);
    assert!(lib.get(id)?.resume_after_sign_in);
    let output = run(home, &["info", "Debian"])?;
    assert!(String::from_utf8(output.stdout)?.contains("Resumes the VM"));
    // Both kinds of settings at once.
    let args = [
        "set",
        "Debian",
        "--cpus",
        "3",
        "--resume-after-sign-in",
        "off",
    ];
    let vm = answer(home, &args)?;
    assert_eq!(
        (&vm["cpus"], vm.get("resume_after_sign_in")),
        (&json!(3), None)
    );
    Ok(())
}

#[test]
fn stopped_vm_changes_from_the_next_start() -> Result<()> {
    let home = tempfile::tempdir()?;
    let home = home.path();
    let (lib, id) = library(home)?;
    let udp = json!({"protocol": "udp", "host": 5353, "guest": 53, "lan": false, "active": false});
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

fn change(lib: &Library, id: Uuid, change: impl Fn(&mut Value)) -> Result<()> {
    let path = lib.dir(id).join("vm.json");
    let mut vm = serde_json::from_slice(&fs::read(&path)?)?;
    change(&mut vm);
    Ok(fs::write(path, vm.to_string())?)
}

#[test]
fn a_tpm_is_only_removed_after_a_question() -> Result<()> {
    let home = tempfile::tempdir()?;
    let home = home.path();
    let (lib, id) = library(home)?;
    let failure = |args: &[&str]| -> Result<String> {
        let output = run(home, args)?;
        assert!(!output.status.success(), "{args:?}");
        Ok(String::from_utf8(output.stderr)?)
    };
    let error = failure(&["set", "Debian", "--tpm", "on"])?;
    assert!(error.contains("need UEFI firmware"), "{error}");
    change(&lib, id, |vm| {
        vm["version"] = 3.into();
        vm["uefi"] = json!({ "vars": Uuid::new_v4() });
    })?;
    let vm = answer(home, &["info", "Debian"])?;
    assert_eq!(
        (&vm["tpm"], &vm["secure_boot"]),
        (&false.into(), &false.into())
    );

    let output = run(
        home,
        &["set", "Debian", "--tpm", "on", "--secure-boot", "on"],
    )?;
    assert!(String::from_utf8(output.stderr)?.contains("0.22 and older"));
    let vm = answer(home, &["info", "Debian"])?;
    assert_eq!(
        (&vm["tpm"], &vm["secure_boot"]),
        (&true.into(), &true.into())
    );
    let has_tpm = || lib.get(id).unwrap().security().tpm;
    // There is nobody to answer the question.
    let error = failure(&["set", "Debian", "--tpm", "off"])?;
    assert!(error.contains("recovery key") && has_tpm(), "{error}");
    let error = failure(&["set", "Debian", "--tpm", "off", "--json"])?;
    assert!(error.contains("--yes") && has_tpm(), "{error}");
    let vm = answer(home, &["set", "Debian", "--tpm", "off", "--yes"])?;
    assert_eq!(
        (&vm["tpm"], &vm["secure_boot"]),
        (&false.into(), &true.into())
    );
    Ok(())
}

#[test]
fn unreadable_vms_do_not_hide_the_others() -> Result<()> {
    let home = tempfile::tempdir()?;
    let home = home.path();
    let (lib, _) = library(home)?;
    let [newer, damaged] = [(); 2].map(|()| Uuid::new_v4());
    for (id, config) in [(newer, r#"{"version":99,"name":"Future"}"#), (damaged, "{")] {
        fs::create_dir(lib.dir(id))?;
        fs::write(lib.dir(id).join("vm.json"), config)?;
    }
    let list = answer(home, &["list"])?;
    assert_eq!(list.as_array().unwrap().len(), 3);
    assert_eq!(
        (&list[0]["name"], &list[0]["error"]),
        (&"Debian".into(), &Value::Null)
    );
    let find = |id: Uuid| {
        let mut all = list.as_array().unwrap().iter();
        all.find(|vm| vm["id"] == json!(id)).unwrap()
    };
    assert_eq!(
        (&find(newer)["name"], &find(newer)["state"]),
        (&"Future".into(), &"Unreadable".into())
    );
    assert!(
        find(newer)["error"]
            .as_str()
            .unwrap()
            .contains("newer version")
    );
    assert!(
        find(damaged)["error"]
            .as_str()
            .unwrap()
            .contains("cannot read")
    );
    assert!(find(damaged)["name"].is_null());
    let output = String::from_utf8(run(home, &["list"])?.stdout)?;
    for text in ["Debian", "Future", "newer version", &damaged.to_string()] {
        assert!(output.contains(text), "{output}");
    }
    answer(home, &["info", "Debian"])?;
    for args in [
        &["info", "Future"][..],
        &["delete", "Future", "--yes"],
        &["rename", "Debian", "future"],
    ] {
        assert!(!run(home, args)?.status.success(), "{args:?}");
    }
    assert!(lib.dir(newer).join("vm.json").exists());
    Ok(())
}
