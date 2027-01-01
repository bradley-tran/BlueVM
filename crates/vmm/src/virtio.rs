//! Shared modern Virtio 1.0+ PCI transport, BAR1 MMIO MSI-X Table/PBA,
//! level-triggered INTx fallback, and split virtqueue ring helpers.
use crate::{
    ioapic::{InterruptSink, Msi},
    machine::Ram,
    pci::extract,
};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::sync::atomic::{Ordering, fence};

pub const VIRTIO_RING_F_INDIRECT_DESC: u64 = 1 << 28;
pub const VIRTIO_F_VERSION_1: u64 = 1 << 32;

pub const FEATURES_OK: u8 = 8;
pub const DRIVER_OK: u8 = 4;
pub const NEEDS_RESET: u8 = 64;
pub const FAILED: u8 = 128;

pub const NO_VECTOR: u16 = 0xffff;
pub const PCI_COMMAND_IO: u16 = 1 << 0;
pub const PCI_COMMAND_MEMORY: u16 = 1 << 1;
pub const PCI_COMMAND_MASTER: u16 = 1 << 2;
pub const PCI_COMMAND_INTX_DISABLE: u16 = 1 << 10;

pub const BAR1_BASE: u32 = 0xe000_0000;
pub const BAR1_SIZE: u32 = 0x1000;
pub const MSIX_CAP_OFF: usize = 0x98;
pub const MSIX_TABLE_OFFSET: u32 = 0x000;
pub const MSIX_PBA_OFFSET: u32 = 0x800;
/// Where the registers are in the window for MSI-X, if they are not in an I/O
/// window.
const REGISTERS: u32 = 0x400;
const REGISTERS_SIZE: u32 = 0x100;

const MSIX_CTRL_ENABLE: u16 = 1 << 15;
const MSIX_CTRL_MASK_ALL: u16 = 1 << 14;
const MAX_VECTORS: usize = 16;

const PCI_CFG_WITHOUT_DEV: usize = 0x74;
const PCI_CFG_WITH_DEV: usize = 0x84;

pub struct DeviceSpec {
    pub slot: u8,
    pub device_id: u16,
    pub subsystem_id: u16,
    pub class: u8,
    pub subclass: u8,
    pub notify_off: usize,
    pub notify_len: u8,
    pub isr_off: usize,
    pub device_off: usize,
    pub device_len: u8,
    pub num_queues: usize,
    pub num_vectors: usize,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct MsixEntry {
    addr: u64,
    data: u32,
    ctrl: u32,
}

impl Default for MsixEntry {
    fn default() -> Self {
        Self {
            addr: 0,
            data: 0,
            ctrl: 1, // per-vector masked at reset
        }
    }
}

pub enum PciStep {
    Done(u32),
    Bar0 {
        offset: usize,
        len: u8,
        data: Option<u32>,
    },
}

#[derive(Clone, Serialize, Deserialize)]
pub struct PciCore {
    #[serde(with = "crate::state::array")]
    pub config: [u8; 256],
    probing_bar0: bool,
    probing_bar1: bool,
    pci_cfg_off: usize,
    bar_end: usize,
    msix_table: Vec<MsixEntry>,
    msix_pba: u64,
    pub config_vector: u16,
    pub queue_vectors: Vec<u16>,
}

impl PciCore {
    pub fn new(spec: DeviceSpec) -> Self {
        Self::with_windows(spec, Some(0), 1)
    }

    /// Put the registers into the same memory window as MSI-X, and choose its
    /// number.
    pub fn in_memory(spec: DeviceSpec, window: u8) -> Self {
        Self::with_windows(spec, None, window)
    }

    fn with_windows(spec: DeviceSpec, io: Option<u8>, msix: u8) -> Self {
        assert!((1..=MAX_VECTORS).contains(&spec.num_vectors));
        let mut c = [0u8; 256];
        c[..2].copy_from_slice(&0x1af4u16.to_le_bytes());
        c[2..4].copy_from_slice(&spec.device_id.to_le_bytes());
        c[4..6].copy_from_slice(
            &(PCI_COMMAND_IO | PCI_COMMAND_MEMORY | PCI_COMMAND_MASTER).to_le_bytes(),
        );
        c[6] = 0x10; // capabilities list
        c[8] = 1; // revision
        c[10] = spec.subclass;
        c[11] = spec.class;
        let bar0 = 0x1001u32 + (u32::from(spec.slot - 1) << 8);
        let bar1 = BAR1_BASE + u32::from(spec.slot) * BAR1_SIZE;
        for (number, address) in [(io, bar0), (Some(msix), bar1)] {
            if let Some(number) = number {
                c[16 + 4 * usize::from(number)..][..4].copy_from_slice(&address.to_le_bytes());
            }
        }
        let (window, base) = io.map_or((msix, REGISTERS), |io| (io, 0));
        c[44..46].copy_from_slice(&0x1af4u16.to_le_bytes());
        c[46..48].copy_from_slice(&spec.subsystem_id.to_le_bytes());
        c[52] = 0x40; // first capability
        c[60] = 16 + ((spec.slot - 1) & 7);
        c[61] = 1; // INTA#

        let pci_cfg_off = if spec.device_len > 0 {
            PCI_CFG_WITH_DEV
        } else {
            PCI_CFG_WITHOUT_DEV
        };
        let dev_next = if spec.device_len > 0 {
            0x74u8
        } else {
            pci_cfg_off as u8
        };

        let mut caps: Vec<(usize, u8, u8, u8, u8)> = vec![
            (0x40, 0x50, 1, 0, 56),
            (0x50, 0x64, 2, spec.notify_off as u8, spec.notify_len),
            (0x64, dev_next, 3, spec.isr_off as u8, 1),
        ];
        if spec.device_len > 0 {
            caps.push((
                0x74,
                pci_cfg_off as u8,
                4,
                spec.device_off as u8,
                spec.device_len,
            ));
        }
        caps.push((pci_cfg_off, MSIX_CAP_OFF as u8, 5, 0, 0));

        for (pos, next, kind, offset, len) in caps {
            let size = if kind == 2 || kind == 5 { 20 } else { 16 };
            c[pos..pos + 5].copy_from_slice(&[9, next, size, kind, window]);
            c[pos + 8..pos + 12].copy_from_slice(&(base + u32::from(offset)).to_le_bytes());
            c[pos + 12] = len;
        }
        c[0x60] = 2; // queue_notify_off multiplier

        // PCI MSI-X capability (0x11) at MSIX_CAP_OFF
        c[MSIX_CAP_OFF] = 0x11;
        c[MSIX_CAP_OFF + 1] = 0; // end of capability list
        let ctrl = (spec.num_vectors - 1) as u16;
        c[MSIX_CAP_OFF + 2..MSIX_CAP_OFF + 4].copy_from_slice(&ctrl.to_le_bytes());
        c[MSIX_CAP_OFF + 4..MSIX_CAP_OFF + 8]
            .copy_from_slice(&(MSIX_TABLE_OFFSET | u32::from(msix)).to_le_bytes());
        c[MSIX_CAP_OFF + 8..MSIX_CAP_OFF + 12]
            .copy_from_slice(&(MSIX_PBA_OFFSET | u32::from(msix)).to_le_bytes());

        let bar_end = if spec.device_len > 0 {
            spec.device_off + usize::from(spec.device_len)
        } else {
            spec.isr_off + 4
        };

        Self {
            config: c,
            probing_bar0: false,
            probing_bar1: false,
            pci_cfg_off,
            bar_end,
            msix_table: vec![MsixEntry::default(); spec.num_vectors],
            msix_pba: 0,
            config_vector: NO_VECTOR,
            queue_vectors: vec![NO_VECTOR; spec.num_queues],
        }
    }

    /// Take over saved registers of the same device with the same layout.
    pub fn restore(&mut self, saved: Self) -> Result<()> {
        let layout = |p: &Self| {
            (
                [p.config[2], p.config[3], p.config[46], p.config[47]],
                (p.pci_cfg_off, p.bar_end),
                (p.msix_table.len(), p.queue_vectors.len()),
            )
        };
        ensure!(layout(self) == layout(&saved), "saved PCI device mismatch");
        *self = saved;
        Ok(())
    }

    /// Where the registers begin in their window: 0 in an I/O window. The first
    /// capability tells this and the number of the window.
    fn registers(&self) -> usize {
        extract(&self.config, 0x48, 4) as usize
    }

    /// Where the address of the I/O window is.
    fn io_bar(&self) -> Option<usize> {
        (self.registers() == 0).then(|| 16 + 4 * usize::from(self.config[0x44]))
    }

    /// The register at this place of the memory window.
    pub fn register(&self, offset: u64) -> Option<usize> {
        let first = self.registers();
        let offset = offset as usize;
        (first != 0 && (first..first + REGISTERS_SIZE as usize).contains(&offset))
            .then(|| offset - first)
    }

    fn msix_bar(&self) -> usize {
        16 + 4 * usize::from(self.config[MSIX_CAP_OFF + 4] & 7)
    }

    pub fn command(&self) -> u16 {
        u16::from_le_bytes([self.config[4], self.config[5]])
    }

    pub fn io_enabled(&self) -> bool {
        (self.command() & PCI_COMMAND_IO) != 0
    }

    pub fn msix_ctrl(&self) -> u16 {
        u16::from_le_bytes([self.config[MSIX_CAP_OFF + 2], self.config[MSIX_CAP_OFF + 3]])
    }

    pub fn msix_enabled(&self) -> bool {
        (self.msix_ctrl() & MSIX_CTRL_ENABLE) != 0
    }

    pub fn msix_masked(&self) -> bool {
        (self.msix_ctrl() & MSIX_CTRL_MASK_ALL) != 0
    }

    pub fn irq_line(&self) -> u8 {
        self.config[60]
    }

    pub fn intx_asserted(&self, isr: u8) -> bool {
        !self.msix_enabled() && (self.command() & PCI_COMMAND_INTX_DISABLE) == 0 && isr != 0
    }

    pub fn bar0_offset(&self, port: u16) -> Option<usize> {
        let page = self.config[self.io_bar()? + 1];
        (self.io_enabled() && page >= 0x10 && (port >> 8) as u8 == page)
            .then_some(usize::from(port & 0xff))
    }

    pub fn bar1_offset(&self, gpa: u64, len: usize) -> Option<u64> {
        // OpenBSD's virtio_pci driver maps only the I/O register BAR (setting
        // PCI_COMMAND_IO | PCI_COMMAND_MASTER) and expects the MSI-X table BAR
        // to work without setting PCI_COMMAND_MEMORY after OVMF clears PCI_COMMAND.
        let enabled = (self.command() & PCI_COMMAND_MEMORY) != 0
            || (self.io_bar().is_some() && self.io_enabled());
        if !enabled || len == 0 || len > BAR1_SIZE as usize {
            return None;
        }
        let base = u64::from(extract(&self.config, self.msix_bar(), 4) & !0xfff);
        if base == 0 {
            return None;
        }
        if gpa >= base && gpa - base <= u64::from(BAR1_SIZE) - len as u64 {
            Some(gpa - base)
        } else {
            None
        }
    }

    pub fn reset_vectors(&mut self) {
        self.config_vector = NO_VECTOR;
        self.queue_vectors.fill(NO_VECTOR);
    }

    pub fn set_config_vector(&mut self, vec: u16) -> u16 {
        if usize::from(vec) < self.msix_table.len() {
            self.config_vector = vec;
        } else {
            self.config_vector = NO_VECTOR;
        }
        self.config_vector
    }

    pub fn set_queue_vector(&mut self, queue: usize, vec: u16) -> u16 {
        let Some(slot) = self.queue_vectors.get_mut(queue) else {
            return NO_VECTOR;
        };
        if usize::from(vec) < self.msix_table.len() {
            *slot = vec;
        } else {
            *slot = NO_VECTOR;
        }
        *slot
    }

    fn signal_vector(&mut self, vector: u16, sink: &dyn InterruptSink) {
        let idx = usize::from(vector);
        let Some(entry) = self.msix_table.get(idx).copied() else {
            return;
        };
        if self.msix_masked() || (entry.ctrl & 1) != 0 {
            self.msix_pba |= 1u64 << idx;
        } else {
            self.msix_pba &= !(1u64 << idx);
            sink.msi(Msi {
                address: entry.addr,
                data: entry.data,
            });
        }
    }

    fn flush_pending(&mut self, sink: &dyn InterruptSink) {
        if !self.msix_enabled() || self.msix_masked() {
            return;
        }
        for idx in 0..self.msix_table.len() {
            let bit = 1u64 << idx;
            if (self.msix_pba & bit) != 0 && (self.msix_table[idx].ctrl & 1) == 0 {
                self.msix_pba &= !bit;
                let entry = self.msix_table[idx];
                sink.msi(Msi {
                    address: entry.addr,
                    data: entry.data,
                });
            }
        }
    }

    pub fn signal_config(&mut self, isr: &mut u8, sink: &dyn InterruptSink) {
        if self.msix_enabled() {
            let vec = self.config_vector;
            self.signal_vector(vec, sink);
        } else {
            *isr |= 2;
        }
    }

    pub fn signal_queue(&mut self, queue: usize, isr: &mut u8, sink: &dyn InterruptSink) {
        if self.msix_enabled() {
            let vec = self.queue_vectors.get(queue).copied().unwrap_or(NO_VECTOR);
            self.signal_vector(vec, sink);
        } else {
            *isr |= 1;
        }
    }

    pub fn pci_begin(
        &mut self,
        off: usize,
        width: u8,
        write: Option<u32>,
        sink: &dyn InterruptSink,
    ) -> PciStep {
        let pcfg = self.pci_cfg_off;
        let (io_bar, msix_bar) = (self.io_bar(), self.msix_bar());
        if off >= pcfg + 16 && off + width as usize <= pcfg + 20 {
            let bar = self.config[pcfg + 4];
            let offset = extract(&self.config, pcfg + 8, 4) as usize;
            let len = extract(&self.config, pcfg + 12, 4) as usize;
            let first = self.registers();
            if bar != self.config[0x44] || offset < first {
                return PciStep::Done(u32::MAX);
            }
            let offset = offset - first;
            if !matches!(len, 1 | 2 | 4)
                || !offset.is_multiple_of(len)
                || offset + len > self.bar_end
            {
                return PciStep::Done(u32::MAX);
            }
            if let Some(v) = write {
                self.config[off..off + width as usize]
                    .copy_from_slice(&v.to_le_bytes()[..width as usize]);
            }
            let data = write.map(|_| extract(&self.config, pcfg + 16, len as u8));
            return PciStep::Bar0 {
                offset,
                len: len as u8,
                data,
            };
        }
        if let Some(v) = write {
            let bytes = v.to_le_bytes();
            let w = usize::from(width);
            match off {
                4 | 5 => {
                    let writable = (PCI_COMMAND_IO
                        | PCI_COMMAND_MEMORY
                        | PCI_COMMAND_MASTER
                        | PCI_COMMAND_INTX_DISABLE)
                        .to_le_bytes();
                    for (i, byte) in bytes.iter().enumerate().take(w.min(6 - off)) {
                        let idx = off + i;
                        self.config[idx] = byte & writable[idx - 4];
                    }
                }
                _ if Some(off) == io_bar && width == 4 => {
                    self.probing_bar0 = v & !3 == 0xffff_fffc;
                    if !self.probing_bar0 {
                        self.config[off..off + 4]
                            .copy_from_slice(&((v & 0xff00) | 1).to_le_bytes());
                    }
                }
                _ if off == msix_bar && width == 4 => {
                    self.probing_bar1 = v & !0x0f == 0xffff_fff0;
                    if !self.probing_bar1 {
                        self.config[off..off + 4].copy_from_slice(&(v & 0xffff_f000).to_le_bytes());
                    }
                }
                60 if matches!(width, 1 | 2 | 4) => {
                    self.config[60] = bytes[0];
                }
                _ if (off..off + w).contains(&(MSIX_CAP_OFF + 3)) => {
                    let byte = bytes[MSIX_CAP_OFF + 3 - off];
                    self.config[MSIX_CAP_OFF + 3] =
                        (self.config[MSIX_CAP_OFF + 3] & 0x3f) | (byte & 0xc0);
                    self.flush_pending(sink);
                }
                _ if (off == pcfg + 4 && width == 1)
                    || (off >= pcfg + 8 && off + w <= pcfg + 16) =>
                {
                    self.config[off..off + w].copy_from_slice(&bytes[..w]);
                }
                _ => (),
            }
        }
        if Some(off) == io_bar && self.probing_bar0 {
            return PciStep::Done(0xffff_ff01);
        }
        if off == msix_bar && self.probing_bar1 {
            return PciStep::Done(0xffff_f000);
        }
        PciStep::Done(extract(&self.config, off, width))
    }

    pub fn pci_finish(&mut self, off: usize, width: u8, is_write: bool, value: u32) -> u32 {
        let pcfg = self.pci_cfg_off;
        if !is_write {
            self.config[pcfg + 16..pcfg + 20].copy_from_slice(&value.to_le_bytes());
        }
        extract(&self.config, off, width)
    }

    #[cfg(test)]
    pub fn pci_access(
        &mut self,
        off: usize,
        width: u8,
        write: Option<u32>,
        sink: &dyn InterruptSink,
        mut bar0_io: impl FnMut(usize, u8, Option<u32>) -> u32,
    ) -> u32 {
        match self.pci_begin(off, width, write, sink) {
            PciStep::Done(v) => v,
            PciStep::Bar0 { offset, len, data } => {
                let value = bar0_io(offset, len, data);
                self.pci_finish(off, width, write.is_some(), value)
            }
        }
    }

    pub fn mmio(&mut self, offset: u64, data: &mut [u8], write: bool, sink: &dyn InterruptSink) {
        let mut done = 0usize;
        while done < data.len() {
            let cur = offset + done as u64;
            let dword_off = cur & !3;
            let in_dword = (cur & 3) as usize;
            let take = (data.len() - done).min(4 - in_dword);
            let mut word = self.read_mmio_dword(dword_off).to_le_bytes();
            if write {
                word[in_dword..in_dword + take].copy_from_slice(&data[done..done + take]);
                self.write_mmio_dword(dword_off, u32::from_le_bytes(word), sink);
            } else {
                data[done..done + take].copy_from_slice(&word[in_dword..in_dword + take]);
            }
            done += take;
        }
    }

    fn read_mmio_dword(&self, dword_off: u64) -> u32 {
        let table_bytes = (self.msix_table.len() * 16) as u64;
        if dword_off < table_bytes {
            let idx = (dword_off / 16) as usize;
            let e = self.msix_table[idx];
            return match dword_off % 16 {
                0 => e.addr as u32,
                4 => (e.addr >> 32) as u32,
                8 => e.data,
                _ => e.ctrl,
            };
        }
        if dword_off == u64::from(MSIX_PBA_OFFSET) {
            return self.msix_pba as u32;
        }
        if dword_off == u64::from(MSIX_PBA_OFFSET) + 4 {
            return (self.msix_pba >> 32) as u32;
        }
        0
    }

    fn write_mmio_dword(&mut self, dword_off: u64, value: u32, sink: &dyn InterruptSink) {
        let table_bytes = (self.msix_table.len() * 16) as u64;
        if dword_off >= table_bytes {
            return;
        }
        let idx = (dword_off / 16) as usize;
        let e = &mut self.msix_table[idx];
        let mut unmasked = false;
        match dword_off % 16 {
            0 => e.addr = (e.addr & !0xffff_ffff) | u64::from(value),
            4 => e.addr = (e.addr & 0xffff_ffff) | (u64::from(value) << 32),
            8 => e.data = value,
            _ => {
                let was_masked = (e.ctrl & 1) != 0;
                e.ctrl = value & 1;
                unmasked = was_masked && e.ctrl == 0;
            }
        }
        if unmasked {
            self.flush_pending(sink);
        }
    }
}

/// Show the driver all completions up to this index. Returns whether it wants an
/// interrupt for them.
pub fn publish(ram: &Ram, used: u64, avail: u64, index: u16) -> Result<bool> {
    ram.store_index(used + 2, index)?;
    // A driver that has handled everything turns interrupts on and then looks at
    // the index once more. Without a barrier, the processor can read the flag
    // before the driver sees the index. Both then miss each other, and the driver
    // waits until something else completes in this queue.
    fence(Ordering::SeqCst);
    Ok(ram.load_index(avail)? & 1 == 0)
}

/// Modern split virtqueue ring shared by `virtio-blk`, `virtio-net`, and `virtio-rng`.
#[derive(Clone, Copy, Serialize, Deserialize)]
pub struct Ring {
    pub max_size: u16,
    pub size: u16,
    pub enabled: bool,
    pub desc: u64,
    pub avail: u64,
    pub used: u64,
    pub last: u16,
}

impl Ring {
    pub fn new(max_size: u16) -> Self {
        Self {
            max_size,
            size: max_size,
            enabled: false,
            desc: 0,
            avail: 0,
            used: 0,
            last: 0,
        }
    }

    pub fn reset(&mut self) {
        *self = Self::new(self.max_size);
    }

    pub fn enable(&mut self, ram: &Ram) -> Result<()> {
        ensure!(
            self.size > 0 && self.size.is_power_of_two() && self.size <= self.max_size,
            "invalid queue size {}",
            self.size
        );
        let n = usize::from(self.size);
        for (base, align, len) in [
            (self.desc, 16, 16 * n),
            (self.avail, 2, 6 + 2 * n),
            (self.used, 4, 6 + 8 * n),
        ] {
            ensure!(base.is_multiple_of(align), "misaligned virtqueue ring");
            ram.check_range(base, len)?;
        }
        self.enabled = true;
        Ok(())
    }

    pub fn restore(&mut self, mut saved: Self, ram: &Ram) -> Result<()> {
        ensure!(saved.max_size == self.max_size, "saved queue mismatch");
        if saved.enabled {
            saved.enable(ram)?;
        }
        *self = saved;
        Ok(())
    }

    pub fn next_head(&self, ram: &Ram) -> Result<Option<u16>> {
        if !self.enabled {
            return Ok(None);
        }
        let end = ram.load_index(self.avail + 2)?;
        let pending = end.wrapping_sub(self.last);
        ensure!(pending <= self.size, "virtqueue overflow");
        if pending == 0 {
            return Ok(None);
        }
        let slot = u64::from(self.last % self.size);
        let head = u16::from_le_bytes(ram.read(self.avail + 4 + slot * 2)?);
        ensure!(head < self.size, "invalid descriptor head");
        Ok(Some(head))
    }

    pub fn advance(&mut self) {
        self.last = self.last.wrapping_add(1);
    }

    pub fn chain(&self, ram: &Ram, head: u16, limit: usize) -> Result<DescChain> {
        let mut table = self.desc;
        let mut count = self.size;
        let mut idx = head;
        let mut steps = 0usize;
        let mut total = 0usize;
        let mut out = Vec::new();
        let mut inside_indirect = false;

        loop {
            ensure!(
                idx < count && steps < usize::from(count),
                "invalid descriptor chain"
            );
            steps += 1;
            let ptr = table + 16 * u64::from(idx);
            let addr = u64::from_le_bytes(ram.read(ptr)?);
            let len = u32::from_le_bytes(ram.read(ptr + 8)?) as usize;
            let flags = u16::from_le_bytes(ram.read(ptr + 12)?);
            let next = u16::from_le_bytes(ram.read(ptr + 14)?);
            ensure!(flags & !7 == 0, "unsupported descriptor flags {flags:#x}");

            if (flags & 4) != 0 {
                // VRING_DESC_F_INDIRECT
                ensure!(
                    !inside_indirect && (flags & 1) == 0 && len >= 16 && len.is_multiple_of(16),
                    "invalid indirect descriptor"
                );
                let entries = len / 16;
                ensure!(entries <= 1024, "indirect table too large");
                ram.check_range(addr, len)?;
                table = addr;
                count = entries as u16;
                idx = 0;
                steps = 0;
                inside_indirect = true;
                continue;
            }

            total = total
                .checked_add(len)
                .filter(|&t| t <= limit)
                .ok_or_else(|| anyhow::anyhow!("excessive virtio request"))?;
            ram.check_range(addr, len)?;
            out.push(Desc {
                addr,
                len,
                write: (flags & 2) != 0,
            });
            if (flags & 1) == 0 {
                break;
            }
            idx = next;
        }
        Ok(DescChain { descs: out })
    }

    pub fn push_used(
        &mut self,
        ram: &Ram,
        used_idx: &mut u16,
        head: u16,
        written: u32,
    ) -> Result<bool> {
        let slot = u64::from(*used_idx % self.size);
        let rec = self.used + 4 + slot * 8;
        ram.put(rec, &u32::from(head).to_le_bytes())?;
        ram.put(rec + 4, &written.to_le_bytes())?;
        *used_idx = used_idx.wrapping_add(1);
        publish(ram, self.used, self.avail, *used_idx)
    }

    pub fn complete_sync(&mut self, ram: &Ram, head: u16, written: u32) -> Result<bool> {
        let slot = u64::from(self.last % self.size);
        let rec = self.used + 4 + slot * 8;
        ram.put(rec, &u32::from(head).to_le_bytes())?;
        ram.put(rec + 4, &written.to_le_bytes())?;
        self.last = self.last.wrapping_add(1);
        publish(ram, self.used, self.avail, self.last)
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Desc {
    pub addr: u64,
    pub len: usize,
    pub write: bool,
}

pub struct DescChain {
    pub descs: Vec<Desc>,
}

impl DescChain {
    /// Read a slice of the readable prefix, including fields that span
    /// descriptors. The caller has already checked descriptor ordering.
    pub fn read_into(&self, ram: &Ram, mut skip: usize, mut dst: &mut [u8]) -> Result<()> {
        for d in self.descs.iter().take_while(|d| !d.write) {
            if skip >= d.len {
                skip -= d.len;
                continue;
            }
            let n = dst.len().min(d.len - skip);
            ram.get_aligned(d.addr + skip as u64, &mut dst[..n])?;
            dst = &mut dst[n..];
            if dst.is_empty() {
                break;
            }
            skip = 0;
        }
        ensure!(dst.is_empty(), "short readable descriptor chain");
        Ok(())
    }

    /// `len` bytes of the readable or writable descriptors, after `skip` bytes.
    pub fn part(
        &self,
        write: bool,
        mut skip: usize,
        mut len: usize,
    ) -> impl Iterator<Item = Desc> + '_ {
        let descs = self.descs.iter().filter(move |d| d.write == write);
        descs.filter_map(move |d| {
            let start = skip.min(d.len);
            let n = len.min(d.len - start);
            skip -= start;
            len -= n;
            (n > 0).then_some(Desc {
                addr: d.addr + start as u64,
                len: n,
                write,
            })
        })
    }

    pub fn read_all(&self, ram: &Ram) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        for d in self.descs.iter().filter(|d| !d.write) {
            let start = out.len();
            out.resize(start + d.len, 0);
            ram.get_aligned(d.addr, &mut out[start..])?;
        }
        Ok(out)
    }

    pub fn writable_len(&self) -> usize {
        self.descs.iter().filter(|d| d.write).map(|d| d.len).sum()
    }

    pub fn readable_len(&self) -> usize {
        self.descs.iter().filter(|d| !d.write).map(|d| d.len).sum()
    }

    pub fn has_write_after_read(&self) -> bool {
        let mut seen_write = false;
        for d in &self.descs {
            if d.write {
                seen_write = true;
            } else if seen_write {
                return false;
            }
        }
        true
    }

    pub fn write_all(&self, ram: &Ram, mut src: &[u8]) -> Result<usize> {
        let mut written = 0usize;
        for d in self.descs.iter().filter(|d| d.write) {
            if src.is_empty() {
                break;
            }
            let take = d.len.min(src.len());
            ram.put(d.addr, &src[..take])?;
            src = &src[take..];
            written += take;
        }
        Ok(written)
    }

    pub fn write_at_end(&self, ram: &Ram, byte: u8) -> Result<()> {
        let last = self
            .descs
            .iter()
            .rev()
            .find(|d| d.write && d.len > 0)
            .ok_or_else(|| anyhow::anyhow!("missing writable status descriptor"))?;
        ram.put(last.addr + (last.len - 1) as u64, &[byte])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ioapic::TestSink;
    use std::sync::atomic::AtomicU32;

    fn test_spec() -> DeviceSpec {
        DeviceSpec {
            slot: 4,
            device_id: 0x1052,
            subsystem_id: 0x0012,
            class: 9,
            subclass: 2,
            notify_off: 56,
            notify_len: 4,
            isr_off: 60,
            device_off: 64,
            device_len: 16,
            num_queues: 2,
            num_vectors: 3,
        }
    }

    /// Linux turns interrupts on and then looks for completions once more. It
    /// has to find each one there or get an interrupt for it.
    #[test]
    fn no_completion_is_missed() {
        const ROUNDS: u32 = 1_000_000;
        let ram = &Ram::new(8 << 20).unwrap();
        let mut ring = Ring::new(128);
        (ring.desc, ring.avail, ring.used) = (0x1000, 0x2000, 0x3000);
        ring.enable(ram).unwrap();
        let (started, finished) = (&AtomicU32::new(0), &AtomicU32::new(0));
        let mut missed = 0;
        // Cache lines that the other side has just written take time to get.
        let touch_data = || {
            for line in 0..32 {
                ram.put(0x4000 + 64 * line, &[1]).unwrap();
            }
        };
        std::thread::scope(|scope| {
            scope.spawn(move || {
                let mut index = 0;
                for round in 1..=ROUNDS {
                    while started.load(Ordering::Acquire) != round {
                        std::hint::spin_loop();
                    }
                    // The data comes first, so the index has to wait behind it.
                    touch_data();
                    let interrupt = ring.push_used(ram, &mut index, 0, 0).unwrap();
                    finished.store(2 * round + u32::from(interrupt), Ordering::Release);
                }
            });
            for round in 1..=ROUNDS {
                touch_data();
                ram.store_index(ring.avail, 1).unwrap();
                started.store(round, Ordering::Release);
                // Meet the device at a different moment each time.
                for _ in 0..20 + round % 40 {
                    std::hint::spin_loop();
                }
                ram.store_index(ring.avail, 0).unwrap();
                fence(Ordering::SeqCst);
                let found = ram.load_index(ring.used + 2).unwrap() == round as u16;
                let interrupt = loop {
                    let done = finished.load(Ordering::Acquire);
                    if done / 2 == round {
                        break done % 2 == 1;
                    }
                    std::hint::spin_loop();
                };
                missed += u32::from(!found && !interrupt);
            }
        });
        assert_eq!(missed, 0, "of {ROUNDS}");
    }

    #[test]
    fn msix_capability_pba_mask_and_intx_fallback() {
        let sink = TestSink::new();
        let mut core = PciCore::new(test_spec());
        // Walk capability chain through MSI-X (0x11).
        let mut cap = core.config[52] as usize;
        let mut seen = Vec::new();
        while cap != 0 {
            seen.push((cap, core.config[cap]));
            cap = core.config[cap + 1] as usize;
        }
        assert_eq!(seen.last(), Some(&(MSIX_CAP_OFF, 0x11)));
        assert_eq!(core.msix_ctrl(), 2); // 3 entries => Table Size = 2

        // Probe BAR0 & BAR1 sizes.
        core.pci_access(16, 4, Some(u32::MAX), &sink, |_, _, _| 0);
        assert_eq!(
            core.pci_access(16, 4, None, &sink, |_, _, _| 0),
            0xffff_ff01
        );
        core.pci_access(16, 4, Some(0x1301), &sink, |_, _, _| 0);

        core.pci_access(20, 4, Some(u32::MAX), &sink, |_, _, _| 0);
        assert_eq!(
            core.pci_access(20, 4, None, &sink, |_, _, _| 0),
            0xffff_f000
        );
        core.pci_access(20, 4, Some(0xe000_4000), &sink, |_, _, _| 0);
        assert_eq!(core.bar1_offset(0xe000_4010, 4), Some(0x10));

        // BAR1 MSI-X table still decodes when only PCI_COMMAND_IO | MASTER is
        // set on an I/O-BAR device (as OpenBSD does after OVMF clears PCI_COMMAND).
        core.pci_access(4, 2, Some(0), &sink, |_, _, _| 0);
        assert_eq!(core.bar1_offset(0xe000_4010, 4), None);
        core.pci_access(
            4,
            2,
            Some(u32::from(PCI_COMMAND_IO | PCI_COMMAND_MASTER)),
            &sink,
            |_, _, _| 0,
        );
        assert_eq!(core.bar1_offset(0xe000_4010, 4), Some(0x10));
        core.pci_access(4, 2, Some(7), &sink, |_, _, _| 0);

        // INTx fallback when MSI-X is disabled.
        let mut isr = 0u8;
        core.signal_queue(0, &mut isr, &sink);
        assert_eq!(isr, 1);
        assert!(core.intx_asserted(isr));
        // PCI_COMMAND_INTX_DISABLE suppresses INTx line.
        core.pci_access(
            4,
            2,
            Some(u32::from(PCI_COMMAND_INTX_DISABLE | 7)),
            &sink,
            |_, _, _| 0,
        );
        assert!(!core.intx_asserted(isr));
        core.pci_access(4, 2, Some(7), &sink, |_, _, _| 0);
        assert!(core.intx_asserted(isr));

        // Enable MSI-X (masked at reset).
        core.pci_access(MSIX_CAP_OFF + 2, 2, Some(0xc000), &sink, |_, _, _| 0);
        assert!(core.msix_enabled());
        assert!(core.msix_masked());
        assert!(!core.intx_asserted(isr));
        assert_eq!(core.set_queue_vector(0, 1), 1);
        assert_eq!(core.set_queue_vector(1, 99), NO_VECTOR);

        // Configure vector 1 via 64-bit writeq address split across dwords.
        let mut addr = 0xfee0_2000u64.to_le_bytes();
        core.mmio(16, &mut addr, true, &sink);
        let mut data = 0x4051u32.to_le_bytes();
        core.mmio(16 + 8, &mut data, true, &sink);
        let mut ctrl = 0u32.to_le_bytes(); // unmask vector 1
        core.mmio(16 + 12, &mut ctrl, true, &sink);

        // Signal while function-masked latches PBA bit 1.
        isr = 0;
        core.signal_queue(0, &mut isr, &sink);
        assert_eq!(isr, 0);
        assert!(sink.take().is_empty());
        let mut pba = [0u8; 4];
        core.mmio(u64::from(MSIX_PBA_OFFSET), &mut pba, false, &sink);
        assert_eq!(u32::from_le_bytes(pba), 1 << 1);

        // Clearing function mask drains latched vector 1 immediately.
        core.pci_access(MSIX_CAP_OFF + 2, 2, Some(0x8000), &sink, |_, _, _| 0);
        assert_eq!(
            sink.take(),
            vec![Msi {
                address: 0xfee0_2000,
                data: 0x4051,
            }]
        );
        core.mmio(u64::from(MSIX_PBA_OFFSET), &mut pba, false, &sink);
        assert_eq!(u32::from_le_bytes(pba), 0);

        // Unmapped queue vector suppresses delivery silently.
        core.signal_queue(1, &mut isr, &sink);
        assert!(sink.take().is_empty());

        // Per-vector mask latches and unmasks cleanly.
        let mut masked = 1u32.to_le_bytes();
        core.mmio(16 + 12, &mut masked, true, &sink);
        core.signal_queue(0, &mut isr, &sink);
        assert!(sink.take().is_empty());
        core.mmio(16 + 12, &mut ctrl, true, &sink);
        assert_eq!(sink.take().len(), 1);

        // 32-bit dword write at MSIX_CAP_OFF (as OpenBSD msix_addroute uses)
        // updates only enable/mask bits and leaves ID, next, and table size intact.
        core.pci_access(MSIX_CAP_OFF, 4, Some(0xc0ff_ffff), &sink, |_, _, _| 0);
        assert_eq!(core.config[MSIX_CAP_OFF], 0x11);
        assert_eq!(core.config[MSIX_CAP_OFF + 1], 0);
        assert_eq!(core.msix_ctrl(), 0xc002);
        core.signal_queue(0, &mut isr, &sink);
        assert!(sink.take().is_empty());
        core.pci_access(MSIX_CAP_OFF, 4, Some(0x8000_0000), &sink, |_, _, _| 0);
        assert_eq!(core.config[MSIX_CAP_OFF], 0x11);
        assert_eq!(core.config[MSIX_CAP_OFF + 1], 0);
        assert_eq!(core.msix_ctrl(), 0x8002);
        assert_eq!(
            sink.take(),
            vec![Msi {
                address: 0xfee0_2000,
                data: 0x4051,
            }]
        );
        core.pci_access(MSIX_CAP_OFF, 4, Some(0x0000_ffff), &sink, |_, _, _| 0);
        assert!(!core.msix_enabled());
        assert_eq!(core.msix_ctrl(), 2);

        core.reset_vectors();
        assert_eq!(core.config_vector, NO_VECTOR);
        assert_eq!(core.queue_vectors, vec![NO_VECTOR, NO_VECTOR]);
    }
}
