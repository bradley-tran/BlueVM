//! The configuration registers of a device like those in Intel's chipsets: one
//! window in memory, and one interrupt that can be a message (MSI).
use crate::{
    ioapic::{InterruptSink, Msi},
    pci::extract,
};

pub const MSI: usize = 0x80;
const ADDRESS: usize = MSI + 4;
const DATA: usize = MSI + 12;

pub struct Function {
    pub config: [u8; 256],
    /// Where the address of the window is.
    bar: usize,
    size: u32,
}

impl Function {
    /// `class` starts with the programming interface.
    pub fn new(slot: u8, id: u32, class: [u8; 3], bar: usize, size: u32) -> Self {
        let mut config = [0; 256];
        config[..4].copy_from_slice(&id.to_le_bytes());
        config[6] = 0x10; // capabilities list
        config[8] = 2; // revision
        config[9..12].copy_from_slice(&class);
        config[44..48].copy_from_slice(&0x1100_1af4u32.to_le_bytes());
        config[52] = MSI as u8;
        config[60] = 16 + ((slot - 1) & 7);
        config[61] = 1; // INTA#
        config[MSI] = 5;
        config[MSI + 2] = 0x80; // 64-bit addresses
        Self { config, bar, size }
    }

    pub fn access(&mut self, offset: usize, width: u8, write: Option<u32>) -> u32 {
        if let Some(value) = write {
            let address = (!(self.size - 1)).to_le_bytes();
            let bytes = value.to_le_bytes();
            for (at, byte) in (offset..offset + usize::from(width)).zip(bytes) {
                let mask = match at {
                    4 => 0b110,
                    5 => 0b100, // no INTA#
                    60 => 0xff,
                    _ if (self.bar..self.bar + 4).contains(&at) => address[at - self.bar],
                    _ if at == MSI + 2 => 1,
                    ADDRESS => 0xfc,
                    _ if (ADDRESS + 1..ADDRESS + 8).contains(&at) => 0xff,
                    _ if (DATA..DATA + 2).contains(&at) => 0xff,
                    _ => 0,
                };
                self.config[at] = self.config[at] & !mask | byte & mask;
            }
        }
        extract(&self.config, offset, width)
    }

    fn command(&self) -> u32 {
        extract(&self.config, 4, 2)
    }

    /// Offset of this address in the window.
    pub fn offset(&self, gpa: u64, len: usize) -> Option<usize> {
        let base = u64::from(extract(&self.config, self.bar, 4) & !0xfff);
        let at = gpa.checked_sub(base)?;
        (self.command() & 2 != 0 && base != 0 && at + len as u64 <= self.size.into())
            .then_some(at as usize)
    }

    /// Whether the device may access the guest's memory.
    pub fn is_master(&self) -> bool {
        self.command() & 4 != 0
    }

    fn uses_messages(&self) -> bool {
        self.config[MSI + 2] & 1 != 0
    }

    pub fn irq_line(&self) -> u8 {
        self.config[60]
    }

    /// Whether an interrupt goes through INTA#.
    pub fn uses_intx(&self) -> bool {
        !self.uses_messages() && self.command() & 1 << 10 == 0
    }

    /// Interrupt the guest, unless it uses INTA#.
    pub fn notify(&self, sink: &dyn InterruptSink) {
        if self.uses_messages() && self.is_master() {
            let at = |offset| extract(&self.config, offset, 4);
            sink.msi(Msi {
                address: u64::from(at(ADDRESS)) | u64::from(at(ADDRESS + 4)) << 32,
                data: at(DATA) & 0xffff,
            });
        }
    }
}
