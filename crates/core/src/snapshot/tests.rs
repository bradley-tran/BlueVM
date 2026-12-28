use super::*;
use crate::{
    AudioMode, ClipboardMode, CloneOptions, CloneProgress, DISK, DisplayMode, InstallerId,
    InventoryError, Network, NetworkMode, Resolution, SharedFolder,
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
        clipboard: ClipboardMode::Off,
        disk_gib: 16,
        installer_id: Default::default(),
        custom_iso: None,
        iso: "unavailable.iso".into(),
        installed: true,
        network: Network::offline(),
        shares: Vec::new(),
        suspended: None,
        expand: false,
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

fn proceed(_: CloneProgress) -> ControlFlow<()> {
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
    };
    lease.vm.clipboard = ClipboardMode::GuestToHost;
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
                    assert_eq!(lib.list().unwrap().len(), 1);
                    return Break(());
                }
                Continue(())
            })
            .unwrap_err();
        assert!(matches!(
            error.downcast_ref(),
            Some(InventoryError::CloneCanceled)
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
    assert_eq!(lib.list()?.len(), 1);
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
    lib.set_resources(
        id,
        Some(3),
        None,
        Some(DisplayMode::Gpu),
        Some(Resolution::FullHd),
        Some(AudioMode::On),
        Some(ClipboardMode::Bidirectional),
        None,
    )?;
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
    assert_eq!(vm.layer_files().len(), 1);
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
    assert!(broken.validate().is_err());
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
