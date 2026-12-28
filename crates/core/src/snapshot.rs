//! A chain is ordered from the first overlay above disk.raw to the leaf.
//! Sharing an ancestor costs one UUID per snapshot. Only the active leaf
//! is writable. vm.json publishes all branches in a single rename.
use crate::{
    Disk, ERROR, Edit, Joined, Lease, Library, Memory, Uefi, Uuid, Vm, disk, suspend::Stamp,
    validate_name,
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    fs,
    path::Path,
};
use windows_sys::Win32::{Foundation::SYSTEMTIME, System::SystemInformation::GetSystemTime};

#[cfg(test)]
mod tests;

pub const MAX_DEPTH: usize = 8;
pub const SNAPSHOT_WARNING: &str = "The first snapshot upgrades this VM. Do not use it with BlueVM 0.18 or older afterwards: they lose the saved memory of snapshots, or stop listing this library. A snapshot is no backup. Export the VM for that.";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Snapshot {
    pub id: Uuid,
    pub name: String,
    pub created_utc: String,
    pub(crate) chain: Vec<Uuid>,
    /// `Vm::expand` when the snapshot was created.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) expand: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) uefi: Option<Uefi>,
    /// What the VM had in memory, unless it was shut down.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory: Option<Memory>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Storage {
    pub(crate) active: Vec<Uuid>,
    pub(crate) snapshots: Vec<Snapshot>,
    /// Size of disk.raw, if the disk has grown since the first snapshot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) base_gib: Option<u32>,
    /// ID of the VM when it got its first layer, if it has another one since it
    /// was imported. That layer still names it as its parent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) origin: Option<Uuid>,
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
    pub(crate) fn chains(&self) -> impl Iterator<Item = &[Uuid]> {
        std::iter::once(self.active.as_slice())
            .chain(self.snapshots.iter().map(|s| s.chain.as_slice()))
    }
    /// `uefi` is what the VM uses now.
    pub(crate) fn validate(&self, uefi: Option<&Uefi>) -> Result<()> {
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
            // The running guest changes its variables and its TPM. A snapshot
            // keeps its own.
            let separate = match (&s.uefi, uefi) {
                (None, None) => true,
                (Some(s), Some(uefi)) => {
                    s.vars != uefi.vars && (s.tpm.is_none() || s.tpm != uefi.tpm)
                }
                _ => false,
            };
            ensure!(separate, "invalid UEFI variables in a snapshot");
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
    /// Whether a snapshot with this name can be added.
    fn check_new(&self, name: &str) -> Result<()> {
        validate_snapshot_name(name)?;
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
        Ok(())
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
    /// What the first layer has as its parent.
    pub(crate) fn origin(&self) -> Uuid {
        let origin = self.storage.as_ref().and_then(|s| s.origin);
        origin.unwrap_or(self.id)
    }
    /// The files that this configuration needs besides disk.raw.
    pub(crate) fn files(&self) -> HashSet<String> {
        let chains = self.storage.iter().flat_map(Storage::chains);
        let layers = chains.flatten().copied().map(disk::filename);
        let memories = self.snapshots().iter().filter_map(|s| s.memory.as_ref());
        let suspended = self.suspended.as_ref().map(|s| s.file());
        let vars = self
            .snapshots()
            .iter()
            .filter_map(|s| s.uefi)
            .chain(self.uefi);
        layers
            .chain(memories.map(Memory::file))
            .chain(suspended)
            .chain(vars.flat_map(|uefi| uefi.files()))
            .collect()
    }

    /// Keep the VM as it is now in a snapshot, with its memory if it is
    /// suspended.
    fn remember(&mut self, name: String, created_utc: String) -> Result<Snapshot> {
        self.storage.get_or_insert_default().check_new(&name)?;
        let snapshot = Snapshot {
            id: Uuid::new_v4(),
            name,
            created_utc,
            chain: self.active().to_vec(),
            expand: self.expand,
            uefi: self.uefi,
            memory: self.share_state(),
        };
        let storage = self.storage.get_or_insert_default();
        storage.snapshots.insert(0, snapshot.clone());
        Ok(snapshot)
    }

    fn preserve(&mut self) -> Result<Snapshot> {
        let time = timestamp();
        let stem = format!("Before restore {time}");
        let mut name = stem.clone();
        let mut n = 2;
        while self
            .snapshots()
            .iter()
            .any(|s| s.name.eq_ignore_ascii_case(&name))
        {
            name = format!("{stem} ({n})");
            n += 1;
        }
        self.remember(name, time)
    }

    fn check_snapshot(&self, name: &str) -> Result<()> {
        ensure!(
            self.installed,
            "boot the installed system once before taking a snapshot"
        );
        match &self.storage {
            Some(storage) => storage.check_new(name),
            None => validate_snapshot_name(name),
        }
    }

    fn target(&self, id: Uuid) -> Result<&Snapshot> {
        self.snapshots()
            .iter()
            .find(|s| s.id == id)
            .context("snapshot no longer exists")
    }

    /// The VM after going back to a snapshot, and the snapshot that keeps what
    /// it is now. `dir` is the VM's own directory.
    fn restored(&self, target: Uuid, keep: bool, dir: &Path) -> Result<(Self, Option<Snapshot>)> {
        let mut vm = self.clone();
        let target = self.target(target)?.clone();
        if let Some(memory) = &target.memory {
            memory.check(dir)?;
        }
        let previous = keep.then(|| vm.preserve()).transpose()?;
        vm.storage.as_mut().context("no snapshots")?.active = target.chain;
        vm.expand = target.expand;
        vm.uefi = target.uefi;
        if let Some(windows) = &mut vm.windows {
            // The snapshot can be older than the tools.
            windows.ready = false;
        }
        vm.suspended = None;
        if let Some(memory) = target.memory {
            vm.set_resources(memory.resources);
            vm.network.mode = memory.network;
            vm.network.joined = memory.joined.clone();
            vm.suspended = Some(memory.suspended(target.created_utc));
        }
        Ok((vm, previous))
    }

    /// The settings that change with a snapshot, for people.
    pub fn restored_settings(&self, snapshot: &Snapshot) -> Vec<String> {
        let mut changes = Vec::new();
        let mut compare = |what: &str, now: String, then: String| {
            if now != then {
                changes.push(format!("{what}: {now} → {then}"));
            }
        };
        let on = |on| if on { "on" } else { "off" }.to_owned();
        let (a, b) = (self.uefi, snapshot.uefi);
        let [a, b] = [a, b].map(|uefi| uefi.map(|u| u.security()).unwrap_or_default());
        compare("TPM", on(a.tpm), on(b.tpm));
        compare("Secure Boot", on(a.secure_boot), on(b.secure_boot));
        let Some(memory) = &snapshot.memory else {
            return changes;
        };
        let (now, then) = (self.resources(), memory.resources);
        compare("vCPUs", now.cpus.to_string(), then.cpus.to_string());
        let mib = |n| format!("{n} MiB");
        compare("Memory", mib(now.memory_mib), mib(then.memory_mib));
        let (a, b) = (now.display, then.display);
        compare("Display adapter", a.to_string(), b.to_string());
        let (a, b) = (now.resolution, then.resolution);
        compare("Resolution", a.to_string(), b.to_string());
        compare("Audio", now.audio.to_string(), then.audio.to_string());
        compare("Microphone", on(now.microphone), on(then.microphone));
        let (a, b) = (now.clipboard, then.clipboard);
        compare("Clipboard", a.to_string(), b.to_string());
        let (a, b) = (self.network.mode, memory.network);
        compare("Network", a.to_string(), b.to_string());
        let joined = |joined: &Option<Joined>| match joined {
            Some(Joined { name, address }) => {
                let address = address.map(|a| format!(" ({a})")).unwrap_or_default();
                format!("{name}{address}")
            }
            None => "none".into(),
        };
        let (a, b) = (&self.network.joined, &memory.joined);
        compare("VM network", joined(a), joined(b));
        changes
    }
}

impl Lease {
    pub(crate) fn open_disk(&self, chain: &[Uuid], write: bool, recover: bool) -> Result<Disk> {
        Disk::open(
            &self.dir,
            self.vm.origin(),
            self.vm.sizes(),
            chain,
            write,
            recover,
        )
    }

    /// Open a disk to copy it. That must not change it, not even to repair it.
    pub(crate) fn open_clean(&self, chain: &[Uuid]) -> Result<Disk> {
        self.open_disk(chain, false, false).map_err(|e| {
            if e.downcast_ref::<vhdx::OpenError>()
                .is_some_and(|e| e.kind() == vhdx::OpenErrorKind::LogReplayRequired)
            {
                e.context("the disk needs recovery. Start the VM and shut it down cleanly first")
            } else {
                e
            }
        })
    }

    pub(crate) fn check_layers(&self) -> Result<()> {
        if let Some(storage) = &self.vm.storage {
            for chain in storage.chains() {
                self.open_disk(chain, false, chain == self.vm.active())?;
            }
        }
        Ok(())
    }

    /// Whether a snapshot can be taken with this name, before the VM stops for
    /// it.
    pub fn check_snapshot(&self, name: &str) -> Result<()> {
        self.vm.check_snapshot(name)
    }

    /// Continue as `vm` on a new layer that has its full disk size. The layer
    /// goes on top of the chain in `vm`, or replaces the present one. If the VM
    /// is suspended, its state from now on belongs to the new layer. A copy of
    /// the UEFI variables and the TPM in `vm` goes along with it.
    pub(crate) fn fork(&mut self, mut vm: Vm, compact: bool) -> Result<()> {
        let id = Uuid::new_v4();
        let chain = if compact {
            self.vm.active()
        } else {
            vm.active()
        };
        let source = self.open_disk(chain, false, chain == self.vm.active())?;
        let storage = vm.storage.get_or_insert_default();
        if compact {
            storage.active.clear();
        }
        storage.active.push(id);
        let uefi = vm.uefi.filter(|_| !compact);
        if let Some(uefi) = &uefi {
            vm.uefi = Some(uefi.renamed());
        }
        vm.version = vm.needed_version();
        vm.validate()?;
        let layer = disk::filename(id);
        let old = self.vm.files();
        let new: Vec<_> = vm.files().difference(&old).cloned().collect();
        let result = (|| {
            let own: Vec<_> = vm.uefi.iter().flat_map(|uefi| uefi.files()).collect();
            if let (Some(uefi), Some(copy)) = (uefi, &vm.uefi) {
                uefi.copy(&self.dir, copy, &self.dir)?;
            }
            // Only a snapshot of a suspended VM adds anything else.
            for name in &new {
                if *name != layer && !own.contains(name) {
                    self.link_state(name)?;
                }
            }
            let size = vm.sizes().disk;
            source.child(&self.dir, vm.origin(), id, size, compact)?;
            vm.expand |= source.capacity() < size;
            drop(source);
            if let Some(saved) = &mut vm.suspended {
                saved.disk = Stamp::of(&self.dir.join(&layer))?;
            }
            self.commit(vm)
        })();
        if result.is_err() {
            for name in &new {
                let _ = fs::remove_file(self.dir.join(name));
            }
        }
        result
    }

    /// Keep the VM as it is, with its memory if it is suspended.
    pub fn create_snapshot(&mut self, name: String) -> Result<Snapshot> {
        self.check_snapshot(&name)?;
        let mut vm = self.vm.clone();
        let snapshot = vm.remember(name, timestamp())?;
        self.fork(vm, false)?;
        Ok(snapshot)
    }
}

impl Library {
    /// Also works for a suspended VM, whose memory the snapshot then includes.
    pub fn create_snapshot(&self, id: Uuid, name: String) -> Result<Snapshot> {
        let mut lease = self.acquire(id)?;
        lease.check_snapshot(&name)?;
        lease.saved_state()?;
        lease.create_snapshot(name)
    }

    /// Whether `restore_snapshot` can work, before a running VM stops for it.
    pub fn check_restore(&self, id: Uuid, target: Uuid, keep: bool) -> Result<()> {
        self.get(id)?
            .restored(target, keep, &self.dir(id))
            .map(drop)
    }

    /// The VM is suspended afterwards if the snapshot includes memory. `keep`
    /// makes a snapshot of what the VM is now, with its memory if it is
    /// suspended.
    pub fn restore_snapshot(&self, id: Uuid, target: Uuid, keep: bool) -> Result<Option<Snapshot>> {
        let mut lease = self.acquire(id)?;
        if keep {
            lease.saved_state()?;
            // Finish recovery of a dirty active layer before it becomes immutable.
            lease.open_disk(lease.vm.active(), false, true)?;
        }
        let (vm, previous) = lease.vm.restored(target, keep, &lease.dir)?;
        lease.fork(vm, false)?;
        // It was about the state that the VM is no longer in.
        let _ = fs::remove_file(lease.dir.join(ERROR));
        Ok(previous)
    }

    pub fn delete_snapshot(&self, id: Uuid, target: Uuid) -> Result<()> {
        self.apply(id, Edit::DeleteSnapshot(target)).map(drop)
    }

    pub fn compact(&self, id: Uuid) -> Result<()> {
        let mut lease = self.acquire(id)?;
        ensure!(lease.vm.depth() > 1, "nothing to consolidate");
        lease.saved_state()?;
        lease.fork(lease.vm.clone(), true)
    }
}
