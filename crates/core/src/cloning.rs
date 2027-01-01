//! A clone is a new VM without snapshots. Only the final directory rename makes it visible.
use crate::{
    AudioMode, ClipboardMode, DISK, Disk, DisplayMode, InventoryError, Join, Lease, Library,
    Network, NetworkMode, Resolution, Uuid, Vm, Windows, lock,
};
use anyhow::{Context, Result, ensure};
use std::{fs, ops::ControlFlow, path::Path};

pub const CLONE_WARNING: &str = "The clone keeps the Linux hostname, machine ID, accounts and SSH host keys. Shared folders and port forwards are cleared.";
const WINDOWS_CLONE_WARNING: &str = "The clone keeps the Windows computer name, security ID and accounts, and needs its own Windows license. Shared folders and port forwards are cleared.";

impl Vm {
    pub fn clone_warning(&self) -> &'static str {
        match self.windows {
            Some(_) => WINDOWS_CLONE_WARNING,
            None => CLONE_WARNING,
        }
    }
}

#[derive(Debug, Default)]
pub struct CloneOptions {
    pub name: String,
    pub snapshot: Option<Uuid>,
    pub cpus: Option<u32>,
    pub memory_mib: Option<u32>,
    pub display: Option<DisplayMode>,
    pub resolution: Option<Resolution>,
    pub audio: Option<AudioMode>,
    pub microphone: Option<bool>,
    pub clipboard: Option<ClipboardMode>,
    pub network: Option<NetworkMode>,
    pub join: Join,
}

#[derive(Debug, Clone, Copy)]
pub struct Progress {
    /// For a clone, bytes of its disk including holes.
    pub processed: u64,
    pub total: u64,
}

impl Library {
    /// Hold the source lease until publication or cleanup. Return Break from
    /// progress to cancel before publication, including at the final update.
    pub fn clone_vm(
        &self,
        source: Uuid,
        options: CloneOptions,
        mut progress: impl FnMut(Progress) -> ControlFlow<()>,
    ) -> Result<Vm> {
        let lease = self.edit(source)?;
        let original = &lease.vm;
        ensure!(
            original.installed,
            "boot the installed system once and shut down before cloning"
        );
        let (chain, expand, uefi) = match options.snapshot {
            None => (original.active(), original.expand, original.uefi),
            Some(id) => {
                let snapshot = original
                    .snapshots()
                    .iter()
                    .find(|s| s.id == id)
                    .context("snapshot no longer exists")?;
                (snapshot.chain.as_slice(), snapshot.expand, snapshot.uefi)
            }
        };
        let audio = options.audio.unwrap_or(original.audio);
        let mut vm = Vm {
            version: 1,
            id: Uuid::new_v4(),
            name: options.name,
            installed: true,
            uefi: uefi.map(|uefi| uefi.renamed()),
            bios: original.bios,
            ide: original.ide,
            bsd: original.bsd,
            windows: original.windows.clone().map(|windows| Windows {
                // A snapshot can be older than the tools.
                ready: windows.ready && options.snapshot.is_none(),
                ..windows
            }),
            storage: None,
            disk_gib: original.disk_gib,
            iso: original.iso.clone(),
            installer_id: original.installer_id,
            custom_iso: original.custom_iso.clone(),
            cpus: options.cpus.unwrap_or(original.cpus),
            memory_mib: options.memory_mib.unwrap_or(original.memory_mib),
            display: options.display.unwrap_or(original.display),
            resolution: options.resolution.unwrap_or(original.resolution),
            audio,
            microphone: options
                .microphone
                .unwrap_or(original.microphone && audio == AudioMode::On),
            clipboard: options.clipboard.unwrap_or(original.clipboard),
            network: Network {
                mode: options.network.unwrap_or(original.network.mode),
                forwards: Vec::new(),
                joined: options.join.after(original.network.joined.clone()),
            },
            shares: Vec::new(),
            disc: None,
            suspended: None,
            expand,
            resume_after_sign_in: false,
        };
        vm.version = vm.needed_version();
        vm.validate()?;
        self.check_new_name(&vm)?;
        // A normal boot can replay the leaf's log. Cloning must never do so.
        let disk = lease.open_clean(chain)?;
        // A snapshot can predate the last change of the disk size.
        vm.expand |= disk.capacity() < vm.sizes().disk;
        let mut report = |processed| {
            if progress(Progress {
                processed,
                total: disk.capacity(),
            })
            .is_break()
            {
                return Err(InventoryError::Canceled.into());
            }
            Ok(())
        };
        report(0)?;
        self.publish(vm, "cloning", |vm, stage| {
            let dest = Disk::create_sparse(stage, vm.disk_gib)?;
            disk.flatten(&dest, &mut report)?;
            dest.close().context("flush cloned disk")?;
            if let (Some(source), Some(copy)) = (uefi, &vm.uefi) {
                source.copy(&lease.dir, copy, stage)?;
            }
            report(disk.capacity())
        })
    }
    /// Add a VM whose directory `fill` prepares. Nobody sees it before it is
    /// complete, and nothing stays behind after an error. `fill` may only create
    /// files that belong to the VM. Returns the VM as it was saved.
    pub(crate) fn publish(
        &self,
        mut vm: Vm,
        job: &str,
        fill: impl FnOnce(&Vm, &Path) -> Result<()>,
    ) -> Result<Vm> {
        let stage = self.0.join(format!(".{job}-{}", Uuid::new_v4()));
        fs::create_dir(&stage).context("create staging directory")?;
        let result = fill(&vm, &stage).and_then(|()| {
            // Do not hold the library lock across disk I/O or callbacks.
            let _guard = self.lock()?;
            self.check_new_name(&vm)?;
            self.assign_address(&mut vm, None)?;
            Lease {
                vm: vm.clone(),
                dir: stage.clone(),
                _guard: lock(&stage.join("run.lock"))?,
            }
            .save()?;
            fs::rename(&stage, self.dir(vm.id)).context("add the VM to the library")
        });
        if let Err(e) = result {
            // Only remove known staging files. Never sweep abandoned jobs.
            let files = [DISK, "run.lock", "vm.tmp", "vm.json"].map(str::to_owned);
            for file in files.into_iter().chain(vm.files()) {
                let path = stage.join(file);
                if crate::disk::regular(&path).is_ok() {
                    let _ = fs::remove_file(path);
                }
            }
            fs::remove_dir(&stage)
                .with_context(|| format!("{e:#}. Could not clean up {}", stage.display()))?;
            return Err(e);
        }
        Ok(vm)
    }
}
