//! PCI bus managing fixed modern Virtio 1.0 slots 1..=10 with MSI-X BAR1 MMIO
//! and wire-OR INTx fallback routed to I/O APIC GSIs 16..=23.
use super::{
    ahci::{Ahci, SavedAhci},
    block::{Block, SavedBlock},
    disc::Tray,
    fs::{Fs, SavedFs},
    gpu::{self, Gpu, SavedGpu},
    hda::{Hda, SavedHda},
    ide::{Ide, SavedIde},
    ioapic::{InterruptSink, IoApic},
    machine::Ram,
    memory::{self, Memory, SavedMemory},
    net::{Net, SavedNet},
    q35::{LPC_SLOT, Q35},
    rng::{Rng, SavedRng},
    scsi::{SavedScsi, Scsi},
    serial::{SavedSerial, Serial},
    sound::{self, SavedSound, Sound},
    storage::FlushPolicy,
    tablet::{SavedTablet, Tablet},
    video::Video,
};
use anyhow::{Context, Result, bail, ensure};
use bluevm_core::{Disk, windows::Patch};
use serde::{Deserialize, Serialize};
use std::{
    fs::File,
    path::PathBuf,
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

const DISK_SLOT: u32 = 1;
/// The installation ISO, or the DVD drive of an installed Linux guest.
const ISO_SLOT: u32 = 2;
const SUBSYSTEM_ID: usize = 0x2e;
const DRAIN_LIMIT: Duration = Duration::from_secs(30);

/// How the guest sees its disk and the ISOs. An installed guest has a DVD drive
/// whose disc can change, unless an older version of BlueVM suspended it.
pub enum Drives {
    /// Virtio disks. The ISO installs the system.
    Virtio(Option<File>),
    /// A virtio disk, and a virtio DVD drive.
    VirtioAndTray(Tray),
    /// A virtio disk, and a fixed virtio-scsi ISO CD-ROM (for BIOS installs).
    VirtioAndIso(PathBuf, File),
    /// Legacy PIIX3 PCI-IDE (ATA disk + ATAPI CD-ROM) for ReactOS and older BIOS OSes.
    Ide {
        tray: Option<Tray>,
        iso: Option<(PathBuf, File)>,
        installing: bool,
    },
    /// SATA, with a DVD drive for each ISO.
    Sata {
        tray: Option<Tray>,
        dvds: Vec<(File, Vec<Patch>)>,
        installing: bool,
    },
}

pub struct Pci {
    address: u32,
    /// The chipset of VMs with UEFI firmware.
    q35: Option<Q35>,
    /// The framebuffer of such VMs, unless they only have a virtio display.
    pub video: Option<Video>,
    flush: FlushPolicy,
    /// The drives of a Windows guest. All others have the next two.
    sata: Option<Ahci>,
    /// Legacy PCI-IDE drives for ReactOS / older BIOS guests.
    pub ide: Option<Ide>,
    disk: Option<Block>,
    iso: Option<Block>,
    /// The DVD drive, in the place of `iso`.
    dvd: Option<Scsi>,
    net: Option<Net>,
    pub tablet: Option<Tablet>,
    sound: Option<Sound>,
    /// The sound device of a Windows or legacy IDE guest.
    pub hda: Option<Hda>,
    fs: Option<Fs>,
    pub gpu: Option<Gpu>,
    pub serial: Option<Serial>,
    pub rng: Option<Rng>,
    /// Missing if a version before v0.27 suspended the guest, or in IDE mode.
    pub memory: Option<Memory>,
}

#[derive(Serialize, Deserialize)]
pub struct SavedPci {
    address: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    q35: Option<Q35>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    video: Option<Video>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sata: Option<SavedAhci>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ide: Option<SavedIde>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    disk: Option<SavedBlock>,
    iso: Option<SavedBlock>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    dvd: Option<SavedScsi>,
    net: Option<SavedNet>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tablet: Option<SavedTablet>,
    sound: Option<SavedSound>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    hda: Option<SavedHda>,
    pub fs: Option<SavedFs>,
    gpu: Option<SavedGpu>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    serial: Option<SavedSerial>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rng: Option<SavedRng>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory: Option<SavedMemory>,
}

impl SavedPci {
    /// Before v0.24 no VM had a drive whose disc can change.
    pub fn has_tray(&self) -> bool {
        self.dvd.is_some()
            || self.sata.as_ref().is_some_and(SavedAhci::has_tray)
            || self.ide.as_ref().is_some_and(SavedIde::has_tray)
    }

    pub fn has_dvd(&self) -> bool {
        self.dvd.is_some()
    }
}

/// Restore an optional device, which must exist on both sides or on neither.
pub fn restore<D, S>(
    device: &mut Option<D>,
    saved: Option<S>,
    restore: impl FnOnce(&mut D, S) -> Result<()>,
) -> Result<()> {
    match (device, saved) {
        (Some(device), Some(saved)) => restore(device, saved),
        (None, None) => Ok(()),
        _ => bail!("the VM's settings have changed since it was suspended"),
    }
}

impl Pci {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        disk: Disk,
        drives: Drives,
        net: Option<Net>,
        sound: Option<Sound>,
        fs: Option<Fs>,
        gpu: Option<Gpu>,
        serial: Option<Serial>,
        cpus: u32,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Self> {
        let ide_only = matches!(drives, Drives::Ide { .. });
        let installing = match &drives {
            Drives::Virtio(iso) => iso.is_some(),
            Drives::VirtioAndTray(_) => false,
            Drives::VirtioAndIso(_, _) => true,
            Drives::Ide { installing, .. } => *installing,
            Drives::Sata { installing, .. } => *installing,
        };
        let flush = if installing {
            FlushPolicy::Deferred
        } else {
            FlushPolicy::Durable
        };
        let virtio = |disk, wake| Block::new(DISK_SLOT as u8, disk, false, flush, cpus, wake);
        let (sata, ide, disk, iso, dvd) = match drives {
            Drives::Sata { tray, dvds, .. } => {
                let sata = Ahci::new(DISK_SLOT as u8, disk, tray, dvds, flush, wake)?;
                (Some(sata), None, None, None, None)
            }
            Drives::Ide { tray, iso, .. } => {
                let iso_ref = iso.as_ref().map(|(p, f)| (p.as_path(), f));
                let ide = match iso_ref {
                    Some((p, f)) => Ide::new(disk, tray, Some((p, f.try_clone()?)), flush)?,
                    None => Ide::new(disk, tray, None, flush)?,
                };
                (None, Some(ide), None, None, None)
            }
            Drives::Virtio(iso) => {
                let disk = virtio(disk, wake.clone())?;
                let iso = iso
                    .map(Disk::raw)
                    .transpose()?
                    .map(|d| Block::new(ISO_SLOT as u8, d, true, FlushPolicy::Durable, 1, wake))
                    .transpose()?;
                (None, None, Some(disk), iso, None)
            }
            Drives::VirtioAndTray(tray) => {
                let disk = virtio(disk, wake.clone())?;
                let dvd = Scsi::new(ISO_SLOT as u8, tray, wake)?;
                (None, None, Some(disk), None, Some(dvd))
            }
            Drives::VirtioAndIso(path, file) => {
                let disk = virtio(disk, wake.clone())?;
                let dvd = Scsi::fixed(ISO_SLOT as u8, &path, file, wake)?;
                (None, None, Some(disk), None, Some(dvd))
            }
        };
        Ok(Self {
            address: 0,
            q35: None,
            video: None,
            flush,
            sata,
            ide,
            disk,
            iso,
            dvd,
            net,
            tablet: (!ide_only).then(Tablet::new),
            sound,
            hda: None,
            fs,
            gpu,
            serial,
            rng: (!ide_only).then(Rng::new),
            memory: None,
        })
    }

    /// Become the bus of a Q35 machine. Its firmware finds the devices without
    /// addresses, as after a reset, and assigns them.
    pub fn use_q35(&mut self, video: Option<Video>, ram: &Ram, sink: &dyn InterruptSink) {
        self.q35 = Some(Q35::new());
        self.video = video;
        for slot in 1..LPC_SLOT {
            for (offset, width) in [(4, 2), (16, 4), (20, 4), (24, 4), (28, 4), (32, 4)] {
                self.config(ram, slot << 3, offset, width, Some(0), sink);
            }
        }
    }

    /// Close the system disk of a VM that does not run. Quiesce it first.
    pub fn detach_disk(&mut self) -> Result<()> {
        match (&mut self.sata, &mut self.ide, &mut self.disk) {
            (Some(sata), _, _) => sata.detach(),
            (_, Some(ide), _) => ide.detach(),
            (None, None, Some(disk)) => disk.detach(),
            (None, None, None) => Ok(()),
        }
        .context("close system disk")
    }

    pub fn attach_disk(&mut self, disk: Disk, wake: Arc<dyn Fn() + Send + Sync>) -> Result<()> {
        match (&mut self.sata, &mut self.ide, &mut self.disk) {
            (Some(sata), _, _) => sata.attach(disk, self.flush, wake),
            (_, Some(ide), _) => ide.attach(disk, self.flush),
            (None, None, Some(block)) => block.attach(disk, self.flush, wake),
            (None, None, None) => Ok(()),
        }
    }

    /// Complete all outstanding requests and flush the disk.
    pub fn quiesce(&mut self, ram: &Ram, sink: &dyn InterruptSink) -> Result<()> {
        let deadline = Instant::now() + DRAIN_LIMIT;
        loop {
            self.poll(ram, sink);
            let busy = if self.disk.as_ref().is_some_and(|d| !d.idle())
                || self.sata.as_ref().is_some_and(|s| !s.idle())
            {
                "disk"
            } else if self.iso.as_ref().is_some_and(|d| !d.idle()) {
                "installer ISO"
            } else if self.dvd.as_ref().is_some_and(|d| !d.idle()) {
                "DVD drive"
            } else if self.fs.as_ref().is_some_and(|f| !f.idle()) {
                "shared folders"
            } else if self.memory.as_ref().is_some_and(|m| !m.idle()) {
                "memory device"
            } else {
                break;
            };
            ensure!(
                Instant::now() < deadline,
                "the {busy} did not finish outstanding requests in time"
            );
            thread::park_timeout(Duration::from_millis(1));
        }
        // It would continue at the next `poll`.
        if let Some(sound) = self.sound.as_mut() {
            sound.quiesce(ram, sink);
        }
        if let Some(hda) = &mut self.hda {
            hda.quiesce();
        }
        match (&mut self.sata, &mut self.ide, &mut self.disk) {
            (Some(sata), _, _) => sata.sync(),
            (_, Some(ide), _) => ide.sync(),
            (None, None, Some(disk)) => disk.sync(),
            (None, None, None) => Ok(()),
        }
    }

    pub fn save(&mut self) -> Result<SavedPci> {
        Ok(SavedPci {
            address: self.address,
            q35: self.q35.clone(),
            video: self.video.clone(),
            sata: self.sata.as_ref().map(Ahci::save),
            ide: self.ide.as_ref().map(Ide::save),
            disk: self.disk.as_ref().map(Block::save),
            iso: self.iso.as_ref().map(Block::save),
            dvd: self.dvd.as_ref().map(Scsi::save),
            net: self.net.as_ref().map(Net::save),
            tablet: self.tablet.as_ref().map(Tablet::save),
            sound: self.sound.as_ref().map(Sound::save),
            hda: self.hda.as_ref().map(Hda::save),
            fs: self.fs.as_mut().map(Fs::save).transpose()?,
            gpu: self.gpu.as_ref().map(Gpu::save),
            serial: self.serial.as_mut().map(Serial::save),
            rng: self.rng.as_ref().map(Rng::save),
            memory: self.memory.as_ref().map(Memory::save),
        })
    }

    pub fn blobs(&self) -> Vec<&[u8]> {
        self.gpu.as_ref().map_or_else(Vec::new, Gpu::blobs)
    }

    pub fn restore(&mut self, saved: SavedPci, blobs: Vec<Vec<u8>>, ram: &Ram) -> Result<()> {
        self.address = saved.address;
        restore(&mut self.q35, saved.q35, |q35, s| {
            *q35 = s;
            Ok(())
        })?;
        restore(&mut self.video, saved.video, |video, s| {
            *video = s;
            Ok(())
        })?;
        restore(&mut self.sata, saved.sata, Ahci::restore)?;
        restore(&mut self.ide, saved.ide, Ide::restore)?;
        restore(&mut self.disk, saved.disk, |d, s| d.restore(s, ram))?;
        restore(&mut self.iso, saved.iso, |d, s| d.restore(s, ram))?;
        restore(&mut self.dvd, saved.dvd, |d, s| d.restore(s, ram))?;
        restore(&mut self.net, saved.net, |d, s| d.restore(s, ram))?;
        restore(&mut self.tablet, saved.tablet, |d, s| d.restore(s, ram))?;
        restore(&mut self.sound, saved.sound, |d, s| d.restore(s, ram))?;
        restore(&mut self.hda, saved.hda, |hda, s| {
            hda.restore(s);
            Ok(())
        })?;
        restore(&mut self.fs, saved.fs, |d, s| d.restore(s, ram))?;
        restore(&mut self.gpu, saved.gpu, |d, s| d.restore(s, blobs, ram))?;
        restore(&mut self.serial, saved.serial, |d, s| d.restore(s, ram))?;
        restore(&mut self.rng, saved.rng, |d, s| d.restore(s, ram))?;
        restore(&mut self.memory, saved.memory, |d, s| d.restore(s, ram))
    }

    pub fn close(self) -> Result<()> {
        if let Some(iso) = self.iso {
            let _ = iso.close();
        }
        if let Some(dvd) = self.dvd {
            let _ = dvd.close();
        }
        if let Some(sata) = self.sata {
            sata.close()?;
        }
        if let Some(ide) = self.ide {
            ide.close()?;
        }
        self.disk.map_or(Ok(()), Block::close)
    }

    pub fn sync_intx(&self, ioapic: &mut IoApic, sink: &dyn InterruptSink) -> u16 {
        let mut pic_irqs = 0u16;
        let mut note = |asserted: bool, irq: u8| {
            if asserted && (1..16).contains(&irq) && irq != 2 {
                pic_irqs |= 1u16 << irq;
            }
            asserted
        };
        let lines = [
            // GSI 16 (slots 1, 9)
            self.disk
                .as_ref()
                .is_some_and(|d| note(d.intx_asserted(), d.irq_line()))
                || self
                    .sata
                    .as_ref()
                    .is_some_and(|d| note(d.intx_asserted(), d.irq_line()))
                || self
                    .rng
                    .as_ref()
                    .is_some_and(|d| note(d.intx_asserted(), d.irq_line())),
            // GSI 17 (slots 2, 10)
            self.iso
                .as_ref()
                .is_some_and(|d| note(d.intx_asserted(), d.irq_line()))
                || self
                    .dvd
                    .as_ref()
                    .is_some_and(|d| note(d.intx_asserted(), d.irq_line()))
                || self
                    .memory
                    .as_ref()
                    .is_some_and(|d| note(d.intx_asserted(), d.irq_line())),
            // GSI 18 (slot 3)
            self.net
                .as_ref()
                .is_some_and(|d| note(d.intx_asserted(), d.irq_line())),
            // GSI 19 (slot 4)
            self.tablet
                .as_ref()
                .is_some_and(|d| note(d.intx_asserted(), d.irq_line())),
            // GSI 20 (slot 5)
            self.sound
                .as_ref()
                .is_some_and(|d| note(d.intx_asserted(), d.irq_line()))
                || self
                    .hda
                    .as_ref()
                    .is_some_and(|d| note(d.intx_asserted(), d.irq_line())),
            // GSI 21 (slot 6)
            self.fs
                .as_ref()
                .is_some_and(|d| note(d.intx_asserted(), d.irq_line())),
            // GSI 22 (slot 7)
            self.gpu
                .as_ref()
                .is_some_and(|d| note(d.intx_asserted(), d.irq_line())),
            // GSI 23 (slot 8)
            self.serial
                .as_ref()
                .is_some_and(|d| note(d.intx_asserted(), d.irq_line())),
        ];
        for (i, asserted) in lines.into_iter().enumerate() {
            ioapic.set_irq(16 + i as u8, asserted, sink);
        }
        pic_irqs
    }

    pub fn poll(&mut self, ram: &Ram, sink: &dyn InterruptSink) {
        if let Some(sata) = self.sata.as_mut() {
            sata.poll(ram, sink);
        }
        if let Some(ide) = self.ide.as_mut() {
            ide.poll(ram);
        }
        if let Some(disk) = self.disk.as_mut() {
            disk.poll(ram, sink);
        }
        if let Some(iso) = self.iso.as_mut() {
            iso.poll(ram, sink);
        }
        if let Some(dvd) = self.dvd.as_mut() {
            dvd.poll(ram, sink);
        }
        if let Some(net) = self.net.as_mut() {
            net.poll(ram, sink);
        }
        if let Some(tablet) = self.tablet.as_mut() {
            tablet.poll(ram, sink);
        }
        if let Some(gpu) = self.gpu.as_mut() {
            gpu.poll(sink);
        }
        if let Some(sound) = self.sound.as_mut() {
            sound.poll(ram, sink);
        }
        if let Some(hda) = self.hda.as_mut() {
            hda.poll(ram, sink);
        }
        if let Some(fs) = self.fs.as_mut() {
            fs.poll(ram, sink);
        }
        if let Some(memory) = self.memory.as_mut() {
            memory.poll(ram, sink);
        }
        if let Some(serial) = self.serial.as_mut() {
            serial.poll(ram, sink);
        }
    }

    pub fn sync_clipboard(&mut self, visible: bool) {
        if let Some(serial) = self.serial.as_mut() {
            serial.sync_active(visible);
        }
    }

    pub fn mmio(
        &mut self,
        ram: &Ram,
        gpa: u64,
        data: &mut [u8],
        write: bool,
        sink: &dyn InterruptSink,
    ) -> bool {
        let len = data.len();
        if let Some((function, offset)) = self.q35.as_ref().and_then(|q| q.register(gpa)) {
            for (i, part) in data.chunks_mut(4).enumerate() {
                let mut value = [0; 4];
                value[..part.len()].copy_from_slice(part);
                let write = write.then_some(u32::from_le_bytes(value));
                let offset = offset as usize + 4 * i;
                let value = self.config(ram, function, offset, part.len() as u8, write, sink);
                if write.is_none() {
                    part.copy_from_slice(&value.to_le_bytes()[..part.len()]);
                }
            }
            return true;
        }
        if let Some(video) = &mut self.video
            && video.mmio(gpa, data, write)
        {
            return true;
        }
        if let Some(sata) = self.sata.as_mut()
            && let Some(off) = sata.offset(gpa, len)
        {
            sata.mmio(ram, off, data, write, sink);
            return true;
        }
        if let Some(hda) = self.hda.as_mut()
            && let Some(off) = hda.offset(gpa, len)
        {
            hda.mmio(ram, off, data, write, sink);
            return true;
        }
        if let Some(disk) = self.disk.as_mut()
            && let Some(off) = disk.bar1_offset(gpa, len)
        {
            disk.mmio(off, data, write, sink);
            return true;
        }
        if let Some(iso) = self.iso.as_mut()
            && let Some(off) = iso.bar1_offset(gpa, len)
        {
            iso.mmio(off, data, write, sink);
            return true;
        }
        if let Some(dvd) = self.dvd.as_mut()
            && let Some(off) = dvd.bar1_offset(gpa, len)
        {
            dvd.mmio(off, data, write, sink);
            return true;
        }
        if let Some(net) = self.net.as_mut()
            && let Some(off) = net.bar1_offset(gpa, len)
        {
            net.mmio(off, data, write, sink);
            return true;
        }
        if let Some(tablet) = self.tablet.as_mut()
            && let Some(off) = tablet.bar1_offset(gpa, len)
        {
            tablet.mmio(off, data, write, sink);
            return true;
        }
        if let Some(sound) = self.sound.as_mut()
            && let Some(off) = sound.bar1_offset(gpa, len)
        {
            sound.mmio(off, data, write, sink);
            return true;
        }
        if let Some(fs) = self.fs.as_mut()
            && let Some(off) = fs.bar1_offset(gpa, len)
        {
            fs.mmio(off, data, write, sink);
            return true;
        }
        if let Some(gpu) = self.gpu.as_mut()
            && let Some(off) = gpu.bar1_offset(gpa, len)
        {
            gpu.mmio(ram, off, data, write, sink);
            return true;
        }
        if let Some(serial) = self.serial.as_mut()
            && let Some(off) = serial.bar1_offset(gpa, len)
        {
            serial.mmio(off, data, write, sink);
            return true;
        }
        if let Some(rng) = self.rng.as_mut()
            && let Some(off) = rng.bar1_offset(gpa, len)
        {
            rng.mmio(off, data, write, sink);
            return true;
        }
        if let Some(memory) = self.memory.as_mut()
            && let Some(off) = memory.bar1_offset(gpa, len)
        {
            memory.mmio(off, data, write, sink);
            return true;
        }
        false
    }

    /// Access a register of this function: 8 bits for the bus, 5 for the slot
    /// and 3 for the function in it.
    fn config(
        &mut self,
        ram: &Ram,
        function: u32,
        offset: usize,
        width: u8,
        write: Option<u32>,
        sink: &dyn InterruptSink,
    ) -> u32 {
        if function & !0xf8 != 0 || offset + usize::from(width) > 256 {
            return u32::MAX;
        }
        let slot = function >> 3;
        // OVMF accepts modern devices only with the subsystem IDs that the
        // specification recommends for them. Saved states of other VMs have
        // the small ones, so the difference is not in the registers.
        let modern = match (SUBSYSTEM_ID.checked_sub(offset), &self.q35) {
            (Some(at), Some(_))
                if at < usize::from(width)
                    && !matches!(slot, 0 | LPC_SLOT)
                    && !(slot == DISK_SLOT && (self.sata.is_some() || self.ide.is_some()))
                    && !(slot == u32::from(sound::SLOT) && self.hda.is_some()) =>
            {
                0x40 << (8 * at)
            }
            _ => 0,
        };
        modern | self.registers(ram, slot, offset, width, write, sink)
    }

    fn registers(
        &mut self,
        ram: &Ram,
        slot: u32,
        offset: usize,
        width: u8,
        write: Option<u32>,
        sink: &dyn InterruptSink,
    ) -> u32 {
        match (slot, &mut self.q35) {
            (0 | LPC_SLOT, Some(q35)) => q35.config(slot, offset, width, write),
            (_, _)
                if slot == u32::from(gpu::SLOT)
                    && let Some(video) = &mut self.video =>
            {
                match &mut self.gpu {
                    None => video.config(offset, width, write),
                    // Both are one device. The windows of the framebuffer are
                    // its first and third.
                    Some(_) if matches!(offset, 16..20 | 24..28) => {
                        video.config(offset, width, write)
                    }
                    Some(gpu) => {
                        if offset == 4 {
                            video.config(offset, width, write);
                        }
                        gpu.pci(ram, offset, width, write, sink)
                    }
                }
            }
            (0, None) => {
                let mut cfg = [0u8; 256];
                cfg[..4].copy_from_slice(&0x1237_8086u32.to_le_bytes());
                cfg[11] = 6;
                extract(&cfg, offset, width)
            }
            (DISK_SLOT, _) => match (&mut self.sata, &mut self.ide, &mut self.disk) {
                (Some(sata), _, _) => sata.config(offset, width, write),
                (_, Some(ide), _) => ide.config(offset, width, write),
                (None, None, Some(disk)) => disk.pci(ram, offset, width, write, sink),
                (None, None, None) => u32::MAX,
            },
            (ISO_SLOT, _) => match (&mut self.iso, &mut self.dvd) {
                (Some(iso), _) => iso.pci(ram, offset, width, write, sink),
                (None, Some(dvd)) => dvd.pci(ram, offset, width, write, sink),
                (None, None) => u32::MAX,
            },
            (3, _) => self
                .net
                .as_mut()
                .map_or(u32::MAX, |n| n.pci(ram, offset, width, write, sink)),
            (4, _) => self
                .tablet
                .as_mut()
                .map_or(u32::MAX, |t| t.pci(ram, offset, width, write, sink)),
            (5, _) => match (&mut self.hda, &mut self.sound) {
                (Some(hda), _) => hda.config(offset, width, write),
                (None, Some(sound)) => sound.pci(ram, offset, width, write, sink),
                (None, None) => u32::MAX,
            },
            (6, _) => self
                .fs
                .as_mut()
                .map_or(u32::MAX, |f| f.pci(ram, offset, width, write, sink)),
            (7, _) => self
                .gpu
                .as_mut()
                .map_or(u32::MAX, |g| g.pci(ram, offset, width, write, sink)),
            (8, _) => self
                .serial
                .as_mut()
                .map_or(u32::MAX, |s| s.pci(ram, offset, width, write, sink)),
            (9, _) => self
                .rng
                .as_mut()
                .map_or(u32::MAX, |r| r.pci(ram, offset, width, write, sink)),
            _ if slot == u32::from(memory::SLOT) => self
                .memory
                .as_mut()
                .map_or(u32::MAX, |m| m.pci(ram, offset, width, write, sink)),
            _ => u32::MAX,
        }
    }

    pub fn ide_io(&mut self, ram: &Ram, port: u16, width: u8, write: Option<u32>) -> Option<u32> {
        self.ide.as_mut()?.io(ram, port, width, write)
    }

    pub fn take_ide_irqs(&mut self) -> u16 {
        self.ide.as_mut().map_or(0, Ide::take_irqs)
    }

    /// Whether this port changes the register that `address` selects.
    pub fn is_config(port: u16) -> bool {
        (0xcfc..=0xcff).contains(&port)
    }

    pub fn access(
        &mut self,
        ram: &Ram,
        port: u16,
        width: u8,
        write: Option<u32>,
        sink: &dyn InterruptSink,
    ) -> Result<u32> {
        if port == 0xcf8 {
            if let Some(v) = write {
                self.address = v;
            }
            return Ok(self.address);
        }
        if Self::is_config(port) {
            if self.address & 0xff00_0000 != 0x8000_0000 {
                return Ok(u32::MAX);
            }
            let offset = ((self.address & 252) + u32::from(port - 0xcfc)) as usize;
            let function = (self.address >> 8) & 0xffff;
            return Ok(self.config(ram, function, offset, width, write, sink));
        }
        if let Some(ide) = self.ide.as_mut()
            && ide.bm_offset(port).is_some()
        {
            return Ok(ide.io(ram, port, width, write).unwrap_or(u32::MAX));
        }
        if let Some(disk) = self.disk.as_mut()
            && let Some(off) = disk.offset(port)
        {
            return Ok(disk.io(ram, off, width, write, sink));
        }
        if let Some(iso) = self.iso.as_mut()
            && let Some(off) = iso.offset(port)
        {
            return Ok(iso.io(ram, off, width, write, sink));
        }
        if let Some(dvd) = self.dvd.as_mut()
            && let Some(off) = dvd.offset(port)
        {
            return Ok(dvd.io(ram, off, width, write, sink));
        }
        if let Some(net) = self.net.as_mut()
            && let Some(off) = net.offset(port)
        {
            return Ok(net.io(ram, off, width, write, sink));
        }
        if let Some(tablet) = self.tablet.as_mut()
            && let Some(off) = tablet.offset(port)
        {
            return Ok(tablet.io(ram, off, width, write, sink));
        }
        if let Some(sound) = self.sound.as_mut()
            && let Some(off) = sound.offset(port)
        {
            return Ok(sound.io(ram, off, width, write, sink));
        }
        if let Some(fs) = self.fs.as_mut()
            && let Some(off) = fs.offset(port)
        {
            return Ok(fs.io(ram, off, width, write, sink));
        }
        if let Some(gpu) = self.gpu.as_mut()
            && let Some(off) = gpu.offset(port)
        {
            return Ok(gpu.io(ram, off, width, write, sink));
        }
        if let Some(serial) = self.serial.as_mut()
            && let Some(off) = serial.offset(port)
        {
            return Ok(serial.io(ram, off, width, write, sink));
        }
        if let Some(rng) = self.rng.as_mut()
            && let Some(off) = rng.offset(port)
        {
            return Ok(rng.io(ram, off, width, write, sink));
        }
        if let Some(memory) = self.memory.as_mut()
            && let Some(off) = memory.offset(port)
        {
            return Ok(memory.io(ram, off, width, write, sink));
        }
        Ok(u32::MAX)
    }
}

pub(super) fn extract(bytes: &[u8], off: usize, n: u8) -> u32 {
    let mut buf = [0; 4];
    if let Some(slice) = bytes.get(off..off + n as usize) {
        buf[..n as usize].copy_from_slice(slice);
    }
    u32::from_le_bytes(buf)
}
