//! Bookkeeping for a VM whose memory and devices are saved on disk.
//!
//! Continuing old memory on a changed disk would corrupt the guest's file
//! systems. A saved state is therefore used once, and only with the disk that it
//! was saved with. A snapshot can keep a state for longer. Each time it is
//! restored, its state counts as a new one that belongs to a new disk layer.
use crate::{
    DISK, ERROR, InventoryError, Joined, Lease, Library, NetworkMode, Resources, Uuid, Vm, disk,
    snapshot::timestamp,
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, OpenOptions},
    io::{ErrorKind, Write},
    os::windows::fs::{FileExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};
use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_DELETE, FILE_SHARE_READ};

pub(crate) const STATE: &str = "saved.state";
pub(crate) const STATE_TEMP: &str = "saved.tmp";
/// Names the restored state that the guest continued from last.
pub(crate) const RESUMED: &str = "resumed.txt";
/// The number of the state format that v0.23 started with. It follows 8 other
/// bytes in the file. Older states have lower numbers.
pub const ENCRYPTED_STATE: u32 = 6;
/// Replaces the start of `STATE` once the guest has continued from it.
const USED: [u8; 8] = *b"BLUEVMXX";
pub const DISCARD_WARNING: &str = "The guest loses everything it had not written to its disk, as after a power cut. The next start boots it normally.";

/// Shows whether a file has been written to since it was last looked at.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Stamp {
    len: u64,
    /// Last write in 100 ns units, as Windows stores it.
    modified: u64,
}

impl Stamp {
    pub(crate) fn of(path: &Path) -> Result<Self> {
        disk::regular(path)?;
        // Flushing also writes the file's time, which must survive a power cut.
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_DELETE)
            .open(path)
            .context("open the disk to record its state")?;
        file.sync_all()?;
        let info = file.metadata()?;
        Ok(Self {
            len: info.len(),
            modified: info.last_write_time(),
        })
    }
}

/// A state in a file that snapshots need as well.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct Shared {
    memory: Uuid,
    /// Differs every time the state is restored.
    turn: Uuid,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Suspended {
    pub created_utc: String,
    /// Size of the saved state on disk.
    pub bytes: u64,
    pub(crate) disk: Stamp,
    /// Without this, `STATE` belongs to this VM alone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    shared: Option<Shared>,
}

/// The saved state of a VM that a snapshot was taken of, with the settings that
/// its devices need.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Memory {
    pub(crate) id: Uuid,
    /// Size on disk.
    pub bytes: u64,
    pub resources: Resources,
    pub network: NetworkMode,
    /// The guest still has the address from this time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub joined: Option<Joined>,
}

fn filename(memory: Uuid) -> String {
    format!("memory-{memory}.state")
}

impl Memory {
    pub(crate) fn file(&self) -> String {
        filename(self.id)
    }

    /// Whether the file is still there. `dir` is the VM's own directory.
    pub(crate) fn check(&self, dir: &Path) -> Result<()> {
        let path = dir.join(self.file());
        let complete = disk::regular(&path).is_ok() && fs::metadata(&path)?.len() == self.bytes;
        ensure!(
            complete,
            "the saved memory of this snapshot is missing or incomplete. Clone the snapshot to use its disk"
        );
        Ok(())
    }

    /// Whether other programs could read the guest's memory from this file.
    /// Older versions of BlueVM did not encrypt it.
    pub fn is_unencrypted(&self, dir: &Path) -> Result<bool> {
        is_unencrypted(&dir.join(self.file()))
    }

    /// Continue from this memory again, once a layer has been put on its disk.
    pub(crate) fn suspended(&self, created_utc: String) -> Suspended {
        Suspended {
            created_utc,
            bytes: self.bytes,
            disk: Stamp::default(),
            shared: Some(Shared {
                memory: self.id,
                turn: Uuid::new_v4(),
            }),
        }
    }
}

fn is_unencrypted(path: &Path) -> Result<bool> {
    let mut format = [0; 4];
    let file = File::open(path).context("open the saved memory")?;
    ensure!(
        file.seek_read(&mut format, 8)? == format.len(),
        "the saved memory is incomplete"
    );
    Ok(u32::from_le_bytes(format) < ENCRYPTED_STATE)
}

impl Suspended {
    /// As for `Memory`.
    pub fn is_unencrypted(&self, dir: &Path) -> Result<bool> {
        is_unencrypted(&dir.join(self.file()))
    }

    pub(crate) fn file(&self) -> String {
        self.shared
            .map_or_else(|| STATE.into(), |s| filename(s.memory))
    }
}

impl Vm {
    /// The memory for a snapshot of this VM, if it is suspended. The state then
    /// gets a file of its own, which `Lease::fork` creates.
    pub(crate) fn share_state(&mut self) -> Option<Memory> {
        let (resources, network) = (self.resources(), self.network.mode);
        let joined = self.network.joined.clone();
        let saved = self.suspended.as_mut()?;
        let shared = saved.shared.get_or_insert_with(|| Shared {
            memory: Uuid::new_v4(),
            turn: Uuid::new_v4(),
        });
        Some(Memory {
            id: shared.memory,
            bytes: saved.bytes,
            resources,
            network,
            joined,
        })
    }
}

pub(crate) fn remove(path: &Path) -> Result<()> {
    if path.try_exists()? {
        disk::regular(path)?;
        fs::remove_file(path)?;
    }
    Ok(())
}

impl Lease {
    /// Where to write a new state. Removes what an interrupted save left.
    pub fn new_state_file(&self) -> Result<PathBuf> {
        let path = self.dir.join(STATE_TEMP);
        remove(&path).context("remove an unfinished saved state")?;
        Ok(path)
    }

    /// Put a finished state in place. It has no effect until `set_suspended`.
    pub fn publish_state(&self) -> Result<()> {
        remove(&self.dir.join(STATE))?;
        fs::rename(self.dir.join(STATE_TEMP), self.dir.join(STATE))?;
        Ok(())
    }

    /// Give the state of a suspended VM a second name for snapshots.
    pub(crate) fn link_state(&self, name: &str) -> Result<()> {
        let (own, shared) = (self.dir.join(STATE), self.dir.join(name));
        disk::regular(&own)?;
        if fs::hard_link(&own, &shared).is_err() {
            // Not every file system has hard links.
            fs::copy(&own, &shared).context("copy the saved memory")?;
            File::options().write(true).open(&shared)?.sync_all()?;
        }
        Ok(())
    }

    fn stamp_disk(&self) -> Result<Stamp> {
        let name = self
            .vm
            .active()
            .last()
            .map_or_else(|| DISK.into(), |&id| disk::filename(id));
        Stamp::of(&self.dir.join(name))
    }

    /// Bind the published state to the closed disk.
    pub fn set_suspended(&mut self, bytes: u64) -> Result<()> {
        let mut vm = self.vm.clone();
        vm.suspended = Some(Suspended {
            created_utc: timestamp(),
            bytes,
            disk: self.stamp_disk()?,
            shared: None,
        });
        self.commit(vm)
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

    fn is_used(&self, saved: &Suspended) -> Result<bool> {
        if let Some(shared) = saved.shared {
            return match fs::read_to_string(self.dir.join(RESUMED)) {
                Ok(turn) => Ok(turn == shared.turn.to_string()),
                Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
                Err(e) => Err(e.into()),
            };
        }
        let mut start = [0; USED.len()];
        let file = File::open(self.dir.join(STATE)).context("open the saved state")?;
        Ok(file.seek_read(&mut start, 0)? == start.len() && start == USED)
    }

    /// Make sure that a state is not used again, even after a power cut.
    fn mark_used(&self, saved: &Suspended) -> Result<()> {
        let file = if let Some(shared) = saved.shared {
            let path = self.dir.join(RESUMED);
            remove(&path)?;
            let mut file = File::create_new(&path)?;
            write!(file, "{}", shared.turn)?;
            file
        } else {
            let file = File::options().write(true).open(self.dir.join(STATE))?;
            ensure!(file.seek_write(&USED, 0)? == USED.len(), "incomplete write");
            file
        };
        Ok(file.sync_all()?)
    }

    /// The state to continue from, if the VM is suspended and its disk is still
    /// the same.
    pub fn saved_state(&mut self) -> Result<Option<PathBuf>> {
        if let Some(saved) = &self.vm.suspended {
            if !self.is_used(saved)? {
                ensure!(
                    saved.disk == self.stamp_disk()?,
                    "the disk has changed since the VM was suspended. Discard the saved state to boot normally"
                );
                return Ok(Some(self.dir.join(saved.file())));
            }
            // The host stopped while the resumed guest was running, before its
            // new configuration reached the disk.
            tracing::warn!("ignoring a saved state that was already used");
            self.discard()?;
        }
        if let Err(error) = self.remove_leftovers() {
            tracing::warn!(%error, "could not remove an unused saved state");
        }
        Ok(None)
    }

    /// Let the guest continue from its state, which is never used again. The
    /// disk can change once this returns.
    pub fn use_state(&mut self) -> Result<()> {
        let mut vm = self.vm.clone();
        let saved = vm.suspended.take().context("the VM is not suspended")?;
        let old = self.replace(vm)?;
        // vm.json alone could go back to its old contents in a power cut.
        if let Err(error) = self.mark_used(&saved) {
            self.replace(old)?;
            return Err(error.context("invalidate the saved state"));
        }
        self.remove_unused(&old);
        Ok(())
    }

    /// Give up the state of a VM that does not run.
    fn discard(&mut self) -> Result<()> {
        let mut vm = self.vm.clone();
        vm.suspended = None;
        self.commit(vm)
    }

    /// Delete state files that `vm.json` never referred to, or not any more.
    pub fn remove_leftovers(&self) -> Result<()> {
        if self
            .vm
            .suspended
            .as_ref()
            .is_none_or(|s| s.shared.is_some())
        {
            remove(&self.dir.join(STATE))?;
        }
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
        lease.discard()?;
        // The last error can only be about this state.
        let _ = fs::remove_file(lease.dir.join(ERROR));
        lease.remove_leftovers()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AudioMode, Changes, CloneOptions, Disk, Edit, SharedFolder, tests::sample};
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
            joined: Default::default(),
        };
        let resources = Resources {
            cpus: 1,
            memory_mib: 2048,
            display: vm.display,
            resolution: vm.resolution,
            audio: AudioMode::Off,
            microphone: false,
            clipboard: vm.clipboard,
        };
        let one_cpu = Changes {
            cpus: Some(1),
            ..Default::default()
        };
        let larger_disk = Changes {
            disk_gib: Some(32),
            ..Default::default()
        };
        let options = CloneOptions {
            name: "Copy".into(),
            ..Default::default()
        };
        let results = [
            lib.apply(id, network_off).err(),
            lib.set_resources(id, one_cpu).err(),
            lib.set_resources(id, larger_disk).err(),
            lib.settings(
                id,
                resources,
                vm.security(),
                32,
                None,
                None,
                vm.network.clone(),
                vec![],
            )
            .err(),
            lib.apply(id, Edit::AddShare(share)).err(),
            lib.apply(id, Edit::RemoveShare("x".into())).err(),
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
        lib.set_resources(id, one_cpu)?;
        Ok(())
    }

    #[test]
    fn state_belongs_to_one_disk() -> Result<()> {
        let (_root, lib, vm) = library()?;
        suspend(&lib, vm.id)?;
        let mut lease = lib.acquire(vm.id)?;
        let state = lease.dir.join(STATE);
        assert_eq!(lease.saved_state()?, Some(state.clone()));
        // Looking at the disk is harmless.
        drop(Disk::raw(File::open(lease.dir.join(DISK))?)?);
        assert_eq!(lease.saved_state()?, Some(state.clone()));
        std::thread::sleep(std::time::Duration::from_millis(20));
        let disk = lease.disk()?;
        disk.write_at(0, &[1; 512])?;
        disk.close()?;
        let error = lease.saved_state().unwrap_err().to_string();
        assert!(error.contains("disk has changed"), "{error}");
        lease.renew_suspended()?;
        lease.remove_leftovers()?;
        assert_eq!(lease.saved_state()?, Some(state.clone()));
        lease.use_state()?;
        assert!(!state.exists());
        // Leftovers go away at the next start.
        for name in [STATE, STATE_TEMP] {
            fs::write(lease.dir.join(name), b"unfinished")?;
        }
        assert_eq!(lease.saved_state()?, None);
        assert!(!state.exists() && !lease.dir.join(STATE_TEMP).exists());
        Ok(())
    }

    /// What a power cut can leave: the old vm.json, but the state is used.
    #[test]
    fn used_state_is_ignored_even_with_an_old_configuration() -> Result<()> {
        let (_root, lib, vm) = library()?;
        suspend(&lib, vm.id)?;
        let mut lease = lib.acquire(vm.id)?;
        let old = lease.vm.clone();
        // Keep the file from going away.
        let link = lease.dir.join("link");
        fs::hard_link(lease.dir.join(STATE), &link)?;
        lease.use_state()?;
        fs::rename(link, lease.dir.join(STATE))?;
        lease.replace(old)?;
        assert_eq!(lease.saved_state()?, None);
        assert!(lib.get(vm.id)?.suspended.is_none());
        assert!(!lease.dir.join(STATE).exists());
        Ok(())
    }

    #[test]
    fn state_survives_if_it_cannot_be_marked() -> Result<()> {
        let (_root, lib, vm) = library()?;
        suspend(&lib, vm.id)?;
        let mut lease = lib.acquire(vm.id)?;
        let state = lease.dir.join(STATE);
        let open = OpenOptions::new().read(true).share_mode(1).open(&state)?;
        assert!(lease.use_state().is_err());
        drop(open);
        assert!(lib.get(vm.id)?.suspended.is_some());
        assert_eq!(lease.saved_state()?, Some(state));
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
