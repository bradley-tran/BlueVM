//! Bookkeeping for a VM whose memory and devices are saved on disk.
//!
//! Continuing old memory on a changed disk would corrupt the guest's file
//! systems. A saved state is therefore used once, and only with the disk that it
//! was saved with.
use crate::{DISK, ERROR, InventoryError, Lease, Library, Uuid, disk, snapshot::timestamp};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, OpenOptions},
    os::windows::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};
use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_DELETE, FILE_SHARE_READ};

pub(crate) const STATE: &str = "saved.state";
pub(crate) const STATE_TEMP: &str = "saved.tmp";
pub const DISCARD_WARNING: &str = "The guest loses everything it had not written to its disk, as after a power cut. The next start boots it normally.";

/// Shows whether a file has been written to since it was last looked at.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct Stamp {
    len: u64,
    /// Last write in 100 ns units, as Windows stores it.
    modified: u64,
}

impl Stamp {
    fn of(file: &File) -> Result<Self> {
        let info = file.metadata()?;
        Ok(Self {
            len: info.len(),
            modified: info.last_write_time(),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Suspended {
    pub created_utc: String,
    /// Size of the saved state on disk.
    pub bytes: u64,
    disk: Stamp,
}

fn remove(path: &Path) -> Result<()> {
    if path.try_exists()? {
        disk::regular(path)?;
        fs::remove_file(path)?;
    }
    Ok(())
}

impl Lease {
    /// The complete saved state.
    pub fn state_file(&self) -> PathBuf {
        self.dir.join(STATE)
    }

    /// Where to write a new state. Removes what an interrupted save left.
    pub fn new_state_file(&self) -> Result<PathBuf> {
        let path = self.dir.join(STATE_TEMP);
        remove(&path).context("remove an unfinished saved state")?;
        Ok(path)
    }

    /// Put a finished state in place. It has no effect until `set_suspended`.
    pub fn publish_state(&self) -> Result<()> {
        remove(&self.state_file())?;
        fs::rename(self.dir.join(STATE_TEMP), self.state_file())?;
        Ok(())
    }

    fn stamp_disk(&self) -> Result<Stamp> {
        let name = self
            .vm
            .active()
            .last()
            .map_or_else(|| DISK.into(), |&id| disk::filename(id));
        let path = self.dir.join(name);
        disk::regular(&path)?;
        // Flushing also writes the file's time, which must survive a power cut.
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_DELETE)
            .open(&path)
            .context("open the disk to record its state")?;
        file.sync_all()?;
        Stamp::of(&file)
    }

    /// Bind the published state to the closed disk.
    pub fn set_suspended(&mut self, bytes: u64) -> Result<()> {
        self.vm.suspended = Some(Suspended {
            created_utc: timestamp(),
            bytes,
            disk: self.stamp_disk()?,
        });
        self.save()
    }

    /// Record the disk again after opening it without running the guest.
    pub fn renew_suspended(&mut self) -> Result<()> {
        let disk = self.stamp_disk()?;
        self.vm
            .suspended
            .as_mut()
            .context("the VM is not suspended")?
            .disk = disk;
        self.save()
    }

    pub fn check_disk_unchanged(&self) -> Result<()> {
        let saved = self
            .vm
            .suspended
            .as_ref()
            .context("the VM is not suspended")?;
        ensure!(
            saved.disk == self.stamp_disk()?,
            "the disk has changed since the VM was suspended. Discard the saved state to boot normally"
        );
        Ok(())
    }

    /// Give up the saved state. Only call this before the guest can run.
    pub fn clear_suspended(&mut self) -> Result<()> {
        let saved = self.vm.suspended.take();
        self.save().inspect_err(|_| self.vm.suspended = saved)
    }

    /// Delete state files that `vm.json` no longer refers to.
    pub fn remove_state_files(&self) -> Result<()> {
        ensure!(self.vm.suspended.is_none(), "the VM is suspended");
        remove(&self.state_file())?;
        remove(&self.dir.join(STATE_TEMP))
    }
}

impl Library {
    /// Lock a VM for a change that a saved state would not survive.
    pub(crate) fn edit(&self, id: Uuid) -> Result<Lease> {
        let lease = self.acquire(id)?;
        if lease.vm.suspended.is_some() {
            return Err(InventoryError::Suspended.into());
        }
        Ok(lease)
    }

    pub fn discard_state(&self, id: Uuid) -> Result<()> {
        let mut lease = self.acquire(id)?;
        ensure!(lease.vm.suspended.is_some(), "the VM is not suspended");
        lease.clear_suspended()?;
        // The last error can only be about this state.
        let _ = fs::remove_file(lease.dir.join(ERROR));
        lease.remove_state_files()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        AudioMode, CloneOptions, Disk, Edit, NetworkMode, Resources, SharedFolder, Vm,
        tests::sample,
    };
    use std::ops::ControlFlow;

    fn library() -> Result<(tempfile::TempDir, Library, Vm)> {
        let root = tempfile::tempdir()?;
        let lib = Library::at(root.path().to_owned())?;
        let mut vm = sample();
        vm.disk_gib = 16;
        let vm = lib.insert(vm)?;
        Ok((root, lib, vm))
    }

    fn suspend(lib: &Library, id: Uuid) -> Result<()> {
        let mut lease = lib.acquire(id)?;
        fs::write(lease.new_state_file()?, b"state")?;
        lease.publish_state()?;
        lease.set_suspended(5)
    }

    #[test]
    fn suspended_vm_is_locked() -> Result<()> {
        let (root, lib, vm) = library()?;
        let id = vm.id;
        suspend(&lib, id)?;
        let saved = lib.get(id)?;
        assert_eq!(saved.suspended.as_ref().unwrap().bytes, 5);
        let share = SharedFolder {
            name: "x".into(),
            path: root.path().into(),
            read_only: true,
        };
        let network_off = Edit::Network {
            mode: NetworkMode::Off,
            forwards: None,
        };
        let resources = Resources {
            cpus: 1,
            memory_mib: 2048,
            display: vm.display,
            resolution: vm.resolution,
            audio: AudioMode::Off,
            clipboard: vm.clipboard,
        };
        let options = CloneOptions {
            name: "Copy".into(),
            ..Default::default()
        };
        let results = [
            lib.apply(id, network_off).err(),
            lib.set_resources(id, Some(1), None, None, None, None, None, None)
                .err(),
            lib.set_resources(id, None, None, None, None, None, None, Some(32))
                .err(),
            lib.settings(id, resources, 32, None, vm.network.clone(), vec![])
                .err(),
            lib.apply(id, Edit::AddShare(share)).err(),
            lib.apply(id, Edit::RemoveShare("x".into())).err(),
            lib.create_snapshot(id, "S".into()).err(),
            lib.restore_snapshot(id, Uuid::new_v4(), false).err(),
            lib.delete_snapshot(id, Uuid::new_v4()).err(),
            lib.compact(id).err(),
            lib.clone_vm(id, options, |_| ControlFlow::Continue(()))
                .err(),
        ];
        for (i, error) in results.into_iter().enumerate() {
            assert!(
                matches!(
                    error.unwrap().downcast_ref(),
                    Some(InventoryError::Suspended)
                ),
                "{i}"
            );
        }
        // Nothing was changed on the way to those errors.
        assert_eq!(lib.get(id)?.suspended, saved.suspended);
        lib.discard_state(id)?;
        assert!(!lib.dir(id).join(STATE).exists());
        assert!(lib.discard_state(id).is_err());
        lib.set_resources(id, Some(1), None, None, None, None, None, None)?;
        Ok(())
    }

    #[test]
    fn state_belongs_to_one_disk() -> Result<()> {
        let (_root, lib, vm) = library()?;
        suspend(&lib, vm.id)?;
        let mut lease = lib.acquire(vm.id)?;
        lease.check_disk_unchanged()?;
        // Looking at the disk is harmless.
        drop(Disk::raw(File::open(lease.dir.join(DISK))?)?);
        lease.check_disk_unchanged()?;
        std::thread::sleep(std::time::Duration::from_millis(20));
        let disk = lease.disk()?;
        disk.write_at(0, &[1; 512])?;
        disk.close()?;
        let error = lease.check_disk_unchanged().unwrap_err().to_string();
        assert!(error.contains("disk has changed"), "{error}");
        lease.renew_suspended()?;
        lease.check_disk_unchanged()?;
        assert!(lease.remove_state_files().is_err());
        lease.clear_suspended()?;
        assert!(lease.check_disk_unchanged().is_err());
        // Leftovers go away at the next start.
        fs::write(lease.dir.join(STATE_TEMP), b"unfinished")?;
        lease.remove_state_files()?;
        assert!(!lease.state_file().exists() && !lease.dir.join(STATE_TEMP).exists());
        Ok(())
    }

    #[test]
    fn unexpected_directory_is_kept() -> Result<()> {
        let (_root, lib, vm) = library()?;
        let lease = lib.acquire(vm.id)?;
        fs::create_dir(lease.dir.join(STATE_TEMP))?;
        assert!(lease.new_state_file().is_err());
        assert!(lease.dir.join(STATE_TEMP).is_dir());
        Ok(())
    }

    #[test]
    fn delete_includes_the_state() -> Result<()> {
        let (_root, lib, vm) = library()?;
        suspend(&lib, vm.id)?;
        fs::write(lib.dir(vm.id).join(STATE_TEMP), b"x")?;
        lib.delete(vm.id)?;
        assert!(!lib.dir(vm.id).exists());
        Ok(())
    }
}
