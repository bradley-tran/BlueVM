//! A chain is ordered from the first overlay above disk.raw to the leaf.
//! Sharing an ancestor costs one UUID per snapshot. Only the active leaf
//! is writable. vm.json publishes all branches in a single rename.
use crate::{Disk, Lease, Library, Uuid, Vm, disk, validate_name};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    fs,
};
use windows_sys::Win32::{Foundation::SYSTEMTIME, System::SystemInformation::GetSystemTime};

#[cfg(test)]
mod tests;

pub const MAX_DEPTH: usize = 8;
pub const SNAPSHOT_WARNING: &str = "The first snapshot upgrades this VM. Older BlueVM versions may stop listing this library. Back up the whole VM folder while stopped.";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Snapshot {
    pub id: Uuid,
    pub name: String,
    pub created_utc: String,
    pub(crate) chain: Vec<Uuid>,
    /// `Vm::expand` when the snapshot was created.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) expand: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Storage {
    active: Vec<Uuid>,
    snapshots: Vec<Snapshot>,
    /// Size of disk.raw, if the disk has grown since the first snapshot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) base_gib: Option<u32>,
}

pub(crate) fn timestamp() -> String {
    let mut t = SYSTEMTIME::default();
    // SAFETY: GetSystemTime fills the supplied SYSTEMTIME with UTC.
    unsafe { GetSystemTime(&mut t) };
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond
    )
}

pub fn validate_snapshot_name(name: &str) -> Result<()> {
    validate_name(name).context("Choose a snapshot name of 1–64 bytes without surrounding spaces, leading dashes, control characters or UUIDs.")
}

impl Storage {
    fn chains(&self) -> impl Iterator<Item = &[Uuid]> {
        std::iter::once(self.active.as_slice())
            .chain(self.snapshots.iter().map(|s| s.chain.as_slice()))
    }
    pub(crate) fn validate(&self) -> Result<()> {
        let mut names = HashSet::new();
        let mut ids = HashSet::new();
        let head = self.active.last().context("no writable layer")?;
        ensure!(
            self.active.len() <= MAX_DEPTH,
            "active chain exceeds depth limit"
        );
        for s in &self.snapshots {
            validate_snapshot_name(&s.name)?;
            ensure!(
                names.insert(s.name.to_lowercase()) && ids.insert(s.id),
                "duplicate snapshot"
            );
            ensure!(
                s.chain.len() < MAX_DEPTH && !s.chain.contains(head),
                "invalid snapshot chain"
            );
        }
        let mut parents = HashMap::new();
        for chain in self.chains() {
            let mut parent = None;
            for &id in chain {
                ensure!(
                    !id.is_nil()
                        && parents
                            .insert(id, parent)
                            .is_none_or(|other| other == parent),
                    "invalid layer ID, cycle or conflicting parents"
                );
                parent = Some(id);
            }
        }
        Ok(())
    }
    fn remember(&mut self, name: String, created_utc: String, expand: bool) -> Result<Snapshot> {
        validate_snapshot_name(&name)?;
        ensure!(
            !self
                .snapshots
                .iter()
                .any(|s| s.name.to_lowercase() == name.to_lowercase()),
            "a snapshot named {name} already exists"
        );
        ensure!(
            self.active.len() < MAX_DEPTH,
            "consolidate the active disk before saving another snapshot"
        );
        let s = Snapshot {
            id: Uuid::new_v4(),
            name,
            created_utc,
            chain: self.active.clone(),
            expand,
        };
        self.snapshots.insert(0, s.clone());
        Ok(s)
    }
    fn preserve(&mut self, expand: bool) -> Result<Snapshot> {
        let time = timestamp();
        let stem = format!("Before restore {time}");
        let mut name = stem.clone();
        let mut n = 2;
        while self
            .snapshots
            .iter()
            .any(|s| s.name.eq_ignore_ascii_case(&name))
        {
            name = format!("{stem} ({n})");
            n += 1;
        }
        self.remember(name, time, expand)
    }
}

impl Vm {
    pub fn snapshots(&self) -> &[Snapshot] {
        self.storage
            .as_ref()
            .map_or(&[], |s| s.snapshots.as_slice())
    }
    pub fn snapshot(&self, name: &str) -> Result<&Snapshot> {
        let id = name.parse::<Uuid>().ok();
        self.snapshots()
            .iter()
            .find(|s| Some(s.id) == id || s.name.to_lowercase() == name.to_lowercase())
            .with_context(|| format!("no snapshot named {name} in {}", self.name))
    }
    pub(crate) fn active(&self) -> &[Uuid] {
        self.storage.as_ref().map_or(&[], |s| s.active.as_slice())
    }
    pub fn depth(&self) -> usize {
        self.active().len()
    }
    pub(crate) fn layer_files(&self) -> HashSet<String> {
        self.storage
            .iter()
            .flat_map(Storage::chains)
            .flatten()
            .copied()
            .map(disk::filename)
            .collect()
    }
}

impl Lease {
    pub(crate) fn open_disk(&self, chain: &[Uuid], write: bool, recover: bool) -> Result<Disk> {
        Disk::open(
            &self.dir,
            self.vm.id,
            self.vm.sizes(),
            chain,
            write,
            recover,
        )
    }

    pub(crate) fn check_layers(&self) -> Result<()> {
        if let Some(storage) = &self.vm.storage {
            for chain in storage.chains() {
                self.open_disk(chain, false, chain == self.vm.active())?;
            }
        }
        Ok(())
    }

    fn publish(&mut self, storage: Storage) -> Result<()> {
        let previous = self.vm.layer_files();
        self.vm.version = 2;
        self.vm.storage = Some(storage);
        self.save()?;
        // Nothing is removed until after the new active disk and every
        // retained snapshot have been committed. Never glob for orphans.
        for path in previous.difference(&self.vm.layer_files()) {
            if let Err(e) = fs::remove_file(self.dir.join(path)) {
                tracing::warn!(%path, error=%e, "unused layer retained");
            }
        }
        Ok(())
    }

    /// Continue on a new layer that has the VM's full disk size.
    pub(crate) fn fork(&mut self, mut storage: Storage, compact: bool) -> Result<()> {
        let id = Uuid::new_v4();
        let chain = if compact {
            self.vm.active()
        } else {
            &storage.active
        };
        let source = self.open_disk(chain, false, chain == self.vm.active())?;
        storage.active.push(id);
        storage.validate()?;
        let size = self.vm.sizes().disk;
        source.child(&self.dir, self.vm.id, id, size, compact)?;
        self.vm.expand |= source.capacity() < size;
        drop(source);
        let path = self.dir.join(disk::filename(id));
        if let Err(e) = self.publish(storage) {
            let _ = fs::remove_file(path);
            return Err(e);
        }
        Ok(())
    }
}

impl Library {
    pub fn create_snapshot(&self, id: Uuid, name: String) -> Result<Snapshot> {
        let mut lease = self.edit(id)?;
        ensure!(
            lease.vm.installed,
            "boot the installed system once and shut down before taking a snapshot"
        );
        let mut storage = lease.vm.storage.clone().unwrap_or_else(|| Storage {
            active: vec![],
            snapshots: vec![],
            base_gib: None,
        });
        let snapshot = storage.remember(name, timestamp(), lease.vm.expand)?;
        lease.fork(storage, false)?;
        Ok(snapshot)
    }

    pub fn restore_snapshot(&self, id: Uuid, target: Uuid, keep: bool) -> Result<Option<Snapshot>> {
        let mut lease = self.edit(id)?;
        let mut storage = lease.vm.storage.clone().context("no snapshots")?;
        let Snapshot { chain, expand, .. } = storage
            .snapshots
            .iter()
            .find(|s| s.id == target)
            .context("snapshot no longer exists")?
            .clone();
        // Finish recovery of a dirty active layer before it becomes immutable.
        lease.open_disk(lease.vm.active(), false, true)?;
        let previous = keep
            .then(|| storage.preserve(lease.vm.expand))
            .transpose()?;
        storage.active = chain;
        lease.vm.expand = expand;
        lease.fork(storage, false)?;
        Ok(previous)
    }

    pub fn delete_snapshot(&self, id: Uuid, target: Uuid) -> Result<()> {
        let mut lease = self.edit(id)?;
        let mut storage = lease.vm.storage.clone().context("no snapshots")?;
        let Some(index) = storage.snapshots.iter().position(|s| s.id == target) else {
            bail!("snapshot no longer exists");
        };
        lease.open_disk(&storage.snapshots[index].chain, false, false)?;
        storage.snapshots.remove(index);
        lease.publish(storage)
    }

    pub fn compact(&self, id: Uuid) -> Result<()> {
        let mut lease = self.edit(id)?;
        ensure!(lease.vm.depth() > 1, "nothing to consolidate");
        let mut storage = lease.vm.storage.clone().context("no layers")?;
        storage.active.clear();
        lease.fork(storage, true)
    }
}
