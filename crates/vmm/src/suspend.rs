//! Save a running VM to disk and continue it later.
//!
//! No vCPU runs while the VM is saved or restored, so memory, vCPUs and devices
//! belong to one moment. If anything goes wrong on the way, the VM continues, or
//! it stays suspended if its disk is gone. A state is used only once, except in
//! a snapshot, which brings the disk back together with it.
use crate::{
    devices::{Board, SavedBoard},
    machine::Machine,
    pages::MIN_RUN,
    state::{self, Reader},
    topology::Platform,
    vcpu::{self, Host, Vcpu},
};
use anyhow::{Context, Result};
use bluevm_core::{Lease, Snapshot, secret::Key};
use serde::{Deserialize, Serialize};
use std::{fs, ops::Range, sync::Arc, time::Instant};

#[derive(Serialize, Deserialize)]
pub struct Saved {
    host: Host,
    /// Whether the installation ISO is attached.
    iso: bool,
    /// The same for the two CDs with Windows drivers.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    drivers: bool,
    /// For Windows guests. Restored before the vCPUs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    hyper_v: Option<vcpu::Shared>,
    vcpus: Vec<Vcpu>,
    board: SavedBoard,
}

impl Saved {
    pub fn host(&self) -> &Host {
        &self.host
    }

    pub fn iso(&self) -> bool {
        self.iso
    }

    pub fn drivers(&self) -> bool {
        self.drivers
    }

    /// The Hyper-V features that the guest knows.
    pub fn hyper_v(&self) -> Option<u64> {
        self.hyper_v.as_ref().map(|h| h.features)
    }

    /// Whether the guest has a drive whose disc can change.
    pub fn has_tray(&self) -> bool {
        self.board.pci.has_tray()
    }

    /// Whether the guest uses a `virtio-scsi` CD-ROM/DVD controller.
    pub fn has_dvd(&self) -> bool {
        self.board.pci.has_dvd()
    }

    /// Before v0.27 no guest had the device that returns memory to Windows.
    pub fn has_memory(&self) -> bool {
        self.board.pci.memory.is_some()
    }

    /// Before v0.18 only VMs with shared folders had the device for them.
    pub fn has_shares(&self) -> bool {
        self.board.pci.fs.is_some()
    }
}

/// What stays the same for as long as the guest lives, across suspends.
pub struct Origin {
    pub host: Host,
    pub iso: bool,
    pub drivers: bool,
}

/// A VM whose vCPUs have stopped so that its state can be saved.
pub struct Saver<'a> {
    pub machine: &'a mut Machine,
    pub board: &'a mut Board,
    pub lease: &'a mut Lease,
    pub origin: &'a Origin,
    /// Created in advance, because a suspend can happen while Windows signs
    /// the user out.
    pub key: &'a mut Option<Key>,
    /// For the worker of the disk, if it has to open again.
    pub wake: Arc<dyn Fn() + Send + Sync>,
}

type Progress<'a> = &'a (dyn Fn(u64, u64) + Sync);

impl Saver<'_> {
    /// Save the VM and close its disk. With an error inside, the VM can run on.
    /// With one outside, it is lost.
    pub fn suspend(mut self, progress: Progress) -> Result<Result<u64>> {
        let bytes = match self.save(false, progress) {
            Ok(bytes) => bytes,
            Err(error) => return Ok(Err(error)),
        };
        let Err(error) = self.stop(bytes) else {
            return Ok(Ok(bytes));
        };
        Ok(match self.run_on(bytes)? {
            None => Err(error),
            // This was successful in the end.
            Some(_) => Ok(bytes),
        })
    }

    /// Keep the VM as it is now in a snapshot, and let it run on. The second
    /// value is the reason if it could not, and is suspended instead.
    ///
    /// The VM is really suspended on the way. A power cut at any time leaves a
    /// disk with the memory that belongs to it, or one that boots.
    pub fn snapshot(
        mut self,
        name: String,
        progress: Progress,
    ) -> Result<(Result<Snapshot>, Option<anyhow::Error>)> {
        let saved = self
            .lease
            .check_snapshot(&name)
            .and_then(|()| self.save(true, progress));
        let bytes = match saved {
            Ok(bytes) => bytes,
            Err(error) => return Ok((Err(error), None)),
        };
        let snapshot = self
            .stop(bytes)
            .and_then(|()| self.lease.create_snapshot(name));
        Ok((snapshot, self.run_on(bytes)?))
    }

    /// Write and publish the state. The VM is frozen afterwards. If this fails
    /// it has not lost any time and can run on. `runs_on` says that it will
    /// anyway.
    fn save(&mut self, runs_on: bool, progress: Progress) -> Result<u64> {
        let partition = &self.machine.partition;
        partition.suspend_time().context("stop guest time")?;
        self.board.pause_time();
        let result = self.write(runs_on, progress);
        if result.is_err() {
            self.resume_time()?;
        }
        result
    }

    fn resume_time(&mut self) -> Result<()> {
        self.board.resume_time();
        let partition = &self.machine.partition;
        partition.resume_time().context("let guest time continue")
    }

    fn write(&mut self, runs_on: bool, progress: Progress) -> Result<u64> {
        let Self {
            machine,
            board,
            lease,
            origin,
            key,
            ..
        } = self;
        let path = lease.new_state_file()?;
        let began = Instant::now();
        board.quiesce(&machine.ram)?;
        let devices = began.elapsed();
        let hyper_v = match machine.platform {
            Platform::HyperV(features) => Some(vcpu::Shared::save(&machine.partition, features)?),
            _ => None,
        };
        let saved = Saved {
            host: origin.host.clone(),
            iso: origin.iso,
            drivers: origin.drivers,
            vcpus: vcpu::save(&machine.partition, machine.cpus, hyper_v.as_ref())?,
            hyper_v,
            board: board.save()?,
        };
        // The next state needs another key.
        let key = match key.take() {
            Some(key) => key,
            None => Key::create().context("encrypt the memory")?,
        };
        let blobs = board.pci.blobs();
        let pages = machine.ram.pages().clone();
        // The guest would otherwise take its whole RAM on Windows from now on.
        let zeros = |run: Range<usize>| {
            let run = run.start..run.end.min(pages.ram());
            if runs_on && run.start + MIN_RUN <= run.end {
                let _ = pages.discard(run);
            }
        };
        let memory = machine.image();
        let result =
            state::write(&path, &key, memory, &blobs, saved, &zeros, progress).and_then(|bytes| {
                // Find out now whether the configuration can still be written,
                // while the disk is open.
                lease.save()?;
                lease.publish_state()?;
                // The drive decides how long the guest stands still.
                let memory = began.elapsed() - devices;
                tracing::info!(bytes, ?devices, ?memory, "saved the memory");
                Ok(bytes)
            });
        if result.is_err() {
            let _ = fs::remove_file(&path);
        }
        result
    }

    /// Close the disk and let the state count.
    fn stop(&mut self, bytes: u64) -> Result<()> {
        self.board.pci.detach_disk()?;
        self.lease.set_suspended(bytes)
    }

    /// Continue with the disk that the VM has now. Returns the reason if that
    /// fails, and then the VM is suspended.
    fn run_on(&mut self, bytes: u64) -> Result<Option<anyhow::Error>> {
        let result = (|| {
            if let Some(vars) = self.lease.vars() {
                self.board
                    .move_firmware(&vars, self.lease.tpm().as_deref())?;
            }
            let disk = self.lease.disk()?;
            self.board.pci.attach_disk(disk, self.wake.clone())?;
            if self.lease.vm.suspended.is_some() {
                return self.lease.use_state();
            }
            if let Err(error) = self.lease.remove_leftovers() {
                tracing::warn!(%error, "could not remove an unused saved state");
            }
            Ok(())
        })();
        let Err(error) = result else {
            self.resume_time()?;
            return Ok(None);
        };
        // Without its disk the VM cannot run, but its state is complete.
        let _ = self.board.pci.detach_disk();
        match self.lease.vm.suspended {
            Some(_) => self.lease.renew_suspended()?,
            None => self.lease.set_suspended(bytes)?,
        }
        Ok(Some(error))
    }
}

/// Open the state of a suspended VM. Returns nothing if the VM should boot.
pub fn open(lease: &mut Lease) -> Result<Option<Reader<Saved>>> {
    let Some(path) = lease.saved_state()? else {
        return Ok(None);
    };
    let reader = Reader::<Saved>::open(&path)?;
    reader.state().host.check(&Host::current()?)?;
    Ok(Some(reader))
}

/// Restore the devices and vCPUs of a machine whose memory is loaded, and give
/// up the saved state. The guest may run once this returns.
pub fn restore(
    machine: &Machine,
    board: &mut Board,
    lease: &mut Lease,
    saved: Saved,
    blobs: Vec<Vec<u8>>,
) -> Result<Origin> {
    board.restore(saved.board, blobs, &machine.ram)?;
    if let Some(mappings) = board.mappings() {
        machine.remap(mappings)?;
    }
    if let Some(shared) = &saved.hyper_v {
        shared.restore(&machine.partition)?;
    }
    vcpu::restore(&machine.partition, machine.cpus, &saved.vcpus)?;
    lease.use_state()?;
    // The guest knows what time it was. Its agent can tell it what time it is.
    if let Some(serial) = &mut board.pci.serial {
        serial.correct_clock();
    }
    board.resume_time();
    machine
        .partition
        .resume_time()
        .context("start guest time")?;
    Ok(Origin {
        host: saved.host,
        iso: saved.iso,
        drivers: saved.drivers,
    })
}
