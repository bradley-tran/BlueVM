//! Disk capacity, and the space that a VM takes on the host.
use crate::{Disk, Lease, Library, MAX_DEPTH, Uuid, Vm, disk::Sizes};
use anyhow::{Result, ensure};
use std::{fs, os::windows::ffi::OsStrExt, path::Path};
use windows_sys::Win32::{
    Foundation::{GetLastError, NO_ERROR, SetLastError},
    Storage::FileSystem::{GetCompressedFileSizeW, INVALID_FILE_SIZE},
};

/// Space that a file takes on the host, without the holes of a sparse file.
pub(crate) fn allocated(path: &Path) -> Option<u64> {
    let path: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    let mut high = 0;
    // SAFETY: the path is NUL-terminated and the output is writable. The low
    // half can equal INVALID_FILE_SIZE, so the error code decides.
    let (low, error) = unsafe {
        SetLastError(NO_ERROR);
        let low = GetCompressedFileSizeW(path.as_ptr(), &mut high);
        (low, GetLastError())
    };
    (low != INVALID_FILE_SIZE || error == NO_ERROR)
        .then_some(u64::from(high) << 32 | u64::from(low))
}

/// A size for people, such as `12.7 GiB`.
pub fn size_label(bytes: u64) -> String {
    let mib = bytes as f64 / f64::from(1 << 20);
    if mib < 1000.0 {
        format!("{mib:.0} MiB")
    } else {
        format!("{:.1} GiB", mib / 1024.0)
    }
}

/// Bytes that the files of a VM's directory take on the host.
pub fn host_bytes(dir: &Path) -> Result<u64> {
    Ok(fs::read_dir(dir)?
        .filter_map(|entry| allocated(&entry.ok()?.path()))
        .sum())
}

impl Vm {
    /// Sizes that the disk files must have.
    pub(crate) fn sizes(&self) -> Sizes {
        let base = self.storage.as_ref().and_then(|s| s.base_gib);
        Sizes {
            base: u64::from(base.unwrap_or(self.disk_gib)) << 30,
            disk: u64::from(self.disk_gib) << 30,
        }
    }
}

impl Lease {
    /// Save the VM with a disk of this size, which cannot be smaller than now.
    /// The guest extends its partition and file system at the next start.
    pub(crate) fn grow(&mut self, gib: u32) -> Result<()> {
        let old = self.vm.disk_gib;
        ensure!(
            gib >= old,
            "a disk cannot shrink. Choose at least {old} GiB"
        );
        if gib == old {
            return self.save();
        }
        let sizes = self.vm.sizes();
        self.vm.disk_gib = gib;
        // Find mistakes in the other settings before touching the disk.
        self.vm.validate()?;
        let Some(mut storage) = self.vm.storage.clone() else {
            Disk::extend_raw(&self.dir, sizes, self.vm.sizes().disk)?;
            self.vm.expand = self.vm.installed;
            return self.save();
        };
        ensure!(
            self.vm.depth() < MAX_DEPTH,
            "consolidate the active disk before growing it"
        );
        // Snapshots keep the old size, so a larger layer goes on top.
        storage.base_gib.get_or_insert(old);
        self.vm.storage = Some(storage);
        self.fork(self.vm.clone(), false)
    }
}

impl Library {
    /// Bytes that all files of a VM take on the host.
    pub fn disk_usage(&self, id: Uuid) -> Result<u64> {
        host_bytes(&self.dir(id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Changes, CloneOptions, DISK, tests::sample};
    use std::{fs::OpenOptions, ops::ControlFlow};

    const GIB: u64 = 1 << 30;

    fn library(installed: bool) -> Result<(tempfile::TempDir, Library, Uuid)> {
        let root = tempfile::tempdir()?;
        let lib = Library::at(root.path().to_owned())?;
        let mut vm = sample();
        (vm.disk_gib, vm.installed) = (16, installed);
        let id = lib.insert(vm)?.id;
        Ok((root, lib, id))
    }

    fn resize(lib: &Library, id: Uuid, gib: u32) -> Result<Vm> {
        let disk_gib = Some(gib);
        lib.set_resources(
            id,
            Changes {
                disk_gib,
                ..Default::default()
            },
        )
    }

    fn write(lib: &Library, id: Uuid, at: u64, value: u8) -> Result<()> {
        let disk = lib.acquire(id)?.disk()?;
        disk.write_at(at, &[value; 512])?;
        disk.close()
    }

    fn read(lib: &Library, id: Uuid, at: u64) -> Result<u8> {
        let disk = lib.acquire(id)?.disk()?;
        let mut data = [0; 512];
        disk.read_at(at, &mut data)?;
        assert_eq!(data, [data[0]; 512]);
        disk.close()?;
        Ok(data[0])
    }

    #[test]
    fn raw_disk_grows_in_place() -> Result<()> {
        for installed in [false, true] {
            let (_root, lib, id) = library(installed)?;
            write(&lib, id, 16 * GIB - 512, 7)?;
            let error = resize(&lib, id, 15).unwrap_err().to_string();
            assert!(error.contains("cannot shrink"), "{error}");
            assert!(resize(&lib, id, 1025).is_err());
            assert_eq!(fs::metadata(lib.dir(id).join(DISK))?.len(), 16 * GIB);
            assert!(!resize(&lib, id, 16)?.expand);
            let vm = resize(&lib, id, 40)?;
            // An empty disk has no partitions to extend.
            assert_eq!((vm.disk_gib, vm.expand), (40, installed));
            assert_eq!(read(&lib, id, 16 * GIB - 512)?, 7);
            assert_eq!(read(&lib, id, 16 * GIB)?, 0);
            write(&lib, id, 40 * GIB - 512, 8)?;
            assert_eq!(read(&lib, id, 40 * GIB - 512)?, 8);
            assert!(lib.disk_usage(id)? < 4 << 20);
        }
        Ok(())
    }

    #[test]
    fn interrupted_growth_can_be_repeated() -> Result<()> {
        let (_root, lib, id) = library(true)?;
        // The file grew, but vm.json was not written.
        let raw = lib.dir(id).join(DISK);
        OpenOptions::new()
            .write(true)
            .open(&raw)?
            .set_len(64 * GIB)?;
        let disk = lib.acquire(id)?.disk()?;
        assert_eq!(disk.capacity(), 16 * GIB);
        assert!(disk.write_at(16 * GIB, &[1; 512]).is_err());
        disk.close()?;
        resize(&lib, id, 32)?;
        assert_eq!(lib.acquire(id)?.disk()?.capacity(), 32 * GIB);
        assert_eq!(fs::metadata(&raw)?.len(), 32 * GIB);
        // A shorter file means that something is missing.
        OpenOptions::new()
            .write(true)
            .open(&raw)?
            .set_len(16 * GIB)?;
        assert!(lib.acquire(id)?.disk().is_err());
        assert!(resize(&lib, id, 48).is_err());
        Ok(())
    }

    #[test]
    fn snapshots_keep_their_size() -> Result<()> {
        let (_root, lib, id) = library(true)?;
        write(&lib, id, 0, 1)?;
        write(&lib, id, 16 * GIB - 512, 1)?;
        let small = lib.create_snapshot(id, "small".into())?;
        write(&lib, id, 0, 2)?;
        let vm = resize(&lib, id, 24)?;
        assert_eq!((vm.disk_gib, vm.depth(), vm.expand), (24, 2, true));
        write(&lib, id, 24 * GIB - 512, 3)?;
        // The new layer covers both sides of the old end.
        let lease = lib.acquire(id)?;
        let disk = lease.disk()?;
        let mut data = [9; 2048];
        disk.read_at(16 * GIB - 1024, &mut data)?;
        assert_eq!(data[..512], [0; 512]);
        assert_eq!(data[512..1024], [1; 512]);
        assert_eq!(data[1024..], [0; 1024]);
        disk.close()?;
        drop(lease);

        // This snapshot is large, but its guest has not grown yet.
        let pending = lib.create_snapshot(id, "pending".into())?;
        let mut lease = lib.acquire(id)?;
        lease.vm.expand = false;
        lease.save()?;
        drop(lease);
        let grown = lib.create_snapshot(id, "grown".into())?;
        for (snapshot, value, expand) in
            [(&small, 1, true), (&grown, 2, false), (&pending, 2, true)]
        {
            lib.restore_snapshot(id, snapshot.id, false)?;
            let vm = lib.get(id)?;
            assert_eq!((vm.disk_gib, vm.expand), (24, expand), "{}", snapshot.name);
            assert_eq!(read(&lib, id, 0)?, value);
            assert_eq!(
                read(&lib, id, 24 * GIB - 512)?,
                if value == 1 { 0 } else { 3 }
            );
            let copy = lib.clone_vm(
                id,
                CloneOptions {
                    name: snapshot.name.clone(),
                    snapshot: Some(snapshot.id),
                    ..Default::default()
                },
                |_| ControlFlow::Continue(()),
            )?;
            assert_eq!((copy.disk_gib, copy.expand), (24, expand));
            assert_eq!(read(&lib, copy.id, 16 * GIB - 512)?, 1);
            write(&lib, copy.id, 24 * GIB - 512, 5)?;
        }
        // Consolidating keeps the size and the data of every branch.
        lib.compact(id)?;
        assert_eq!(read(&lib, id, 24 * GIB - 512)?, 3);
        assert_eq!(read(&lib, id, 16 * GIB - 512)?, 1);
        assert_eq!(resize(&lib, id, 32)?.sizes().base, 16 * GIB);
        assert_eq!(read(&lib, id, 24 * GIB - 512)?, 3);
        lib.restore_snapshot(id, small.id, true)?;
        assert_eq!(read(&lib, id, 0)?, 1);

        // A base that lost its end is still noticed.
        let raw = OpenOptions::new()
            .write(true)
            .open(lib.dir(id).join(DISK))?;
        raw.set_len(15 * GIB)?;
        drop(raw);
        assert!(lib.acquire(id)?.disk().is_err());
        Ok(())
    }

    #[test]
    fn growing_needs_room_for_a_layer() -> Result<()> {
        let (_root, lib, id) = library(true)?;
        for n in 0..MAX_DEPTH {
            lib.create_snapshot(id, format!("s{n}"))?;
        }
        let before = fs::read(lib.dir(id).join("vm.json"))?;
        let error = resize(&lib, id, 32).unwrap_err().to_string();
        assert!(error.contains("consolidate"), "{error}");
        assert_eq!(fs::read(lib.dir(id).join("vm.json"))?, before);
        lib.compact(id)?;
        assert_eq!(resize(&lib, id, 32)?.depth(), 2);
        Ok(())
    }

    #[test]
    fn failed_publication_keeps_the_old_size() -> Result<()> {
        for snapshots in [false, true] {
            let (_root, lib, id) = library(true)?;
            write(&lib, id, 0, 4)?;
            if snapshots {
                lib.create_snapshot(id, "s".into())?;
            }
            let block = lib.dir(id).join("vm.tmp");
            fs::create_dir(&block)?;
            assert!(resize(&lib, id, 32).is_err());
            fs::remove_dir(&block)?;
            let vm = lib.get(id)?;
            assert_eq!((vm.disk_gib, vm.expand), (16, false));
            assert_eq!(read(&lib, id, 0)?, 4);
            assert_eq!(resize(&lib, id, 32)?.disk_gib, 32);
            assert_eq!(read(&lib, id, 0)?, 4);
            lib.delete(id)?;
        }
        Ok(())
    }
}
