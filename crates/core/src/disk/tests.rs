use super::*;
use std::time::Instant;

const SIZE: u64 = 8 << 20;

#[test]
fn positioned_writes_handle_short_transfers_and_errors() -> Result<()> {
    let mut calls = Vec::new();
    write_all_at(0x1_0000_0000, b"abcde", |offset, data| {
        calls.push((offset, data.to_vec()));
        match calls.len() {
            1 => Err(io::ErrorKind::Interrupted.into()),
            _ => Ok(data.len().min(3)),
        }
    })?;
    assert_eq!(
        calls,
        [
            (0x1_0000_0000, b"abcde".to_vec()),
            (0x1_0000_0000, b"abcde".to_vec()),
            (0x1_0000_0003, b"de".to_vec()),
        ]
    );
    assert_eq!(
        write_all_at(0, &[1], |_, _| Ok(0)).unwrap_err().kind(),
        io::ErrorKind::WriteZero
    );
    let error = write_all_at(0, &[1, 2], |offset, _| {
        if offset == 0 {
            Ok(1)
        } else {
            Err(io::ErrorKind::StorageFull.into())
        }
    })
    .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::StorageFull);
    Ok(())
}

#[test]
fn sparse_raw_writes_persist_after_reopen() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let vm = Uuid::new_v4();
    let disk = Disk::create_sparse(temp.path(), 5)?;
    assert!(disk.is_raw());
    let high = disk.capacity() - 512;
    disk.write_at(high, &[7; 512])?;
    disk.write_at(512, &[9; 512])?;
    disk.flush()?;
    disk.close()?;
    let disk = Disk::open(temp.path(), vm, Sizes::same(high + 512), &[], false, false)?;
    for (offset, value) in [(0, 0), (512, 9), (high, 7)] {
        let mut buf = [0; 512];
        disk.read_at(offset, &mut buf)?;
        assert_eq!(buf, [value; 512]);
    }
    Ok(())
}

thread_local! {
    static WRITES_LEFT: std::cell::Cell<Option<usize>> = const {std::cell::Cell::new(None)};
    static SYNCS: std::cell::Cell<usize> = const {std::cell::Cell::new(0)};
    static FAIL_SYNC: std::cell::Cell<bool> = const {std::cell::Cell::new(false)};
}

pub(super) fn record_sync() -> io::Result<()> {
    SYNCS.set(SYNCS.get() + 1);
    if FAIL_SYNC.replace(false) {
        return Err(io::ErrorKind::StorageFull.into());
    }
    Ok(())
}

#[test]
fn only_a_successful_flush_covers_unchanged_exclusive_raw_data() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let vm = Uuid::new_v4();
    Disk::create_sparse(dir.path(), 1)?.close()?;
    let disk = Disk::open(dir.path(), vm, Sizes::same(1 << 30), &[], true, false)?;
    SYNCS.set(0);
    disk.flush()?;
    disk.read_at(0, &mut [0; 512])?;
    disk.flush()?;
    assert_eq!(SYNCS.get(), 1);
    disk.write_at(0, &[1; 512])?;
    FAIL_SYNC.set(true);
    assert!(disk.flush().is_err());
    disk.flush()?;
    disk.flush()?;
    assert_eq!(SYNCS.get(), 3);
    WRITES_LEFT.set(Some(0));
    assert!(disk.write_at(0, &[2; 512]).is_err());
    WRITES_LEFT.set(None);
    disk.flush()?;
    assert_eq!(SYNCS.get(), 4);
    disk.close()?;
    assert_eq!(SYNCS.get(), 5);
    // Disk::raw does not guarantee exclusive access. A second handle can
    // modify the file between any two flush requests.
    let file = tempfile::tempfile()?;
    let disk = Disk::raw(file.try_clone()?)?;
    disk.flush()?;
    file.set_len(512)?;
    disk.flush()?;
    assert_eq!(SYNCS.get(), 7);
    Ok(())
}

pub(super) fn check_write_budget() -> io::Result<()> {
    if let Some(n) = WRITES_LEFT.get() {
        if n == 0 {
            return Err(io::ErrorKind::StorageFull.into());
        }
        WRITES_LEFT.set(Some(n - 1));
    }
    Ok(())
}

#[test]
fn clone_error_does_not_publish_a_partial_disk() -> Result<()> {
    use crate::{CloneOptions, Library, Vm};
    let temp = tempfile::tempdir()?;
    let lib = Library::at(temp.path().to_owned())?;
    let vm: Vm = serde_json::from_value(serde_json::json!({
        "id": Uuid::new_v4(), "name":"Test", "version":1, "disk_gib":16,
        "iso":"missing.iso", "installed":true, "memory_mib":4096
    }))?;
    let id = lib.insert(vm)?.id;
    let lease = lib.acquire(id)?;
    let disk = lease.disk()?;
    disk.write_at(0, &[7; 512])?;
    disk.write_at((16 << 30) - 512, &[8; 512])?;
    disk.close()?;
    drop(lease);
    WRITES_LEFT.set(Some(1));
    let copy = lib.clone_vm(
        id,
        CloneOptions {
            name: "Copy".into(),
            ..Default::default()
        },
        |_| std::ops::ControlFlow::Continue(()),
    );
    assert_eq!(WRITES_LEFT.replace(None), Some(0));
    assert_eq!(
        copy.unwrap_err()
            .downcast_ref::<io::Error>()
            .unwrap()
            .kind(),
        io::ErrorKind::StorageFull
    );
    assert_eq!(lib.list()?.vms.len(), 1);
    assert_eq!(fs::read_dir(temp.path())?.count(), 2);
    assert!(!lib.busy(id));
    Ok(())
}

#[test]
fn out_of_space_removes_partial_child() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let dir = temp.path();
    let vm = Uuid::new_v4();
    let child = Uuid::new_v4();
    fs::write(dir.join(DISK), [17; 512])?;
    let disk = Disk::open(dir, vm, Sizes::same(512), &[], false, false)?;
    WRITES_LEFT.set(Some(1));
    let result = disk.child(dir, vm, child, 512, false);
    let remaining = WRITES_LEFT.replace(None);
    assert_eq!(remaining, Some(0));
    assert!(result.is_err());
    assert!(!dir.join(filename(child)).exists());
    drop(disk);
    assert_eq!(fs::read(dir.join(DISK))?, [17; 512]);
    Ok(())
}

#[test]
fn branching_and_recovery() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let dir = temp.path();
    let vm = Uuid::new_v4();
    let original = vec![42; SIZE as usize];
    fs::write(dir.join(DISK), &original)?;
    let open =
        |chain: &[Uuid], writable| Disk::open(dir, vm, Sizes::same(SIZE), chain, writable, true);
    let a = Uuid::new_v4();
    let b = Uuid::new_v4();
    open(&[], false)?.child(dir, vm, a, SIZE, false)?;
    let mut expected = original.clone();
    let mut first = open(&[a], true)?;
    assert!(!first.is_raw());
    let mut seed = 13_u32;
    for i in 0..64 {
        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
        let offset = seed as usize % ((SIZE as usize >> 9) - 20) * 512;
        let len = 512 * (1 + i % 20);
        expected[offset..offset + len].fill(i as u8);
        first.write_at(offset as u64, &expected[offset..offset + len])?;
    }
    first.write_at((2 << 20) - 512, &[0; 1024])?;
    expected[(2 << 20) - 512..(2 << 20) + 512].fill(0);
    first.flush()?;
    // Simulate loss of the writable handle without a graceful close.
    block_on(first.layers.pop().unwrap().disk.abort());
    drop(first);
    let sealed = open(&[a], false)?;
    let mut read = vec![0; SIZE as usize];
    sealed.read_at(0, &mut read)?;
    assert_eq!(read.iter().zip(&expected).position(|(a, b)| a != b), None);
    let file = File::create_new(dir.join("clone.raw"))?;
    file.set_len(SIZE)?;
    let raw = Disk::raw(file)?;
    sealed.flatten(&raw, |_| Ok(()))?;
    raw.close()?;
    assert_eq!(fs::read(dir.join("clone.raw"))?, expected);
    sealed.child(dir, vm, b, SIZE, false)?;
    drop(sealed);
    let child = open(&[a, b], true)?;
    let mut partial = [9; 900];
    child.read_at((2 << 20) - 450, &mut partial)?;
    assert_eq!(partial, [0; 900]);
    child.write_at(SIZE - 512, &[9; 512])?;
    expected[SIZE as usize - 512..].fill(9);
    assert!(child.write_at(SIZE, &[1; 512]).is_err());
    assert!(child.read_at(u64::MAX, &mut partial).is_err());
    child.close()?;
    let merged = Uuid::new_v4();
    open(&[a, b], false)?.child(dir, vm, merged, SIZE, true)?;
    open(&[merged], false)?.read_at(0, &mut read)?;
    assert_eq!(read.iter().zip(&expected).position(|(a, b)| a != b), None);
    assert!(open(&[b], false).is_err());
    assert_eq!(fs::read(dir.join(DISK))?, original);
    Ok(())
}

#[test]
#[ignore = "local disk latency measurement"]
fn measure_chain() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let dir = temp.path();
    let vm = Uuid::new_v4();
    let size = 32 << 30;
    let base = File::create_new(dir.join(DISK))?;
    base.set_len(size)?;
    drop(base);
    let mut chain = Vec::new();
    for depth in 0..=16 {
        let disk = Disk::open(dir, vm, Sizes::same(size), &chain, false, false)?;
        if matches!(depth, 0 | 1 | 4 | 8 | 16) {
            let start = Instant::now();
            for i in 0..500 {
                disk.read_at(4096 * i, &mut [0; 4096])?;
            }
            eprintln!(
                "depth {depth}, 4 KiB inherited read {:?}",
                start.elapsed() / 500
            );
        }
        let start = Instant::now();
        let id = Uuid::new_v4();
        disk.child(dir, vm, id, size, false)?;
        if depth == 0 {
            eprintln!("first child {:?}", start.elapsed());
        }
        chain.push(id);
    }
    Ok(())
}

#[test]
fn discarding_frees_host_space() -> Result<()> {
    let stored_size = |path: &Path| crate::grow::allocated(path).context("no size");
    const BIG: u64 = 64 << 20;
    let temp = tempfile::tempdir()?;
    let dir = temp.path();
    let vm = Uuid::new_v4();
    let (a, b, merged) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    let sizes = Sizes::same(1 << 30);
    let open = |chain: &[Uuid], writable| Disk::open(dir, vm, sizes, chain, writable, true);
    let check = |disk: &Disk, at: u64, value: u8| -> Result<()> {
        let mut data = vec![!value; 4096];
        disk.read_at(at, &mut data)?;
        assert_eq!(data, vec![value; 4096], "at {at}");
        Ok(())
    };
    Disk::create_sparse(dir, 1)?.close()?;
    let raw = dir.join(DISK);
    let disk = open(&[], true)?;
    disk.write_at(0, &vec![1; BIG as usize])?;
    SYNCS.set(0);
    disk.flush()?;
    disk.discard(BIG / 2, BIG / 4)?;
    // Zeroing counts as a write that the next flush must cover.
    disk.flush()?;
    assert_eq!(SYNCS.get(), 2);
    disk.zero(BIG * 3 / 4, BIG / 4)?;
    disk.zero(512, 512)?;
    assert!(disk.discard(1 << 30, 512).is_err());
    assert!(disk.zero(u64::MAX - 511, 512).is_err());
    assert!(disk.zero(1, 512).is_err());
    disk.close()?;
    assert_eq!(stored_size(&raw)?, BIG / 2);
    let disk = open(&[], false)?;
    check(&disk, BIG / 2 - 4096, 1)?;
    check(&disk, BIG / 2, 0)?;
    check(&disk, BIG - 4096, 0)?;
    let mut sector = [9; 1536];
    disk.read_at(0, &mut sector)?;
    assert_eq!(sector[..512], [1; 512]);
    assert_eq!(sector[512..1024], [0; 512]);
    assert_eq!(sector[1024..], [1; 512]);

    // Snapshots need the base, so only the top layer gives space back.
    disk.child(dir, vm, a, 1 << 30, false)?;
    drop(disk);
    let base = |raw: &Path| -> Result<_> {
        let mut data = vec![0; BIG as usize];
        File::open(raw)?.read_exact(&mut data)?;
        Ok((data, fs::metadata(raw)?.modified()?, stored_size(raw)?))
    };
    let before = base(&raw)?;
    let layer = dir.join(filename(a));
    let disk = open(&[a], true)?;
    disk.write_at(BIG, &vec![2; BIG as usize])?;
    disk.write_at(4096, &[2; 4096])?;
    disk.flush()?;
    let full = stored_size(&layer)?;
    assert!(full > BIG);
    disk.discard(0, 1 << 30)?;
    check(&disk, 4096, 0)?;
    check(&disk, 8192, 1)?;
    check(&disk, BIG, 0)?;
    // Zeroing hides the base without storing anything.
    disk.zero(0, BIG / 2)?;
    check(&disk, 8192, 0)?;
    disk.flush()?;
    assert!(stored_size(&layer)? < full - BIG + (2 << 20));
    // Freed space can be used again.
    disk.write_at(BIG, &vec![3; BIG as usize / 2])?;
    disk.close()?;
    let disk = open(&[a], false)?;
    check(&disk, BIG, 3)?;
    check(&disk, BIG * 3 / 2 - 4096, 3)?;
    check(&disk, BIG * 3 / 2, 0)?;
    disk.child(dir, vm, b, 1 << 30, false)?;
    drop(disk);
    let disk = open(&[a, b], true)?;
    disk.write_at(BIG * 2, &vec![4; 4096])?;
    disk.discard(0, 1 << 30)?;
    check(&disk, BIG, 3)?;
    disk.close()?;
    // Merging layers stores neither old nor new zeros.
    open(&[a, b], false)?.child(dir, vm, merged, 1 << 30, true)?;
    let disk = open(&[merged], false)?;
    check(&disk, 8192, 0)?;
    check(&disk, BIG, 3)?;
    check(&disk, BIG * 3 / 2, 0)?;
    assert!(stored_size(&dir.join(filename(merged)))? < BIG / 2 + (8 << 20));
    drop(disk);
    assert!(base(&raw)? == before);
    Ok(())
}

#[test]
fn punching_survives_a_lost_handle() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let dir = temp.path();
    let vm = Uuid::new_v4();
    let id = Uuid::new_v4();
    fs::write(dir.join(DISK), vec![5; SIZE as usize])?;
    let open = || Disk::open(dir, vm, Sizes::same(SIZE), &[id], true, true);
    Disk::open(dir, vm, Sizes::same(SIZE), &[], false, false)?.child(dir, vm, id, SIZE, false)?;
    let mut expected = vec![5; SIZE as usize];
    let mut seed = 7_u32;
    for round in 0..8 {
        let mut disk = open()?;
        for i in 0..24 {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            let at = seed as usize % (SIZE as usize >> 9) * 512;
            let len = (512 << (seed >> 28)).min(SIZE as usize - at);
            let value = if i % 2 == 0 { 0 } else { round * 24 + i };
            expected[at..at + len].fill(value);
            if value == 0 {
                disk.zero(at as u64, len as u64)?;
            } else {
                disk.write_at(at as u64, &expected[at..at + len])?;
            }
        }
        disk.flush()?;
        block_on(disk.layers.pop().unwrap().disk.abort());
        drop(disk);
        let mut read = vec![0; SIZE as usize];
        open()?.read_at(0, &mut read)?;
        assert_eq!(read.iter().zip(&expected).position(|(a, b)| a != b), None);
    }
    Ok(())
}
