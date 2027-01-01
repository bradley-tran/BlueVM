use super::*;
use crate::{
    AudioMode, Changes, ClipboardMode, CloneOptions, CustomIso, DISK, DisplayMode, InstallerId,
    InventoryError, Network, NetworkMode, Progress, Resolution, Security, SharedFolder, Windows,
    control::{self, State},
};
use std::ops::ControlFlow::{self, Break, Continue};

fn setup() -> Result<(tempfile::TempDir, Library, Uuid)> {
    let temp = tempfile::tempdir()?;
    let lib = Library::at(temp.path().to_owned())?;
    let id = Uuid::new_v4();
    lib.insert(Vm {
        version: 1,
        id,
        name: "Debian".into(),
        cpus: 1,
        memory_mib: 2048,
        display: DisplayMode::Framebuffer,
        resolution: Resolution::Hd,
        audio: AudioMode::Off,
        microphone: false,
        clipboard: ClipboardMode::Off,
        disk_gib: 16,
        installer_id: Default::default(),
        custom_iso: None,
        iso: "unavailable.iso".into(),
        installed: true,
        network: Network::offline(),
        shares: Vec::new(),
        disc: None,
        suspended: None,
        expand: false,
        resume_after_sign_in: false,
        uefi: None,
        bios: false,
        ide: false,
        bsd: false,
        windows: None,
        storage: None,
    })?;
    Ok((temp, lib, id))
}

fn write(lib: &Library, id: Uuid, value: u8) -> Result<()> {
    let lease = lib.acquire(id)?;
    let disk = lease.disk()?;
    disk.write_at(0, &[value; 512])?;
    disk.close()
}
fn check(lib: &Library, id: Uuid, value: u8) -> Result<()> {
    let lease = lib.acquire(id)?;
    let disk = lease.disk()?;
    let mut bytes = [0; 512];
    disk.read_at(0, &mut bytes)?;
    assert_eq!(bytes, [value; 512]);
    disk.close()
}

fn options(name: &str, snapshot: Option<Uuid>) -> CloneOptions {
    CloneOptions {
        name: name.into(),
        snapshot,
        ..Default::default()
    }
}

fn proceed(_: Progress) -> ControlFlow<()> {
    Continue(())
}

#[test]
fn standalone_clone_preserves_settings_and_clears_host_bindings() -> Result<()> {
    let (_temp, lib, id) = setup()?;
    let mut lease = lib.acquire(id)?;
    lease.vm.installer_id = InstallerId::Ubuntu;
    lease.vm.network = Network {
        mode: NetworkMode::Nat,
        forwards: vec!["2345:22".parse()?],
        joined: None,
    };
    lease.vm.clipboard = ClipboardMode::GuestToHost;
    (lease.vm.audio, lease.vm.microphone) = (AudioMode::On, true);
    lease.vm.shares.push(SharedFolder {
        name: "work".into(),
        path: lease.dir.join("missing"),
        read_only: false,
    });
    lease.save()?;
    drop(lease);
    write(&lib, id, 12)?;
    let original = fs::read(lib.dir(id).join("vm.json"))?;
    let copy = lib.clone_vm(id, options("Copy", None), proceed)?;
    assert_ne!(copy.id, id);
    assert!(copy.installed && copy.storage.is_none());
    assert_eq!(
        (copy.version, copy.disk_gib, copy.cpus, copy.memory_mib),
        (1, 16, 1, 2048)
    );
    assert_eq!(copy.network, Network::default());
    assert_eq!(copy.installer_id, InstallerId::Ubuntu);
    assert_eq!(copy.clipboard, ClipboardMode::GuestToHost);
    assert!(copy.has_microphone());
    let silent = CloneOptions {
        audio: Some(AudioMode::Off),
        ..options("Silent", None)
    };
    let silent = lib.clone_vm(id, silent, proceed)?;
    assert!(!silent.microphone);
    lib.delete(silent.id)?;
    assert_eq!(copy.display, DisplayMode::Framebuffer);
    assert!(copy.shares.is_empty());
    assert_eq!(copy.iso, std::path::Path::new("unavailable.iso"));
    assert_eq!(fs::read(lib.dir(id).join("vm.json"))?, original);
    let snap = lib.create_snapshot(copy.id, "clean".into())?;
    write(&lib, copy.id, 34)?;
    check(&lib, id, 12)?;
    write(&lib, id, 56)?;
    check(&lib, copy.id, 34)?;
    lib.delete(id)?;
    lib.restore_snapshot(copy.id, snap.id, false)?;
    check(&lib, copy.id, 12)?;
    lib.delete(copy.id)
}

#[test]
fn clone_selects_one_branch_without_restoring_or_needing_consolidation() -> Result<()> {
    let (_temp, lib, id) = setup()?;
    write(&lib, id, 1)?;
    let first = lib.create_snapshot(id, "base".into())?;
    write(&lib, id, 2)?;
    let old = lib.create_snapshot(id, "other".into())?;
    write(&lib, id, 3)?;
    lib.restore_snapshot(id, first.id, false)?;
    for n in 1..MAX_DEPTH {
        write(&lib, id, 4 + n as u8)?;
        lib.create_snapshot(id, format!("s{n}"))?;
    }
    write(&lib, id, 0)?;
    let before = fs::read(lib.dir(id).join("vm.json"))?;
    let active = lib.clone_vm(id, options("Active", None), proceed)?;
    let base = lib.clone_vm(id, options("Base", Some(first.id)), proceed)?;
    let branch = lib.clone_vm(
        id,
        CloneOptions {
            cpus: Some(4),
            memory_mib: Some(6144),
            resolution: Some(Resolution::FullHd),
            display: Some(DisplayMode::Gpu),
            audio: Some(AudioMode::On),
            clipboard: Some(ClipboardMode::HostToGuest),
            network: Some(NetworkMode::Nat),
            ..options("Branch", Some(old.id))
        },
        proceed,
    )?;
    assert_eq!(
        (
            branch.cpus,
            branch.memory_mib,
            branch.display,
            branch.resolution
        ),
        (4, 6144, DisplayMode::Gpu, Resolution::FullHd)
    );
    assert_eq!(
        (branch.audio, branch.clipboard, branch.network.mode),
        (AudioMode::On, ClipboardMode::HostToGuest, NetworkMode::Nat)
    );
    for (copy, expected) in [(&active, 0), (&base, 1), (&branch, 2)] {
        assert!(copy.storage.is_none());
        check(&lib, copy.id, expected)?;
    }
    lib.delete(active.id)?;
    check(&lib, id, 0)?;
    assert_eq!(fs::read(lib.dir(id).join("vm.json"))?, before);
    let head = lib.get(id)?.active().last().copied().unwrap();
    fs::remove_file(lib.dir(id).join(disk::filename(head)))?;
    assert!(lib.clone_vm(id, options("Broken", None), proceed).is_err());
    let rescued = lib.clone_vm(id, options("Rescued", Some(old.id)), proceed)?;
    check(&lib, rescued.id, 2)
}

#[test]
fn clone_holds_source_lease_and_publishes_only_after_last_callback() -> Result<()> {
    let (temp, lib, id) = setup()?;
    write(&lib, id, 7)?;
    let assert_clean = || {
        assert!(!lib.busy(id));
        assert!(fs::read_dir(temp.path()).unwrap().all(|f| {
            !f.unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".cloning-")
        }));
    };
    for at_end in [false, true] {
        let mut previous = None;
        let error = lib
            .clone_vm(id, options("Canceled", None), |p| {
                assert_eq!(p.total, 16 << 30);
                assert!(previous.map_or(p.processed == 0, |n| n < p.processed));
                previous = Some(p.processed);
                if p.processed != 0 && (!at_end || p.processed == p.total) {
                    assert!(lib.busy(id));
                    assert!(lib.delete(id).is_err());
                    assert_eq!(lib.list().unwrap().vms.len(), 1);
                    return Break(());
                }
                Continue(())
            })
            .unwrap_err();
        assert!(matches!(
            error.downcast_ref(),
            Some(InventoryError::Canceled)
        ));
        assert_clean();
    }
    let error = lib
        .clone_vm(id, options("Race", None), |p| {
            if p.processed == p.total {
                let mut winner = lib.get(id).unwrap();
                winner.id = Uuid::new_v4();
                winner.name = "race".into();
                lib.insert(winner).unwrap();
            }
            Continue(())
        })
        .unwrap_err();
    assert!(matches!(
        error.downcast_ref(),
        Some(InventoryError::Duplicate(_))
    ));
    assert_clean();
    check(&lib, lib.find("race")?.id, 0)?;
    check(&lib, id, 7)
}

#[test]
fn clone_rejects_invalid_sources_and_options_before_copying() -> Result<()> {
    let (_temp, lib, id) = setup()?;
    let reject = |o| assert!(lib.clone_vm(id, o, |_| panic!("unexpected copy")).is_err());
    reject(options("deBIan", None));
    reject(options(" invalid", None));
    reject(options("Copy", Some(Uuid::new_v4())));
    reject(CloneOptions {
        cpus: Some(9),
        ..options("Copy", None)
    });
    let mut lease = lib.acquire(id)?;
    reject(options("Copy", None));
    lease.vm.installed = false;
    lease.save()?;
    drop(lease);
    reject(options("Copy", None));
    assert_eq!(lib.list()?.vms.len(), 1);
    Ok(())
}

#[test]
fn rollback_preserves_branches_and_settings() -> Result<()> {
    let (_temp, lib, id) = setup()?;
    write(&lib, id, 1)?;
    let a = lib.create_snapshot(id, "A".into())?;
    assert_eq!(lib.get(id)?.version, 2);
    assert!(lib.create_snapshot(id, "a".into()).is_err());
    assert!(lib.create_snapshot(id, Uuid::new_v4().to_string()).is_err());
    write(&lib, id, 2)?;
    let b = lib.create_snapshot(id, "B".into())?;
    write(&lib, id, 3)?;
    let changes = Changes {
        cpus: Some(3),
        display: Some(DisplayMode::Gpu),
        resolution: Some(Resolution::FullHd),
        audio: Some(AudioMode::On),
        clipboard: Some(ClipboardMode::Bidirectional),
        ..Default::default()
    };
    lib.set_resources(id, changes)?;
    let keep = lib.restore_snapshot(id, a.id, true)?.unwrap();
    check(&lib, id, 1)?;
    write(&lib, id, 4)?;
    let vm = lib.get(id)?;
    assert_eq!(vm.snapshot("b")?.id, b.id);
    assert_eq!(vm.snapshot(&keep.id.to_string())?.id, keep.id);
    assert_eq!(vm.snapshots()[0].id, keep.id);
    assert_eq!(
        (vm.cpus, vm.display, vm.resolution, vm.audio, vm.clipboard),
        (
            3,
            DisplayMode::Gpu,
            Resolution::FullHd,
            AudioMode::On,
            ClipboardMode::Bidirectional,
        )
    );
    assert!(lib.restore_snapshot(id, b.id, false)?.is_none());
    check(&lib, id, 2)?;
    lib.delete_snapshot(id, b.id)?;
    assert!(lib.restore_snapshot(id, b.id, false).is_err());
    lib.restore_snapshot(id, keep.id, false)?;
    check(&lib, id, 3)?;
    lib.compact(id)?;
    assert_eq!(lib.get(id)?.depth(), 1);
    check(&lib, id, 3)?;
    lib.delete_snapshot(id, keep.id)?;
    let vm = lib.get(id)?;
    assert_eq!(vm.files().len(), 1);
    assert_eq!(vm.snapshots().len(), 1);
    lib.restore_snapshot(id, a.id, false)?;
    check(&lib, id, 1)?;
    lib.delete_snapshot(id, a.id)?;
    assert!(lib.get(id)?.snapshots().is_empty());
    lib.delete(id)?;
    Ok(())
}

#[test]
fn failed_publication_and_unexpected_files_preserve_the_disk() -> Result<()> {
    let (_temp, lib, id) = setup()?;
    let dir = lib.dir(id);
    write(&lib, id, 5)?;
    // Force a metadata publication failure after a child has been created.
    fs::create_dir(dir.join("vm.tmp"))?;
    assert!(lib.create_snapshot(id, "first".into()).is_err());
    assert_eq!(lib.get(id)?.version, 1);
    assert!(
        fs::read_dir(&dir)?.all(|e| !e.unwrap().path().extension().is_some_and(|s| s == "vhdx"))
    );
    fs::remove_dir(dir.join("vm.tmp"))?;
    check(&lib, id, 5)?;
    let a = lib.create_snapshot(id, "first".into())?;
    write(&lib, id, 6)?;
    fs::create_dir(dir.join("vm.tmp"))?;
    assert!(lib.restore_snapshot(id, a.id, false).is_err());
    fs::remove_dir(dir.join("vm.tmp"))?;
    check(&lib, id, 6)?;
    // An orphan left by an interrupted operation must never be adopted
    // or deleted solely because it has a plausible file name.
    let extra = dir.join(disk::filename(Uuid::new_v4()));
    fs::write(&extra, b"unknown")?;
    lib.restore_snapshot(id, a.id, true)?;
    check(&lib, id, 5)?;
    assert!(lib.delete(id).is_err());
    assert_eq!(fs::read(extra)?, b"unknown");
    assert!(dir.join(DISK).exists());
    Ok(())
}

#[tokio::test]
async fn requires_stopped_installed_vm() -> Result<()> {
    let (_temp, lib, id) = setup()?;
    let mut lease = lib.acquire(id)?;
    assert_eq!(control::state(&lib, id).await, State::Busy);
    assert!(lib.create_snapshot(id, "bad".into()).is_err());
    assert!(lib.restore_snapshot(id, id, true).is_err());
    assert!(lib.delete_snapshot(id, id).is_err());
    assert!(lib.compact(id).is_err());
    lease.vm.installed = false;
    lease.save()?;
    drop(lease);
    assert_eq!(control::state(&lib, id).await, State::Stopped);
    assert!(lib.create_snapshot(id, "bad".into()).is_err());
    Ok(())
}

#[test]
fn depth_limit_and_missing_parent() -> Result<()> {
    let (_temp, lib, id) = setup()?;
    let first = lib.create_snapshot(id, "base".into())?;
    for n in 1..MAX_DEPTH {
        write(&lib, id, n as u8)?;
        lib.create_snapshot(id, format!("s{n}"))?;
    }
    assert!(lib.create_snapshot(id, "too deep".into()).is_err());
    assert!(lib.restore_snapshot(id, first.id, true).is_err());
    assert_eq!(lib.get(id)?.depth(), MAX_DEPTH);
    lib.compact(id)?;
    check(&lib, id, (MAX_DEPTH - 1) as u8)?;
    lib.create_snapshot(id, "after".into())?;
    let vm = lib.get(id)?;
    let mut broken = vm.storage.clone().unwrap();
    broken.active.push(broken.active[0]);
    assert!(broken.validate(None).is_err());
    let path = lib.dir(id).join(disk::filename(vm.active()[0]));
    fs::remove_file(&path)?;
    assert!(lib.acquire(id)?.disk().is_err());
    assert!(!path.exists());
    Ok(())
}

#[test]
fn installer_survives_snapshot_operations_and_legacy_v2_defaults_to_debian() -> Result<()> {
    let (_temp, lib, id) = setup()?;
    let mut lease = lib.acquire(id)?;
    lease.vm.installer_id = InstallerId::Ubuntu;
    lease.save()?;
    drop(lease);
    let snap = lib.create_snapshot(id, "before update".into())?;
    lib.restore_snapshot(id, snap.id, true)?;
    let vm = lib.get(id)?;
    assert_eq!(vm.version, 2);
    assert_eq!(vm.installer_id, InstallerId::Ubuntu);
    let mut legacy = serde_json::to_value(&vm)?;
    legacy.as_object_mut().unwrap().remove("installer_id");
    let vm: Vm = serde_json::from_value(legacy)?;
    vm.validate()?;
    assert_eq!(vm.installer_id, InstallerId::Debian);
    assert_eq!(vm.snapshots().len(), 2);
    Ok(())
}

/// Suspend a VM with this in its memory.
fn suspend(lib: &Library, id: Uuid, memory: &str) -> Result<()> {
    let mut lease = lib.acquire(id)?;
    fs::write(lease.new_state_file()?, memory)?;
    lease.publish_state()?;
    lease.set_suspended(memory.len() as u64)
}

/// Resume a VM, and return what it had in its memory.
fn resume(lib: &Library, id: Uuid) -> Result<Option<String>> {
    let mut lease = lib.acquire(id)?;
    let Some(path) = lease.saved_state()? else {
        return Ok(None);
    };
    let memory = fs::read_to_string(path)?;
    lease.use_state()?;
    Ok(Some(memory))
}

/// Everything in the folder is known, and nothing that is known is missing.
fn check_files(lib: &Library, id: Uuid) -> Result<()> {
    let mut expected = lib.get(id)?.files();
    expected.extend([DISK, "vm.json", "run.lock"].map(String::from));
    let found = fs::read_dir(lib.dir(id))?
        .map(|e| Ok(e?.file_name().to_string_lossy().into_owned()))
        .filter(|name| !matches!(name, Ok(n) if n == "resumed.txt"));
    assert_eq!(found.collect::<Result<HashSet<_>>>()?, expected);
    Ok(())
}

#[test]
fn memory_goes_along_with_its_disk() -> Result<()> {
    let (_temp, lib, id) = setup()?;
    write(&lib, id, 1)?;
    suspend(&lib, id, "one")?;
    let one = lib.create_snapshot(id, "one".into())?;
    assert_eq!(one.memory.as_ref().unwrap().bytes, 3);
    // Two snapshots of the same moment share the file.
    let twin = lib.create_snapshot(id, "twin".into())?;
    assert_eq!(twin.memory, one.memory);
    check_files(&lib, id)?;
    assert_eq!(lib.get(id)?.files().len(), 2 + 1);
    assert_eq!(resume(&lib, id)?.as_deref(), Some("one"));
    assert_eq!(resume(&lib, id)?, None);

    write(&lib, id, 2)?;
    let off = lib.create_snapshot(id, "off".into())?;
    assert!(off.memory.is_none());
    write(&lib, id, 3)?;
    suspend(&lib, id, "three")?;
    // The current state goes into a snapshot, with its memory.
    let three = lib.restore_snapshot(id, one.id, true)?.unwrap();
    check_files(&lib, id)?;
    let vm = lib.get(id)?;
    let suspended = vm.suspended.clone().unwrap();
    assert_eq!(
        (suspended.bytes, suspended.created_utc),
        (3, one.created_utc)
    );
    assert_eq!(resume(&lib, id)?.as_deref(), Some("one"));
    check(&lib, id, 1)?;

    // As often as needed, also from one snapshot straight to another.
    for _ in 0..2 {
        write(&lib, id, 9)?;
        lib.restore_snapshot(id, off.id, false)?;
        assert_eq!(resume(&lib, id)?, None);
        check(&lib, id, 2)?;
        lib.restore_snapshot(id, one.id, false)?;
        lib.restore_snapshot(id, three.id, false)?;
        assert_eq!(resume(&lib, id)?.as_deref(), Some("three"));
        check(&lib, id, 3)?;
        check_files(&lib, id)?;
    }

    // The file goes away with its last user, which can be the VM itself.
    lib.delete_snapshot(id, one.id)?;
    lib.restore_snapshot(id, twin.id, false)?;
    lib.delete_snapshot(id, twin.id)?;
    check_files(&lib, id)?;
    lib.compact(id)?;
    assert_eq!(lib.get(id)?.depth(), 1);
    assert_eq!(resume(&lib, id)?.as_deref(), Some("one"));
    check_files(&lib, id)?;
    check(&lib, id, 1)?;
    lib.restore_snapshot(id, three.id, false)?;
    lib.discard_state(id)?;
    check_files(&lib, id)?;
    check(&lib, id, 3)?;
    lib.restore_snapshot(id, three.id, false)?;
    lib.delete(id)?;
    assert!(!lib.dir(id).exists());
    Ok(())
}

#[test]
fn memory_brings_back_its_settings() -> Result<()> {
    let (_temp, lib, id) = setup()?;
    suspend(&lib, id, "x")?;
    let snapshot = lib.create_snapshot(id, "small".into())?;
    lib.discard_state(id)?;
    assert!(lib.get(id)?.restored_settings(&snapshot).is_empty());
    let mut lease = lib.acquire(id)?;
    lease.vm.cpus = 4;
    lease.vm.memory_mib = 4096;
    lease.vm.clipboard = ClipboardMode::Bidirectional;
    (lease.vm.audio, lease.vm.microphone) = (AudioMode::On, true);
    lease.vm.network = Network {
        mode: NetworkMode::Nat,
        forwards: vec!["2222:22".parse()?],
        joined: None,
    };
    lease.vm.shares.push(SharedFolder {
        name: "docs".into(),
        path: lease.dir.clone(),
        read_only: true,
    });
    lease.save()?;
    drop(lease);
    let larger = Changes {
        disk_gib: Some(32),
        ..Default::default()
    };
    lib.set_resources(id, larger)?;
    let vm = lib.get(id)?;
    assert_eq!(
        vm.restored_settings(&snapshot),
        [
            "vCPUs: 4 → 1",
            "Memory: 4096 MiB → 2048 MiB",
            "Audio: On → Off",
            "Microphone: on → off",
            "Clipboard: Bidirectional → Off",
            "Network: NAT → Off",
        ]
    );
    let kept = lib.restore_snapshot(id, snapshot.id, true)?.unwrap();
    let restored = lib.get(id)?;
    assert_eq!((restored.cpus, restored.memory_mib), (1, 2048));
    assert_eq!(restored.clipboard, ClipboardMode::Off);
    assert!(!restored.microphone);
    assert_eq!(restored.network.mode, NetworkMode::Off);
    // What the user opens to the guest does not come back or go away.
    assert_eq!(restored.network.forwards, vm.network.forwards);
    assert_eq!(restored.shares, vm.shares);
    assert_eq!(restored.disk_gib, 32);
    // A snapshot of the disk leaves the settings alone.
    assert!(vm.restored_settings(&kept).is_empty());
    lib.restore_snapshot(id, kept.id, false)?;
    assert_eq!(lib.get(id)?.cpus, 1);
    Ok(())
}

/// Every way to fail leaves the VM and its folder as they were.
#[test]
fn failed_changes_keep_the_memory_usable() -> Result<()> {
    let (_temp, lib, id) = setup()?;
    let dir = lib.dir(id);
    write(&lib, id, 1)?;
    suspend(&lib, id, "one")?;
    let block = dir.join("vm.tmp");
    let attempt = |change: &dyn Fn() -> Result<()>| -> Result<()> {
        let before = fs::read(dir.join("vm.json"))?;
        fs::create_dir(&block)?;
        assert!(change().is_err());
        fs::remove_dir(&block)?;
        assert_eq!(fs::read(dir.join("vm.json"))?, before);
        check_files(&lib, id)
    };
    attempt(&|| lib.create_snapshot(id, "a".into()).map(drop))?;
    assert!(lib.create_snapshot(id, "-bad".into()).is_err());
    let one = lib.create_snapshot(id, "one".into())?;
    assert!(lib.create_snapshot(id, "ONE".into()).is_err());
    lib.create_snapshot(id, "deeper".into())?;
    attempt(&|| lib.restore_snapshot(id, one.id, true).map(drop))?;
    attempt(&|| lib.restore_snapshot(id, one.id, false).map(drop))?;
    attempt(&|| lib.compact(id))?;
    attempt(&|| lib.delete_snapshot(id, one.id))?;
    attempt(&|| lib.discard_state(id))?;
    attempt(&|| resume(&lib, id).map(drop))?;
    assert_eq!(resume(&lib, id)?.as_deref(), Some("one"));

    // A state that no longer fits its disk does not get into a snapshot.
    write(&lib, id, 2)?;
    suspend(&lib, id, "two")?;
    std::thread::sleep(std::time::Duration::from_millis(20));
    write(&lib, id, 3)?;
    for result in [
        lib.create_snapshot(id, "two".into()).map(drop),
        lib.restore_snapshot(id, one.id, true).map(drop),
        lib.compact(id),
    ] {
        let error = result.unwrap_err().to_string();
        assert!(error.contains("disk has changed"), "{error}");
    }

    // Without its memory a snapshot still has its disk.
    let memory = dir.join(one.memory.as_ref().unwrap().file());
    fs::write(&memory, b"")?;
    let error = lib.check_restore(id, one.id, false).unwrap_err();
    assert!(error.to_string().contains("Clone the snapshot"), "{error}");
    assert!(lib.restore_snapshot(id, one.id, false).is_err());
    fs::write(&memory, b"one")?;
    lib.check_restore(id, one.id, true)?;
    lib.restore_snapshot(id, one.id, false)?;
    assert_eq!(resume(&lib, id)?.as_deref(), Some("one"));
    check(&lib, id, 1)?;
    let clone = lib.clone_vm(id, options("Copy", Some(one.id)), proceed)?;
    assert!(clone.suspended.is_none());
    check(&lib, clone.id, 1)
}

/// What a power cut can leave behind once a restored guest runs.
#[test]
fn restored_memory_is_used_once_per_restore() -> Result<()> {
    let (_temp, lib, id) = setup()?;
    suspend(&lib, id, "x")?;
    let snapshot = lib.create_snapshot(id, "x".into())?;
    let old = fs::read(lib.dir(id).join("vm.json"))?;
    assert!(resume(&lib, id)?.is_some());
    fs::write(lib.dir(id).join("vm.json"), old)?;
    assert!(lib.get(id)?.suspended.is_some());
    // Nor does the used state get into another snapshot.
    let disk = lib.create_snapshot(id, "y".into())?;
    assert!(disk.memory.is_none());
    assert_eq!(resume(&lib, id)?, None);
    lib.restore_snapshot(id, snapshot.id, false)?;
    assert!(resume(&lib, id)?.is_some());
    Ok(())
}

/// Give the VM UEFI firmware with these variables.
fn use_uefi(lib: &Library, id: Uuid, vars: &str) -> Result<()> {
    let mut lease = lib.acquire(id)?;
    let uefi = Uefi::new(Default::default());
    fs::write(lease.dir.join(uefi.vars_file()), vars)?;
    lease.vm.uefi = Some(uefi);
    lease.vm.version = 3;
    lease.save()
}
fn vars(lib: &Library, id: Uuid) -> Result<String> {
    let path = lib.acquire(id)?.vars().context("no UEFI firmware")?;
    Ok(fs::read_to_string(path)?)
}
fn set_vars(lib: &Library, id: Uuid, vars: &str) -> Result<()> {
    let path = lib.acquire(id)?.vars().context("no UEFI firmware")?;
    Ok(fs::write(path, vars)?)
}

#[test]
fn uefi_variables_go_along_with_the_disk() -> Result<()> {
    let (_temp, lib, id) = setup()?;
    use_uefi(&lib, id, "one")?;
    write(&lib, id, 1)?;
    check_files(&lib, id)?;
    let one = lib.create_snapshot(id, "one".into())?;
    assert_eq!(lib.get(id)?.version, 3);
    assert_eq!(vars(&lib, id)?, "one");
    set_vars(&lib, id, "two")?;
    write(&lib, id, 2)?;
    suspend(&lib, id, "memory")?;
    let two = lib.create_snapshot(id, "two".into())?;
    set_vars(&lib, id, "three")?;
    check_files(&lib, id)?;
    for (snapshot, value, content) in [(&two, 2, "two"), (&one, 1, "one"), (&two, 2, "two")] {
        lib.restore_snapshot(id, snapshot.id, false)?;
        assert_eq!(vars(&lib, id)?, content);
        assert_eq!(resume(&lib, id)?.is_some(), value == 2);
        check(&lib, id, value)?;
        set_vars(&lib, id, "changed")?;
        check_files(&lib, id)?;
    }

    // Consolidating changes neither the variables nor their file.
    let file = lib.acquire(id)?.vars();
    lib.compact(id)?;
    assert_eq!(lib.acquire(id)?.vars(), file);
    assert_eq!(vars(&lib, id)?, "changed");
    check_files(&lib, id)?;

    let copy = lib.clone_vm(id, options("Copy", None), proceed)?;
    let old = lib.clone_vm(id, options("Old", Some(two.id)), proceed)?;
    for (vm, content) in [(&copy, "changed"), (&old, "two")] {
        assert_eq!((vm.version, vm.firmware()), (3, crate::Firmware::Uefi));
        assert_eq!(vars(&lib, vm.id)?, content);
        check_files(&lib, vm.id)?;
    }
    set_vars(&lib, copy.id, "own")?;
    assert_eq!(vars(&lib, id)?, "changed");
    lib.delete(copy.id)?;
    lib.delete_snapshot(id, one.id)?;
    check_files(&lib, id)?;
    lib.delete(id)
}

#[test]
fn failures_leave_no_uefi_variables_behind() -> Result<()> {
    let (temp, lib, id) = setup()?;
    use_uefi(&lib, id, "vars")?;
    let one = lib.create_snapshot(id, "one".into())?;
    let block = lib.dir(id).join("vm.tmp");
    fs::create_dir(&block)?;
    assert!(lib.create_snapshot(id, "two".into()).is_err());
    assert!(lib.restore_snapshot(id, one.id, true).is_err());
    fs::remove_dir(&block)?;
    check_files(&lib, id)?;
    let last = |p: Progress| {
        if p.processed == p.total {
            Break(())
        } else {
            Continue(())
        }
    };
    assert!(lib.clone_vm(id, options("Copy", None), last).is_err());
    let entries = fs::read_dir(temp.path())?.map(|e| Ok(e?.file_name()));
    let mut entries = entries.collect::<Result<Vec<_>>>()?;
    entries.sort();
    assert_eq!(entries, [id.to_string().as_str(), "inventory.lock"]);

    // Without the file, only the disk is left of the VM.
    fs::remove_file(lib.acquire(id)?.vars().unwrap())?;
    for result in [
        lib.create_snapshot(id, "two".into()).map(drop),
        lib.clone_vm(id, options("Copy", None), proceed).map(drop),
    ] {
        let error = format!("{:#}", result.unwrap_err());
        assert!(error.contains("UEFI variables"), "{error}");
    }
    lib.restore_snapshot(id, one.id, false)?;
    assert_eq!(vars(&lib, id)?, "vars");
    lib.delete(id)
}

fn turn(lib: &Library, id: Uuid, tpm: Option<bool>, secure_boot: Option<bool>) -> Result<Vm> {
    let changes = Changes {
        tpm,
        secure_boot,
        ..Default::default()
    };
    lib.set_resources(id, changes)
}
/// Let the TPM of a VM remember this, and return what it remembered.
fn use_tpm(lib: &Library, id: Uuid, value: u8) -> Result<Option<u8>> {
    let path = lib.acquire(id)?.tpm().context("no TPM")?;
    let (mut file, memory) = crate::TpmFile::open(&path)?;
    file.write(&[value; crate::TPM_MEMORY])?;
    Ok(memory.map(|memory| memory[0]))
}

#[test]
fn a_tpm_goes_along_with_the_disk() -> Result<()> {
    let (_temp, lib, id) = setup()?;
    let error = turn(&lib, id, Some(true), None).unwrap_err().to_string();
    assert_eq!(error, crate::SECURITY_NEEDS_UEFI);
    use_uefi(&lib, id, "vars")?;
    let none = lib.create_snapshot(id, "none".into())?;
    let vm = turn(&lib, id, Some(true), None)?;
    assert_eq!((vm.version, vm.security().tpm), (5, true));
    assert_eq!(use_tpm(&lib, id, 1)?, None);
    write(&lib, id, 1)?;
    let one = lib.create_snapshot(id, "one".into())?;
    assert_eq!(use_tpm(&lib, id, 2)?, Some(1));
    check_files(&lib, id)?;
    let copy = lib.clone_vm(id, options("Copy", None), proceed)?;
    let old = lib.clone_vm(id, options("Old", Some(one.id)), proceed)?;
    let direct = lib.clone_vm(id, options("None", Some(none.id)), proceed)?;
    assert_eq!((copy.version, old.version, direct.version), (5, 5, 3));
    assert_eq!(use_tpm(&lib, copy.id, 9)?, Some(2));
    assert_eq!(use_tpm(&lib, old.id, 9)?, Some(1));
    assert!(use_tpm(&lib, direct.id, 9).is_err());

    // A restored snapshot also brings its TPM back, or none.
    lib.restore_snapshot(id, one.id, false)?;
    assert_eq!(use_tpm(&lib, id, 3)?, Some(1));
    let vm = lib.get(id)?;
    assert_eq!(vm.restored_settings(&one), [""; 0]);
    assert_eq!(vm.restored_settings(&none), ["TPM: on → off"]);
    lib.restore_snapshot(id, none.id, false)?;
    let vm = lib.get(id)?;
    assert_eq!((vm.version, vm.security().tpm), (5, false));
    assert_eq!(vm.restored_settings(&one), ["TPM: off → on"]);
    lib.restore_snapshot(id, one.id, false)?;
    check_files(&lib, id)?;

    // Off and on is a new TPM. The snapshot keeps its own.
    turn(&lib, id, Some(false), Some(true))?;
    check_files(&lib, id)?;
    turn(&lib, id, Some(true), None)?;
    assert_eq!(use_tpm(&lib, id, 4)?, None);
    // The same setting again changes nothing.
    turn(&lib, id, Some(true), Some(true))?;
    assert_eq!(use_tpm(&lib, id, 5)?, Some(4));
    lib.restore_snapshot(id, one.id, false)?;
    assert_eq!(use_tpm(&lib, id, 5)?, Some(1));

    // Older versions can read the VM again once nothing needs a newer one.
    turn(&lib, id, Some(false), Some(false))?;
    assert_eq!(lib.get(id)?.version, 5);
    lib.delete_snapshot(id, one.id)?;
    assert_eq!(lib.get(id)?.version, 3);
    check_files(&lib, id)?;
    for id in [id, copy.id, old.id, direct.id] {
        lib.delete(id)?;
    }
    Ok(())
}

#[test]
fn failures_keep_the_tpm() -> Result<()> {
    let (_temp, lib, id) = setup()?;
    use_uefi(&lib, id, "vars")?;
    let block = lib.dir(id).join("vm.tmp");
    fs::create_dir(&block)?;
    assert!(turn(&lib, id, Some(true), None).is_err());
    fs::remove_dir(&block)?;
    check_files(&lib, id)?;
    turn(&lib, id, Some(true), None)?;
    use_tpm(&lib, id, 1)?;
    fs::create_dir(&block)?;
    assert!(turn(&lib, id, Some(false), None).is_err());
    fs::remove_dir(&block)?;
    assert_eq!(use_tpm(&lib, id, 2)?, Some(1));
    fs::remove_file(lib.acquire(id)?.tpm().unwrap())?;
    let error = format!("{:#}", lib.create_snapshot(id, "s".into()).unwrap_err());
    assert!(error.contains("TPM"), "{error}");
    // There is a way out.
    turn(&lib, id, Some(false), None)?;
    lib.delete(id)
}

/// Version 0.20 and older must not start such a VM without its firmware.
#[test]
fn configuration_version_belongs_to_the_firmware() -> Result<()> {
    let (_temp, lib, id) = setup()?;
    lib.create_snapshot(id, "direct".into())?;
    let direct = lib.get(id)?;
    let uefi = |vm: &Vm| {
        let mut vm = vm.clone();
        vm.uefi = Some(Uefi::new(Default::default()));
        vm
    };
    assert!(uefi(&direct).validate().is_err());
    let mut mixed = uefi(&direct);
    mixed.version = 3;
    assert!(mixed.validate().is_err());
    let snapshot = |vm: &mut Vm, uefi| vm.storage.as_mut().unwrap().snapshots[0].uefi = uefi;
    let own = mixed.uefi;
    snapshot(&mut mixed, own);
    assert!(mixed.validate().is_err());
    snapshot(&mut mixed, Some(Uefi::new(Default::default())));
    mixed.validate()?;
    // Each state has its own TPM.
    let secure = Security {
        tpm: true,
        secure_boot: true,
    };
    let mut safe = mixed.clone();
    safe.uefi = Some(Uefi::new(secure));
    assert!(safe.validate().is_err());
    safe.version = 5;
    safe.validate()?;
    let mut shared = Uefi::new(secure);
    shared.tpm = safe.uefi.unwrap().tpm;
    snapshot(&mut safe, Some(shared));
    assert!(safe.validate().is_err());
    mixed.storage = None;
    mixed.validate()?;
    let json = serde_json::to_value(&mixed)?;
    assert_eq!(
        json["uefi"],
        serde_json::json!({"vars": mixed.uefi.unwrap().vars})
    );
    for version in [1, 2, 4] {
        mixed.version = version;
        assert!(mixed.validate().is_err());
    }
    let mut old = direct.clone();
    old.version = 3;
    assert!(old.validate().is_err());
    Ok(())
}

/// Version 0.21 and older must not start such a VM without its SATA disk.
#[test]
fn windows_has_its_own_configuration_version() -> Result<()> {
    let (_temp, lib, id) = setup()?;
    let mut lease = lib.edit(id)?;
    let mut vm = lease.vm.clone();
    vm.windows = Some(Windows::new("drivers.iso".into()));
    vm.installer_id = InstallerId::Other;
    vm.custom_iso = Some(CustomIso {
        label: "Windows 11".into(),
        size_bytes: 1,
        sha256: String::new(),
    });
    vm.version = 4;
    assert!(vm.validate().is_err());
    vm.uefi = Some(Uefi::new(Default::default()));
    vm.validate()?;
    vm.version = 3;
    assert!(vm.validate().is_err());
    vm.version = 4;
    let json = serde_json::to_value(&vm)?;
    assert_eq!(
        json["windows"],
        serde_json::json!({"drivers": "drivers.iso"})
    );
    fs::write(lease.dir.join(vm.uefi.unwrap().vars_file()), b"variables")?;
    lease.commit(vm)?;
    drop(lease);

    // The state of a snapshot can be older than the tools in the guest.
    let snapshot = lib.create_snapshot(id, "new".into())?;
    let ready = |lib: &Library, id| lib.get(id).map(|vm| vm.windows.unwrap().ready);
    let mut lease = lib.edit(id)?;
    lease.vm.windows.as_mut().unwrap().ready = true;
    lease.save()?;
    drop(lease);
    let clone = |name: &str, snapshot| {
        let options = CloneOptions {
            name: name.into(),
            snapshot,
            ..Default::default()
        };
        lib.clone_vm(id, options, |_| Continue(()))
    };
    let now = clone("now", None)?;
    let then = clone("then", Some(snapshot.id))?;
    assert_eq!((now.version, now.guest_name()), (4, "Windows 11"));
    assert!(ready(&lib, now.id)? && !ready(&lib, then.id)? && ready(&lib, id)?);
    lib.restore_snapshot(id, snapshot.id, false)?;
    assert!(!ready(&lib, id)?);
    Ok(())
}

#[test]
fn configuration_without_memory_stays_as_it_was() -> Result<()> {
    let (_temp, lib, id) = setup()?;
    lib.create_snapshot(id, "disk".into())?;
    let snapshot = |id| -> Result<serde_json::Value> {
        let vm = serde_json::to_value(lib.get(id)?)?;
        Ok(vm["storage"]["snapshots"][0].clone())
    };
    let keys = |value: &serde_json::Value| -> Vec<String> {
        value.as_object().unwrap().keys().cloned().collect()
    };
    assert_eq!(keys(&snapshot(id)?), ["chain", "created_utc", "id", "name"]);
    suspend(&lib, id, "x")?;
    let vm = serde_json::to_value(lib.get(id)?)?;
    assert_eq!(keys(&vm["suspended"]), ["bytes", "created_utc", "disk"]);
    lib.create_snapshot(id, "memory".into())?;
    let memory = snapshot(id)?["memory"].clone();
    assert_eq!(keys(&memory), ["bytes", "id", "network", "resources"]);
    Ok(())
}
