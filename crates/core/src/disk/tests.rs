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
    let disk = Disk::open(temp.path(), vm, high + 512, &[], false, false)?;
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
    let disk = Disk::open(dir.path(), vm, 1 << 30, &[], true, false)?;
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
    assert_eq!(lib.list()?.len(), 1);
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
    let disk = Disk::open(dir, vm, 512, &[], false, false)?;
    WRITES_LEFT.set(Some(1));
    let result = disk.child(dir, vm, child, false);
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
    let open = |chain: &[Uuid], writable| Disk::open(dir, vm, SIZE, chain, writable, true);
    let a = Uuid::new_v4();
    let b = Uuid::new_v4();
    open(&[], false)?.child(dir, vm, a, false)?;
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
    sealed.child(dir, vm, b, false)?;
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
    open(&[a, b], false)?.child(dir, vm, merged, true)?;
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
        let disk = Disk::open(dir, vm, size, &chain, false, false)?;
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
        disk.child(dir, vm, id, false)?;
        if depth == 0 {
            eprintln!("first child {:?}", start.elapsed());
        }
        chain.push(id);
    }
    Ok(())
}
