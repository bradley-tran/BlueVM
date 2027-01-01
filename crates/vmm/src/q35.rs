//! What the UEFI firmware needs of Intel's Q35 chipset: the host bridge with
//! memory-mapped access to PCI configuration, and the bridge to the legacy
//! devices with the power management registers.
use crate::pci::extract;
use serde::{Deserialize, Serialize};

/// Power management registers, which `Board` always has here.
const PM_BASE: u32 = 0x600;
/// 256 buses with 1 MiB each.
pub const ECAM_BASE: u64 = 0xe000_0000;
/// SeaBIOS unconditionally places Q35 PCIEXBAR here.
pub const BIOS_ECAM_BASE: u64 = 0xb000_0000;
pub const ECAM_SIZE: u64 = 256 << 20;
/// The slot of the bridge to the legacy devices.
pub const LPC_SLOT: u32 = 31;

const PCIEXBAR: usize = 0x60;
const PMBASE: usize = 0x40;

#[derive(Clone, Serialize, Deserialize)]
pub struct Q35 {
    #[serde(with = "crate::state::array")]
    host: [u8; 256],
    #[serde(with = "crate::state::array")]
    lpc: [u8; 256],
}

impl Q35 {
    pub fn new() -> Self {
        let mut host = [0; 256];
        host[..4].copy_from_slice(&0x29c0_8086u32.to_le_bytes());
        host[0xb] = 6; // host bridge
        let mut lpc = [0; 256];
        lpc[..4].copy_from_slice(&0x2918_8086u32.to_le_bytes());
        lpc[4] = 3; // I/O and memory are always decoded
        lpc[0xa] = 1; // ISA bridge
        lpc[0xb] = 6;
        lpc[PMBASE] = 1; // I/O space
        Self { host, lpc }
    }

    /// Configuration register of the host bridge (slot 0) or the other one.
    pub fn config(&mut self, slot: u32, offset: usize, width: u8, write: Option<u32>) -> u32 {
        let (config, writable): (_, fn(usize) -> bool) = if slot == 0 {
            // Memory-mapped configuration, legacy memory areas.
            (&mut self.host, |i| matches!(i, 0x60..0x68 | 0x90..0x97))
        } else {
            // Power management, interrupt routing, chipset registers.
            (
                &mut self.lpc,
                |i| matches!(i, 0x3c | 0x40..0x45 | 0x60..0x64 | 0x68..0x6c | 0xf0..0xf4),
            )
        };
        if let Some(value) = write {
            for (i, byte) in value.to_le_bytes().into_iter().enumerate() {
                if i < usize::from(width) && writable(offset + i) {
                    config[offset + i] = byte;
                }
            }
            // The registers behind this address cannot move.
            let base = (PM_BASE | 1).to_le_bytes();
            if slot != 0 && extract(config, PMBASE, 4) & 0xff80 != 0 {
                config[PMBASE..PMBASE + 4].copy_from_slice(&base);
            }
        }
        extract(config, offset, width)
    }

    /// Slot, function and register, if this address stands for a configuration
    /// register. Matches the 256 MiB ECAM window programmed in `PCIEXBAR`.
    pub fn register(&self, gpa: u64) -> Option<(u32, u32)> {
        let bar = extract(&self.host, PCIEXBAR, 4);
        if bar & 7 != 1 {
            return None;
        }
        let base = u64::from(bar & 0xf000_0000);
        let offset = gpa.checked_sub(base).filter(|&o| o < ECAM_SIZE)?;
        Some(((offset >> 12) as u32, (offset & 0xfff) as u32))
    }
}
