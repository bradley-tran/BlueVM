//! PCI bus managing fixed modern Virtio 1.0 slots 1..=9 with MSI-X BAR1 MMIO
//! and wire-OR INTx fallback routed to I/O APIC GSIs 16..=23.
use super::{
    block::{Block, FlushPolicy},
    fs::Fs,
    gpu::Gpu,
    ioapic::{InterruptSink, IoApic},
    machine::Ram,
    net::Net,
    rng::Rng,
    serial::Serial,
    sound::Sound,
    tablet::Tablet,
};
use anyhow::Result;
use bluevm_core::Disk;
use std::{fs::File, sync::Arc};

pub struct Pci {
    address: u32,
    disk: Block,
    iso: Option<Block>,
    net: Option<Net>,
    pub tablet: Tablet,
    sound: Option<Sound>,
    fs: Option<Fs>,
    pub gpu: Option<Gpu>,
    pub serial: Option<Serial>,
    pub rng: Rng,
}

impl Pci {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        disk: Disk,
        iso: Option<File>,
        net: Option<Net>,
        sound: Option<Sound>,
        fs: Option<Fs>,
        gpu: Option<Gpu>,
        serial: Option<Serial>,
        cpus: u32,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Self> {
        // The ISO is attached only while the disk has no system BlueVM can boot.
        let flush = if iso.is_some() {
            FlushPolicy::Deferred
        } else {
            FlushPolicy::Durable
        };
        let disk = Block::new(1, disk, false, flush, cpus, wake.clone())?;
        let iso = iso
            .map(Disk::raw)
            .transpose()?
            .map(|d| Block::new(2, d, true, FlushPolicy::Durable, 1, wake))
            .transpose()?;
        Ok(Self {
            address: 0,
            disk,
            iso,
            net,
            tablet: Tablet::new(),
            sound,
            fs,
            gpu,
            serial,
            rng: Rng::new(),
        })
    }

    pub fn close(self) -> Result<()> {
        if let Some(iso) = self.iso {
            let _ = iso.close();
        }
        self.disk.close()
    }

    pub fn sync_intx(&self, ioapic: &mut IoApic, sink: &dyn InterruptSink) {
        let lines = [
            self.disk.intx_asserted() || self.rng.intx_asserted(), // GSI 16 (slots 1, 9)
            self.iso.as_ref().is_some_and(Block::intx_asserted),   // GSI 17 (slot 2)
            self.net.as_ref().is_some_and(Net::intx_asserted),     // GSI 18 (slot 3)
            self.tablet.intx_asserted(),                           // GSI 19 (slot 4)
            self.sound.as_ref().is_some_and(Sound::intx_asserted), // GSI 20 (slot 5)
            self.fs.as_ref().is_some_and(Fs::intx_asserted),       // GSI 21 (slot 6)
            self.gpu.as_ref().is_some_and(Gpu::intx_asserted),     // GSI 22 (slot 7)
            self.serial.as_ref().is_some_and(Serial::intx_asserted), // GSI 23 (slot 8)
        ];
        for (i, asserted) in lines.into_iter().enumerate() {
            ioapic.set_irq(16 + i as u8, asserted, sink);
        }
    }

    pub fn poll(&mut self, ram: &Ram, sink: &dyn InterruptSink) {
        self.disk.poll(ram, sink);
        if let Some(iso) = self.iso.as_mut() {
            iso.poll(ram, sink);
        }
        if let Some(net) = self.net.as_mut() {
            net.poll(ram, sink);
        }
        self.tablet.poll(ram, sink);
        if let Some(sound) = self.sound.as_mut() {
            sound.poll(ram, sink);
        }
        if let Some(fs) = self.fs.as_mut() {
            fs.poll(ram, sink);
        }
        if let Some(serial) = self.serial.as_mut() {
            serial.poll(ram, sink);
        }
    }

    pub fn sync_clipboard(&mut self, visible: bool) {
        if let Some(s) = self.serial.as_mut() {
            s.sync_active(visible);
        }
    }

    pub fn mmio(
        &mut self,
        gpa: u64,
        data: &mut [u8],
        write: bool,
        sink: &dyn InterruptSink,
    ) -> bool {
        let len = data.len();
        if let Some(off) = self.disk.bar1_offset(gpa, len) {
            self.disk.mmio(off, data, write, sink);
            return true;
        }
        if let Some(iso) = self.iso.as_mut()
            && let Some(off) = iso.bar1_offset(gpa, len)
        {
            iso.mmio(off, data, write, sink);
            return true;
        }
        if let Some(net) = self.net.as_mut()
            && let Some(off) = net.bar1_offset(gpa, len)
        {
            net.mmio(off, data, write, sink);
            return true;
        }
        if let Some(off) = self.tablet.bar1_offset(gpa, len) {
            self.tablet.mmio(off, data, write, sink);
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
            gpu.mmio(off, data, write, sink);
            return true;
        }
        if let Some(serial) = self.serial.as_mut()
            && let Some(off) = serial.bar1_offset(gpa, len)
        {
            serial.mmio(off, data, write, sink);
            return true;
        }
        if let Some(off) = self.rng.bar1_offset(gpa, len) {
            self.rng.mmio(off, data, write, sink);
            return true;
        }
        false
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
        if (0xcfc..=0xcff).contains(&port) {
            let offset = ((self.address & 252) + u32::from(port - 0xcfc)) as usize;
            let dev = (self.address >> 11) & 31;
            let data = if self.address & 0xffff_0700 != 0x8000_0000 || offset + width as usize > 256
            {
                u32::MAX
            } else {
                match dev {
                    0 => {
                        let mut cfg = [0u8; 256];
                        cfg[..4].copy_from_slice(&0x1237_8086u32.to_le_bytes());
                        cfg[11] = 6;
                        extract(&cfg, offset, width)
                    }
                    1 => self.disk.pci(ram, offset, width, write, sink),
                    2 => self
                        .iso
                        .as_mut()
                        .map_or(u32::MAX, |d| d.pci(ram, offset, width, write, sink)),
                    3 => self
                        .net
                        .as_mut()
                        .map_or(u32::MAX, |n| n.pci(ram, offset, width, write, sink)),
                    4 => self.tablet.pci(ram, offset, width, write, sink),
                    5 => self
                        .sound
                        .as_mut()
                        .map_or(u32::MAX, |s| s.pci(ram, offset, width, write, sink)),
                    6 => self
                        .fs
                        .as_mut()
                        .map_or(u32::MAX, |f| f.pci(ram, offset, width, write, sink)),
                    7 => self
                        .gpu
                        .as_mut()
                        .map_or(u32::MAX, |g| g.pci(ram, offset, width, write, sink)),
                    8 => self
                        .serial
                        .as_mut()
                        .map_or(u32::MAX, |s| s.pci(ram, offset, width, write, sink)),
                    9 => self.rng.pci(ram, offset, width, write, sink),
                    _ => u32::MAX,
                }
            };
            return Ok(data);
        }
        if let Some(off) = self.disk.offset(port) {
            return Ok(self.disk.io(ram, off, width, write, sink));
        }
        if let Some(iso) = self.iso.as_mut()
            && let Some(off) = iso.offset(port)
        {
            return Ok(iso.io(ram, off, width, write, sink));
        }
        if let Some(net) = self.net.as_mut()
            && let Some(off) = net.offset(port)
        {
            return Ok(net.io(ram, off, width, write, sink));
        }
        if let Some(off) = self.tablet.offset(port) {
            return Ok(self.tablet.io(ram, off, width, write, sink));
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
        if let Some(off) = self.rng.offset(port) {
            return Ok(self.rng.io(ram, off, width, write, sink));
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
