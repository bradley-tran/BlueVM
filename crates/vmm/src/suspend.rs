//! Save a running VM to disk and continue it later.
//!
//! No vCPU runs while the VM is saved or restored, so memory, vCPUs and devices
//! belong to one moment. Until the state is complete on disk, every error lets
//! the VM continue. Once a VM has been resumed, its state is never used again.
use crate::{
    devices::{Board, SavedBoard},
    machine::Machine,
    state::{self, Reader},
    vcpu::{self, Host, Vcpu},
};
use anyhow::{Context, Result, ensure};
use bluevm_core::Lease;
use serde::{Deserialize, Serialize};
use std::fs;

#[derive(Serialize, Deserialize)]
pub struct Saved {
    host: Host,
    /// Whether the installation ISO is attached.
    iso: bool,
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

    /// Before v0.18 only VMs with shared folders had the device for them.
    pub fn has_shares(&self) -> bool {
        self.board.pci.fs.is_some()
    }
}

/// What stays the same for as long as the guest lives, across suspends.
pub struct Origin {
    pub host: Host,
    pub iso: bool,
}

/// Write and publish the state. The VM is frozen afterwards. If this fails it
/// has not lost any time and can run on.
pub fn save(
    machine: &mut Machine,
    board: &mut Board,
    lease: &Lease,
    origin: &Origin,
    progress: &(dyn Fn(u64, u64) + Sync),
) -> Result<u64> {
    machine
        .partition
        .suspend_time()
        .context("stop guest time")?;
    board.pause_time();
    let result = write(machine, board, lease, origin, progress);
    if result.is_err() {
        board.resume_time();
        machine
            .partition
            .resume_time()
            .context("let guest time continue")?;
    }
    result
}

fn write(
    machine: &mut Machine,
    board: &mut Board,
    lease: &Lease,
    origin: &Origin,
    progress: &(dyn Fn(u64, u64) + Sync),
) -> Result<u64> {
    let path = lease.new_state_file()?;
    board.quiesce(&machine.ram)?;
    let saved = Saved {
        host: origin.host.clone(),
        iso: origin.iso,
        vcpus: vcpu::save(&machine.partition, machine.cpus)?,
        board: board.save()?,
    };
    let result = state::write(&path, machine.image(), &board.pci.blobs(), saved, progress)
        .and_then(|bytes| {
            // After this point the disk closes and the VM cannot continue. Find
            // out now whether its configuration can still be written.
            lease.save()?;
            lease.publish_state()?;
            Ok(bytes)
        });
    if result.is_err() {
        let _ = fs::remove_file(&path);
    }
    result
}

/// Open the state of a suspended VM. Returns nothing if the VM should boot.
pub fn open(lease: &mut Lease) -> Result<Option<Reader<Saved>>> {
    let path = lease.state_file();
    if lease.vm.suspended.is_some() && state::is_used(&path)? {
        // The host stopped while the resumed guest was running, before its
        // new configuration reached the disk.
        tracing::warn!("ignoring a saved state that was already used");
        lease.clear_suspended()?;
    }
    if lease.vm.suspended.is_none() {
        if let Err(error) = lease.remove_state_files() {
            tracing::warn!(%error, "could not remove an unused saved state");
        }
        return Ok(None);
    }
    lease.check_disk_unchanged()?;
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
    vcpu::restore(&machine.partition, machine.cpus, &saved.vcpus)?;
    let suspended = lease.vm.suspended.clone();
    ensure!(suspended.is_some(), "the VM is not suspended");
    lease.clear_suspended()?;
    // vm.json alone could go back to its old contents in a power cut.
    if let Err(error) = state::mark_used(&lease.state_file()) {
        lease.vm.suspended = suspended;
        lease.save()?;
        return Err(error);
    }
    if let Err(error) = lease.remove_state_files() {
        tracing::warn!(%error, "could not remove the used state");
    }
    // The guest knows what time it was. Its agent can tell it what time it is.
    board.pci.serial.correct_clock();
    board.resume_time();
    machine
        .partition
        .resume_time()
        .context("start guest time")?;
    Ok(Origin {
        host: saved.host,
        iso: saved.iso,
    })
}
