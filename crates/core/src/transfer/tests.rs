use super::*;
use crate::{
    CloneOptions, CustomIso, Edit, InstallerId, SharedFolder, Uefi, Windows, firmware::Security,
    tests::sample,
};
use std::ops::ControlFlow::{Break, Continue};

const PASSWORD: Option<&str> = Some("correct horse");

struct Home {
    dir: tempfile::TempDir,
    lib: Library,
}

impl Home {
    fn new() -> Result<Self> {
        let dir = tempfile::tempdir()?;
        let lib = Library::at(dir.path().join("VMs"))?;
        Ok(Self { dir, lib })
    }
    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }
    /// An installed VM with a pattern on its disk.
    fn vm(&self, change: impl FnOnce(&mut Vm)) -> Result<Uuid> {
        let mut vm = sample();
        vm.installed = true;
        vm.disk_gib = 16;
        change(&mut vm);
        vm.version = vm.needed_version();
        let vm = self.lib.insert(vm)?;
        if let Some(uefi) = vm.uefi {
            fs::write(self.lib.dir(vm.id).join(uefi.vars_file()), "variables")?;
        }
        write(&self.lib, vm.id, 1)?;
        Ok(vm.id)
    }
    fn export(&self, id: Uuid, name: &str, password: Option<&str>) -> Result<PathBuf> {
        let path = self.path(name);
        self.lib
            .export(id, &path, password, false, |_| Continue(()))?;
        Ok(path)
    }
    fn import(&self, path: &Path, password: Option<&str>, name: Option<&str>) -> Result<Vm> {
        let file = ExportFile::open(path)?;
        self.lib
            .import(file, password, name.map(Into::into), |_| Continue(()))
    }
    /// Nothing is left of a failed attempt.
    fn check_clean(&self, vms: usize) {
        let names = |dir: &Path| -> Vec<String> {
            let entries = fs::read_dir(dir).unwrap();
            entries
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect()
        };
        assert_eq!(self.lib.list().unwrap().vms.len(), vms);
        let hidden = names(&self.lib.0);
        assert!(!hidden.iter().any(|n| n.starts_with('.')), "{hidden:?}");
        let files = names(self.dir.path());
        assert!(!files.iter().any(|n| n.ends_with(".partial")), "{files:?}");
    }
}

/// Write to several places, so that a disk has data and holes.
fn write(lib: &Library, id: Uuid, value: u8) -> Result<()> {
    let disk = lib.acquire(id)?.disk()?;
    for at in [0, 5 << 20, (16 << 30) - 512] {
        disk.write_at(at, &[value; 512])?;
    }
    disk.write_at(u64::from(value) << 25, &[value; 69_632])?;
    disk.close()
}

/// A digest of the parts of the disk that have data.
fn read(lib: &Library, id: Uuid) -> Result<Vec<u8>> {
    let disk = lib.acquire(id)?.disk()?;
    let mut all = Vec::new();
    let places = [0, 5 << 20, (16 << 30) - 512];
    for at in places.into_iter().chain((1..8).map(|v| v << 25)) {
        let mut data = vec![0; 512];
        disk.read_at(at, &mut data)?;
        all.extend([data[0], data[511]]);
    }
    disk.close()?;
    Ok(all)
}

/// All files of a VM. The key of a TPM file is always new, so its memory counts.
fn files(lib: &Library, vm: &Vm) -> Result<Vec<(String, Vec<u8>)>> {
    let mut all = Vec::new();
    for name in vm.all_files() {
        let path = lib.dir(vm.id).join(&name);
        let data = if is_tpm(&name) {
            TpmFile::open(&path)?.1.unwrap_or_default()
        } else {
            // The end of the disk is beyond what fits in memory.
            let mut data = Vec::new();
            let file = File::open(&path)?;
            disk::contents(&file, file.metadata()?.len(), |at, bytes| {
                data.extend(at.to_le_bytes());
                data.extend(bytes);
                true
            })?;
            data
        };
        all.push((name, data));
    }
    Ok(all)
}

fn text(error: anyhow::Error) -> String {
    format!("{error:#}")
}

fn complex(vm: &mut Vm) {
    vm.uefi = Some(Uefi::new(Security {
        tpm: true,
        secure_boot: true,
    }));
    vm.installer_id = InstallerId::Other;
    vm.custom_iso = Some(CustomIso {
        label: "Windows".into(),
        size_bytes: 1,
        sha256: "0".repeat(64),
    });
    vm.windows = Some(Windows::new(r"C:\private\drivers.iso".into()));
    vm.iso = r"C:\private\windows.iso".into();
    vm.network.forwards = vec!["2222:22".parse().unwrap()];
}

/// A VM with two branches of snapshots, each with its own TPM.
fn branches(home: &Home) -> Result<Uuid> {
    let id = home.vm(complex)?;
    let tpm = |value: u8| -> Result<()> {
        let lease = home.lib.acquire(id)?;
        TpmFile::open(&lease.tpm().unwrap())?
            .0
            .write(&[value; TPM_MEMORY])
    };
    tpm(1)?;
    let first = home.lib.create_snapshot(id, "First".into())?;
    write(&home.lib, id, 2)?;
    tpm(2)?;
    home.lib.create_snapshot(id, "Second".into())?;
    home.lib.restore_snapshot(id, first.id, false)?;
    write(&home.lib, id, 3)?;
    tpm(3)?;
    Ok(id)
}

#[test]
fn a_moved_vm_is_the_same() -> Result<()> {
    let (old, new) = (Home::new()?, Home::new()?);
    let id = branches(&old)?;
    let before = old.lib.get(id)?;
    let path = old.export(id, "a.bluevm", PASSWORD)?;
    let vm = new.import(&path, PASSWORD, None)?;
    assert_eq!((vm.id, &vm.name, vm.version), (id, &before.name, 5));
    assert_eq!(vm.network, before.network);
    assert!(files(&old.lib, &before)? == files(&new.lib, &vm)?);
    assert_eq!(read(&new.lib, id)?, read(&old.lib, id)?);
    // The other branch works as well.
    for home in [&old, &new] {
        let second = home.lib.get(id)?.snapshot("second")?.id;
        home.lib.restore_snapshot(id, second, true)?;
    }
    assert_eq!(read(&new.lib, id)?, read(&old.lib, id)?);
    // A backup from before comes back once the VM is gone.
    new.lib.delete(id)?;
    new.check_clean(0);
    new.import(&path, PASSWORD, None)?;
    new.check_clean(1);
    Ok(())
}

#[test]
fn a_second_copy_gets_its_own_id() -> Result<()> {
    let home = Home::new()?;
    let id = branches(&home)?;
    let path = home.export(id, "a.bluevm", PASSWORD)?;
    let error = home.import(&path, PASSWORD, None).unwrap_err();
    assert!(matches!(
        error.downcast_ref(),
        Some(InventoryError::Duplicate(_))
    ));
    home.check_clean(1);
    let copy = home.import(&path, PASSWORD, Some("Copy"))?;
    assert_ne!(copy.id, id);
    // Its first layer still names the other VM, which v0.23 does not know.
    assert_eq!((copy.version, copy.origin()), (6, id));
    assert!(files(&home.lib, &home.lib.get(id)?)? == files(&home.lib, &copy)?);
    assert_eq!(read(&home.lib, copy.id)?, read(&home.lib, id)?);

    // It stays usable, also after another round.
    let path = home.export(copy.id, "b.bluevm", PASSWORD)?;
    let third = home.import(&path, PASSWORD, Some("Third"))?;
    assert_eq!(third.origin(), id);
    let lib = &home.lib;
    for (copy, value) in [(copy.id, 4), (third.id, 5)] {
        lib.create_snapshot(copy, "More".into())?;
        write(lib, copy, value)?;
        let now = read(lib, copy)?;
        lib.compact(copy)?;
        assert_eq!(read(lib, copy)?, now);
        let first = lib.get(copy)?.snapshot("first")?.id;
        let options = CloneOptions {
            name: format!("Clone {value}"),
            ..Default::default()
        };
        let clone = lib.clone_vm(copy, options, |_| Continue(()))?;
        assert_eq!((clone.version, clone.origin()), (5, clone.id));
        assert_eq!(read(lib, clone.id)?, now);
        lib.restore_snapshot(copy, first, true)?;
        assert_eq!(read(lib, copy)?[0], 1);
        lib.create_snapshot(clone.id, "New".into())?;
        write(lib, clone.id, 6)?;
        lib.delete(copy)?;
    }
    assert_eq!(read(lib, id)?[0], 3);
    Ok(())
}

#[test]
fn without_snapshots_a_new_id_changes_nothing_else() -> Result<()> {
    let home = Home::new()?;
    let id = home.vm(|_| ())?;
    let path = home.export(id, "a.bluevm", None)?;
    let copy = home.import(&path, None, Some("Copy"))?;
    assert_ne!(copy.id, id);
    assert_eq!((copy.version, copy.origin()), (1, copy.id));
    home.lib.create_snapshot(copy.id, "First".into())?;
    write(&home.lib, copy.id, 2)?;
    assert_eq!(home.lib.get(copy.id)?.version, 2);
    Ok(())
}

#[test]
fn a_grown_disk_keeps_its_sizes() -> Result<()> {
    let (old, new) = (Home::new()?, Home::new()?);
    let id = old.vm(|_| ())?;
    old.lib.create_snapshot(id, "Small".into())?;
    let changes = crate::Changes {
        disk_gib: Some(20),
        ..Default::default()
    };
    old.lib.set_resources(id, changes)?;
    write(&old.lib, id, 2)?;
    let path = old.export(id, "a.bluevm", None)?;
    let vm = new.import(&path, None, None)?;
    assert_eq!((vm.disk_gib, vm.sizes().base), (20, 16 << 30));
    assert_eq!(read(&new.lib, id)?, read(&old.lib, id)?);
    Ok(())
}

#[test]
fn private_details_stay_here() -> Result<()> {
    let home = Home::new()?;
    let id = home.vm(complex)?;
    let docs = home.path("docs");
    fs::create_dir(&docs)?;
    let share = SharedFolder {
        name: "docs".into(),
        path: docs,
        read_only: true,
    };
    home.lib.apply(id, Edit::AddShare(share))?;
    let microphone = crate::Changes {
        microphone: Some(true),
        ..Default::default()
    };
    assert!(home.lib.set_resources(id, microphone)?.has_microphone());
    // This snapshot has memory, which only this PC can use.
    let mut lease = home.lib.acquire(id)?;
    fs::write(lease.new_state_file()?, b"BLUEVMST")?;
    lease.publish_state()?;
    lease.set_suspended(8)?;
    drop(lease);
    home.lib.create_snapshot(id, "Memory".into())?;
    let suspended = home.export(id, "a.bluevm", PASSWORD).unwrap_err();
    assert!(matches!(
        suspended.downcast_ref(),
        Some(InventoryError::Suspended)
    ));
    home.lib.discard_state(id)?;

    let path = home.export(id, "a.bluevm", PASSWORD)?;
    let data = fs::read(&path)?;
    let contains = |what: &[u8]| data.windows(what.len()).any(|w| w == what);
    assert!(!contains(b"variables") && !contains(b"Memory") && !contains(b"Windows"));
    let exported = ExportFile::open(&path)?.check(PASSWORD, |_| Continue(()))?;
    let json = serde_json::to_string(&exported.vm)?;
    assert!(
        !json.contains("private") && !json.contains("docs"),
        "{json}"
    );
    assert!(exported.vm.snapshot("memory")?.memory.is_none());
    assert_eq!(exported.vm.iso, Path::new("windows.iso"));
    // Nothing in it needs the present Windows account.
    let vm = home.import(&path, PASSWORD, Some("Copy"))?;
    assert!(vm.shares.is_empty() && vm.suspended.is_none() && !vm.microphone);
    let names = vm.all_files();
    assert!(!names.iter().any(|name| name.contains("memory")));
    home.lib.delete(vm.id)
}

#[test]
fn a_tpm_needs_a_password() -> Result<()> {
    let home = Home::new()?;
    let id = home.vm(complex)?;
    home.lib.create_snapshot(id, "With TPM".into())?;
    let error = text(home.export(id, "a.bluevm", None).unwrap_err());
    assert!(error.contains("TPM"), "{error}");
    // One in a snapshot is just as secret.
    let changes = crate::Changes {
        tpm: Some(false),
        ..Default::default()
    };
    home.lib.set_resources(id, changes)?;
    assert!(home.export(id, "a.bluevm", None).is_err());
    assert!(home.export(id, "a.bluevm", Some("")).is_err());
    let path = home.export(id, "a.bluevm", PASSWORD)?;
    assert!(ExportFile::open(&path)?.needs_password());
    for (password, expected) in [
        (None, archive::NEEDS_PASSWORD),
        (Some("wrong"), archive::WRONG_PASSWORD),
    ] {
        let error = text(home.import(&path, password, Some("Copy")).unwrap_err());
        assert_eq!(error, expected);
    }
    home.check_clean(1);
    Ok(())
}

#[test]
fn exports_need_a_vm_that_is_shut_down() -> Result<()> {
    let home = Home::new()?;
    let id = home.vm(|_| ())?;
    let lease = home.lib.acquire(id)?;
    assert!(home.export(id, "a.bluevm", None).is_err());
    drop(lease);
    let new = home.vm(|vm| {
        vm.name = "New".into();
        vm.installed = false;
    })?;
    assert!(home.export(new, "a.bluevm", None).is_err());
    let inside = home.lib.dir(id).join("a.bluevm");
    let export = |path: &Path, replace| {
        home.lib
            .export(id, path, None, replace, |_| Continue(()))
            .map_err(text)
    };
    assert!(export(&inside, true).unwrap_err().contains("library"));
    assert!(export(&home.path("missing/a.bluevm"), true).is_err());
    assert!(export(&home.path("VMs"), true).is_err());
    home.check_clean(2);

    let path = home.path("a.bluevm");
    fs::write(&path, "something else")?;
    assert!(export(&path, false).unwrap_err().contains("already exists"));
    assert_eq!(fs::read(&path)?, b"something else");
    let size = export(&path, true).unwrap();
    assert_eq!(fs::metadata(&path)?.len(), size);
    // Holes take no space.
    assert!(size < 1 << 20, "{size}");
    Ok(())
}

#[test]
fn cancel_leaves_nothing_behind() -> Result<()> {
    let home = Home::new()?;
    let id = home.vm(|_| ())?;
    let path = home.path("a.bluevm");
    let is_canceled = |e: anyhow::Error| matches!(e.downcast_ref(), Some(InventoryError::Canceled));
    for stop in 0..4 {
        let mut calls = 0;
        let error = home.lib.export(id, &path, None, false, |p| {
            assert!(p.processed <= p.total);
            calls += 1;
            let last = p.processed == p.total;
            let stop = calls > stop || stop == 3 && last;
            if stop { Break(()) } else { Continue(()) }
        });
        assert!(is_canceled(error.unwrap_err()));
        assert!(!path.exists());
        home.check_clean(1);
    }
    let path = home.export(id, "a.bluevm", None)?;
    for stop in 0..4 {
        let mut calls = 0;
        let progress = |_| {
            calls += 1;
            if calls > stop {
                Break(())
            } else {
                Continue(())
            }
        };
        let file = ExportFile::open(&path)?;
        let error = home
            .lib
            .import(file, None, Some("Copy".into()), progress)
            .unwrap_err();
        assert!(is_canceled(error));
        home.check_clean(1);
    }
    Ok(())
}

/// Write a file like `export`, with other contents.
fn forge(home: &Home, manifest: &Manifest, parts: Vec<Part>) -> Result<PathBuf> {
    let path = home.path("forged.bluevm");
    archive::write(
        File::create(&path)?,
        None,
        manifest,
        |job| {
            parts.into_iter().all(job);
            Ok(())
        },
        |_| Ok(()),
    )?;
    Ok(path)
}

fn manifest(vm: &Vm, files: &[(&str, u64)]) -> Manifest {
    Manifest {
        vm: serde_json::to_value(vm).unwrap(),
        created_utc: timestamp(),
        files: files
            .iter()
            .map(|&(name, size)| Entry {
                name: name.into(),
                size,
            })
            .collect(),
        bytes: 0,
    }
}

#[test]
fn forged_files_cannot_leave_their_place() -> Result<()> {
    let home = Home::new()?;
    let mut vm = sample();
    vm.installed = true;
    let size = u64::from(vm.disk_gib) << 30;
    let try_one = |manifest: &Manifest, parts| -> Result<Vm> {
        home.import(&forge(&home, manifest, parts)?, None, None)
    };
    for files in [
        &[][..],
        &[("disk.raw", size), ("disk.raw", size)],
        &[("disk.raw", size), (r"..\evil.exe", 1)],
        &[(r"C:\evil.exe", 1), ("disk.raw", size)],
        &[("disk.raw", size), ("vm.json", 1)],
        &[("DISK.RAW", size)],
        &[("disk.raw", size - 1)],
        &[("disk.raw", u64::MAX)],
    ] {
        let error = text(try_one(&manifest(&vm, files), Vec::new()).unwrap_err());
        assert_eq!(error, DAMAGED, "{files:?}");
        home.check_clean(0);
    }
    let good = || manifest(&vm, &[("disk.raw", size)]);
    let part = |file, at| Part {
        file,
        at,
        data: vec![1; 10],
    };
    for part in [part(1, 0), part(0, size - 9)] {
        assert!(try_one(&good(), vec![part]).is_err());
        home.check_clean(0);
    }

    // Paths and other traces of a PC never get in.
    let mut evil = good();
    evil.vm["iso"] = r"\\server\share\debian.iso".into();
    evil.vm["shares"] = serde_json::json!([
        {"name": "all", "path": r"C:\", "read_only": false}
    ]);
    let imported = try_one(&evil, Vec::new())?;
    assert_eq!(imported.iso, Path::new("debian.iso"));
    assert!(imported.shares.is_empty());
    home.lib.delete(imported.id)?;

    for (key, value) in [
        ("name", serde_json::json!("a\u{1b}[31m")),
        ("cpus", 200.into()),
        ("installed", false.into()),
        ("id", "..".into()),
        ("version", 1000.into()),
    ] {
        let mut evil = good();
        evil.vm[key] = value;
        let error = text(try_one(&evil, Vec::new()).unwrap_err());
        let expected = match key {
            "version" => "a newer version",
            _ => DAMAGED,
        };
        assert!(error.contains(expected), "{key}: {error}");
    }
    let mut evil = good();
    evil.created_utc = "\u{7}".into();
    assert!(try_one(&evil, Vec::new()).is_err());
    // It asks for more space than any drive has.
    let mut large = good();
    large.bytes = 1 << 60;
    let error = text(try_one(&large, Vec::new()).unwrap_err());
    assert!(error.contains("free"), "{error}");
    home.check_clean(0);
    Ok(())
}

#[test]
fn layers_must_fit_together() -> Result<()> {
    let home = Home::new()?;
    let id = home.vm(|_| ())?;
    home.lib.create_snapshot(id, "First".into())?;
    let vm = home.lib.get(id)?;
    let lease = home.lib.acquire(id)?;
    let (entries, bytes) = lease.contents(&vm)?;
    let mut parts = Vec::new();
    lease.read_parts(&entries, &mut |part| {
        parts.push(part);
        true
    })?;
    drop(lease);
    let manifest = |vm: &Vm| Manifest {
        vm: serde_json::to_value(vm).unwrap(),
        created_utc: timestamp(),
        files: entries.clone(),
        bytes,
    };
    let copy = |parts: &[Part]| -> Vec<Part> {
        let copy = |p: &Part| Part {
            data: p.data.clone(),
            ..*p
        };
        parts.iter().map(copy).collect()
    };
    let path = forge(&home, &manifest(&vm), copy(&parts))?;
    let good = home.import(&path, None, Some("Good"))?;
    home.lib.delete(good.id)?;
    // The layer belongs to another VM, or is not a disk at all.
    let mut other = vm.clone();
    other.id = Uuid::new_v4();
    let path = forge(&home, &manifest(&other), copy(&parts))?;
    assert!(home.import(&path, None, Some("Other")).is_err());
    parts.retain(|part| part.file == 0);
    let path = forge(&home, &manifest(&vm), parts)?;
    assert!(home.import(&path, None, Some("Empty")).is_err());
    home.check_clean(1);
    Ok(())
}

#[test]
fn a_damaged_backup_creates_nothing() -> Result<()> {
    let home = Home::new()?;
    let id = home.vm(|_| ())?;
    let path = home.export(id, "a.bluevm", None)?;
    let data = fs::read(&path)?;
    let cut = home.path("cut.bluevm");
    for end in [50, 200, data.len() / 2, data.len() - 1] {
        fs::write(&cut, &data[..end])?;
        assert!(home.import(&cut, None, Some("Copy")).is_err());
        let checked = ExportFile::open(&cut).and_then(|f| f.check(None, |_| Continue(())));
        assert!(checked.is_err());
        home.check_clean(1);
    }
    let checked = ExportFile::open(&path)?.check(None, |_| Continue(()))?;
    assert_eq!(checked.vm.id, id);
    Ok(())
}
