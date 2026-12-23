//! Intel 82093AA-compatible 24-pin I/O APIC and MSI interrupt delivery sink.
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use whp::{Partition, abi::*};

pub const BASE: u64 = 0xfec0_0000;
pub const LEN: u64 = 0x20;
pub const NUM_PINS: usize = 24;
pub const IO_APIC_ID: u8 = 8;
const IO_APIC_VERSION: u8 = 0x11;

const IOREGSEL: u64 = 0x00;
const IOWIN: u64 = 0x10;

// Preserve read-only delivery_status (bit 12) and remote_irr (bit 14).
const REDIR_WRITE_MASK: u64 = 0xff00_0000_0001_afff;
const REDIR_DELIVERY_MODE_SHIFT: u64 = 8;
const REDIR_LOGICAL: u64 = 1 << 11;
const REDIR_REMOTE_IRR: u64 = 1 << 14;
const REDIR_LEVEL: u64 = 1 << 15;
const REDIR_MASKED: u64 = 1 << 16;

const MSI_ADDR_PREFIX: u64 = 0xfee0_0000;
const MSI_ADDR_LOGICAL: u64 = 1 << 2;
const MSI_ADDR_RH: u64 = 1 << 3;
const MSI_DATA_LEVEL_ASSERT: u32 = 1 << 14;
const MSI_DATA_LEVEL_TRIGGER: u32 = 1 << 15;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Msi {
    pub address: u64,
    pub data: u32,
}

pub trait InterruptSink: Send + Sync {
    fn msi(&self, msi: Msi);
}

pub struct WhpInterruptSink(pub Arc<Partition>);

impl InterruptSink for WhpInterruptSink {
    fn msi(&self, msi: Msi) {
        if (msi.address & 0xfff0_0000) != MSI_ADDR_PREFIX {
            tracing::warn!(
                addr = format_args!("{:#x}", msi.address),
                "ignoring invalid MSI address"
            );
            return;
        }
        let destination = ((msi.address >> 12) & 0xff) as u32;
        let dest_mode = if (msi.address & MSI_ADDR_LOGICAL) != 0 {
            WHvX64InterruptDestinationModeLogical
        } else {
            WHvX64InterruptDestinationModePhysical
        };
        let vector = msi.data & 0xff;
        let delivery_mode = (msi.data >> 8) & 7;
        let typ = match delivery_mode {
            0 => WHvX64InterruptTypeFixed,
            1 => WHvX64InterruptTypeLowestPriority,
            4 => WHvX64InterruptTypeNmi,
            _ => {
                tracing::warn!(
                    delivery_mode,
                    vector,
                    "ignoring unsupported MSI delivery mode"
                );
                return;
            }
        };
        let level = (msi.data & MSI_DATA_LEVEL_TRIGGER) != 0;
        // Native x86 edge MSIs have both level-trigger (15) and assert (14) cleared.
        // Only ignore explicit level-triggered deassert messages.
        if level && (msi.data & MSI_DATA_LEVEL_ASSERT) == 0 {
            return;
        }
        let trigger_mode = if level {
            WHvX64InterruptTriggerModeLevel
        } else {
            WHvX64InterruptTriggerModeEdge
        };
        if let Err(error) = self
            .0
            .interrupt(typ, dest_mode, trigger_mode, destination, vector)
        {
            tracing::warn!(
                %error,
                destination,
                vector,
                level,
                "failed to deliver interrupt via WHP"
            );
        }
    }
}

#[derive(Clone, Copy, Serialize, Deserialize)]
struct Entry {
    redir: u64,
    line_level: bool,
}

impl Default for Entry {
    fn default() -> Self {
        Self {
            redir: REDIR_MASKED,
            line_level: false,
        }
    }
}

impl Entry {
    fn is_level(self) -> bool {
        let mode = (self.redir >> REDIR_DELIVERY_MODE_SHIFT) & 7;
        (self.redir & REDIR_LEVEL) != 0 && (mode == 0 || mode == 1)
    }

    fn as_msi(self) -> Msi {
        let vector = (self.redir & 0xff) as u32;
        let delivery_mode = ((self.redir >> REDIR_DELIVERY_MODE_SHIFT) & 7) as u32;
        let logical = (self.redir & REDIR_LOGICAL) != 0;
        let level = (self.redir & REDIR_LEVEL) != 0;
        let dest = ((self.redir >> 56) & 0xff) as u32;
        let rh = u64::from(delivery_mode == 1);
        let address = MSI_ADDR_PREFIX
            | u64::from(dest << 12)
            | (rh * MSI_ADDR_RH)
            | (u64::from(logical) * MSI_ADDR_LOGICAL);
        let data = vector
            | (delivery_mode << 8)
            | MSI_DATA_LEVEL_ASSERT
            | (u32::from(level) * MSI_DATA_LEVEL_TRIGGER);
        Msi { address, data }
    }

    fn evaluate(&mut self, sink: &dyn InterruptSink, rising_edge: bool) {
        if (self.redir & REDIR_MASKED) != 0 {
            return;
        }
        let level = self.is_level();
        if level {
            if !self.line_level || (self.redir & REDIR_REMOTE_IRR) != 0 {
                return;
            }
            self.redir |= REDIR_REMOTE_IRR;
        } else if !rising_edge {
            return;
        }
        sink.msi(self.as_msi());
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct IoApic {
    id: u8,
    index: u8,
    entries: [Entry; NUM_PINS],
}

impl Default for IoApic {
    fn default() -> Self {
        Self {
            id: IO_APIC_ID,
            index: 0,
            entries: [Entry::default(); NUM_PINS],
        }
    }
}

impl IoApic {
    pub fn contains(gpa: u64) -> bool {
        (BASE..BASE + LEN).contains(&gpa)
    }

    pub fn mmio(&mut self, offset: u64, data: &mut [u8], write: bool, sink: &dyn InterruptSink) {
        if offset == IOREGSEL {
            if write {
                if let Some(&b) = data.first() {
                    self.index = b;
                }
            } else {
                let bytes = u32::from(self.index).to_le_bytes();
                let n = data.len().min(4);
                data[..n].copy_from_slice(&bytes[..n]);
                if data.len() > n {
                    data[n..].fill(0);
                }
            }
            return;
        }
        if (IOWIN..IOWIN + 4).contains(&offset) {
            let byte_off = (offset - IOWIN) as usize;
            let mut val = self.read_reg().to_le_bytes();
            let n = data.len().min(4 - byte_off);
            if write {
                val[byte_off..byte_off + n].copy_from_slice(&data[..n]);
                self.write_reg(u32::from_le_bytes(val), sink);
            } else {
                data[..n].copy_from_slice(&val[byte_off..byte_off + n]);
                if data.len() > n {
                    data[n..].fill(0);
                }
            }
            return;
        }
        if !write {
            data.fill(0);
        }
    }

    fn read_reg(&self) -> u32 {
        match self.index {
            0x00 => u32::from(self.id) << 24,
            0x01 => (u32::from((NUM_PINS - 1) as u8) << 16) | u32::from(IO_APIC_VERSION),
            0x02 => 0,
            idx @ 0x10..=0x3f => {
                let pin = ((idx - 0x10) / 2) as usize;
                let entry = self.entries[pin].redir;
                if idx & 1 == 1 {
                    (entry >> 32) as u32
                } else {
                    entry as u32
                }
            }
            _ => 0,
        }
    }

    fn write_reg(&mut self, value: u32, sink: &dyn InterruptSink) {
        match self.index {
            0x00 => self.id = ((value >> 24) & 0x0f) as u8,
            0x01 | 0x02 => (),
            idx @ 0x10..=0x3f => {
                let pin = ((idx - 0x10) / 2) as usize;
                let entry = &mut self.entries[pin];
                let old = entry.redir;
                let mut next = old;
                if idx & 1 == 1 {
                    next = (next & 0xffff_ffff) | (u64::from(value) << 32);
                } else {
                    next = (next & !0xffff_ffff) | u64::from(value);
                }
                entry.redir = (old & !REDIR_WRITE_MASK) | (next & REDIR_WRITE_MASK);
                if !entry.is_level() {
                    entry.redir &= !REDIR_REMOTE_IRR;
                }
                entry.evaluate(sink, false);
            }
            _ => (),
        }
    }

    pub fn set_irq(&mut self, gsi: u8, asserted: bool, sink: &dyn InterruptSink) {
        let Some(entry) = self.entries.get_mut(usize::from(gsi)) else {
            return;
        };
        let old = std::mem::replace(&mut entry.line_level, asserted);
        if asserted {
            entry.evaluate(sink, !old);
        }
    }

    pub fn pulse(&mut self, gsi: u8, sink: &dyn InterruptSink) {
        self.set_irq(gsi, true, sink);
        self.set_irq(gsi, false, sink);
    }

    pub fn eoi(&mut self, vector: u32, sink: &dyn InterruptSink) {
        let v = u64::from(vector & 0xff);
        for entry in &mut self.entries {
            if (entry.redir & 0xff) == v && (entry.redir & REDIR_REMOTE_IRR) != 0 {
                entry.redir &= !REDIR_REMOTE_IRR;
                entry.evaluate(sink, false);
            }
        }
    }
}

#[cfg(test)]
pub struct TestSink(std::sync::Mutex<Vec<Msi>>);

#[cfg(test)]
impl TestSink {
    pub fn new() -> Self {
        Self(std::sync::Mutex::new(Vec::new()))
    }

    pub fn take(&self) -> Vec<Msi> {
        std::mem::take(&mut *self.0.lock().unwrap())
    }
}

#[cfg(test)]
impl InterruptSink for TestSink {
    fn msi(&self, msi: Msi) {
        self.0.lock().unwrap().push(msi);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_reg(ioapic: &mut IoApic, sink: &dyn InterruptSink, index: u8, val: u32) {
        let mut idx = [index, 0, 0, 0];
        ioapic.mmio(IOREGSEL, &mut idx, true, sink);
        let mut data = val.to_le_bytes();
        ioapic.mmio(IOWIN, &mut data, true, sink);
    }

    fn read_reg(ioapic: &mut IoApic, sink: &dyn InterruptSink, index: u8) -> u32 {
        let mut idx = [index, 0, 0, 0];
        ioapic.mmio(IOREGSEL, &mut idx, true, sink);
        let mut data = [0u8; 4];
        ioapic.mmio(IOWIN, &mut data, false, sink);
        u32::from_le_bytes(data)
    }

    fn program_pin(
        ioapic: &mut IoApic,
        sink: &dyn InterruptSink,
        pin: u8,
        vector: u8,
        dest: u8,
        level: bool,
        masked: bool,
    ) {
        let lo = u32::from(vector) | (u32::from(level) << 15) | (u32::from(masked) << 16);
        let hi = u32::from(dest) << 24;
        write_reg(ioapic, sink, 0x10 + pin * 2 + 1, hi);
        write_reg(ioapic, sink, 0x10 + pin * 2, lo);
    }

    #[test]
    fn registers_id_version_and_readonly_bits() {
        let sink = TestSink::new();
        let mut ioapic = IoApic::default();
        assert_eq!(
            read_reg(&mut ioapic, &sink, 0x00),
            u32::from(IO_APIC_ID) << 24
        );
        assert_eq!(read_reg(&mut ioapic, &sink, 0x01), (23 << 16) | 0x11);
        assert_eq!(read_reg(&mut ioapic, &sink, 0x02), 0);
        write_reg(&mut ioapic, &sink, 0x00, 0x0300_0000);
        assert_eq!(read_reg(&mut ioapic, &sink, 0x00), 0x0300_0000);
        // Guest writes cannot forge delivery_status (12) or remote_irr (14).
        write_reg(&mut ioapic, &sink, 0x10, 0x0000_5030);
        assert_eq!(read_reg(&mut ioapic, &sink, 0x10), 0x0000_0030);
    }

    #[test]
    fn edge_pulse_and_masking() {
        let sink = TestSink::new();
        let mut ioapic = IoApic::default();
        program_pin(&mut ioapic, &sink, 2, 0x32, 3, false, true);
        ioapic.pulse(2, &sink);
        assert!(sink.take().is_empty());

        // Unmasking after a missed edge does not fire.
        program_pin(&mut ioapic, &sink, 2, 0x32, 3, false, false);
        assert!(sink.take().is_empty());

        ioapic.set_irq(2, true, &sink);
        ioapic.set_irq(2, true, &sink); // duplicate high does not re-edge
        assert_eq!(
            sink.take(),
            vec![Msi {
                address: 0xfee0_3000,
                data: 0x4032,
            }]
        );
        ioapic.set_irq(2, false, &sink);
        ioapic.set_irq(2, true, &sink);
        assert_eq!(sink.take().len(), 1);
    }

    #[test]
    fn level_remote_irr_eoi_and_unmask() {
        let sink = TestSink::new();
        let mut ioapic = IoApic::default();
        // Assert while masked, then unmask to trigger delivery.
        program_pin(&mut ioapic, &sink, 16, 0x41, 2, true, true);
        ioapic.set_irq(16, true, &sink);
        assert!(sink.take().is_empty());

        program_pin(&mut ioapic, &sink, 16, 0x41, 2, true, false);
        assert_eq!(
            sink.take(),
            vec![Msi {
                address: 0xfee0_2000,
                data: 0xc041,
            }]
        );
        assert_ne!(read_reg(&mut ioapic, &sink, 0x10 + 32) & (1 << 14), 0);

        // Staying high does not re-deliver until EOI.
        ioapic.set_irq(16, true, &sink);
        assert!(sink.take().is_empty());

        // EOI for an unrelated vector does nothing.
        ioapic.eoi(0x42, &sink);
        assert!(sink.take().is_empty());

        // EOI for 0x41 clears remote_irr and re-asserts because line stays high.
        ioapic.eoi(0x41, &sink);
        assert_eq!(
            sink.take(),
            vec![Msi {
                address: 0xfee0_2000,
                data: 0xc041,
            }]
        );

        // Drop line before EOI: clears remote_irr without re-delivering.
        ioapic.set_irq(16, false, &sink);
        ioapic.eoi(0x41, &sink);
        assert!(sink.take().is_empty());
        assert_eq!(read_reg(&mut ioapic, &sink, 0x10 + 32) & (1 << 14), 0);
    }

    #[test]
    fn switching_level_to_edge_clears_remote_irr() {
        let sink = TestSink::new();
        let mut ioapic = IoApic::default();
        program_pin(&mut ioapic, &sink, 9, 0x39, 0, true, false);
        ioapic.set_irq(9, true, &sink);
        assert_eq!(sink.take().len(), 1);
        assert_ne!(read_reg(&mut ioapic, &sink, 0x10 + 18) & (1 << 14), 0);
        program_pin(&mut ioapic, &sink, 9, 0x39, 0, false, false);
        assert_eq!(read_reg(&mut ioapic, &sink, 0x10 + 18) & (1 << 14), 0);
    }
}
