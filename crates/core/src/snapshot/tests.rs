use super::*;
use crate::{
    AudioMode, ClipboardMode, DISK, DisplayMode, InstallerId, Network, Resolution,
    control::{self, State},
};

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
        iso: "unavailable.iso".into(),
        installed: true,
        network: Network::offline(),
        shares: Vec::new(),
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
