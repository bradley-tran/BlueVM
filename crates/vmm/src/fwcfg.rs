//! QEMU's `fw_cfg` interface, through which the UEFI firmware learns about the
//! machine: its memory, processors, ACPI and SMBIOS tables, and boot order.
use crate::machine::Ram;
use anyhow::Result;
use serde::{Deserialize, Serialize};

pub const SELECT: u16 = 0x510;
pub const DATA: u16 = 0x511;
const DMA_HIGH: u16 = 0x514;
const DMA_LOW: u16 = 0x518;

const SIGNATURE: u16 = 0;
const VERSION: u16 = 1;
const RAM_SIZE: u16 = 0x03;
const CPUS: u16 = 5;
const BOOT_MENU: u16 = 0x0e;
const MAX_CPUS: u16 = 0x0f;
const DIRECTORY: u16 = 0x19;
const FIRST_FILE: u16 = 0x20;

const DMA_ERROR: u32 = 1;
const DMA_READ: u32 = 2;
const DMA_SKIP: u32 = 4;
const DMA_SELECT: u32 = 8;
const DMA_WRITE: u32 = 16;

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct FwCfg {
    items: Vec<(u16, Vec<u8>)>,
    at: Position,
}

/// Where the guest reads next.
#[derive(Clone, Default, Serialize, Deserialize)]
struct Position {
    key: u16,
    offset: usize,
    dma_high: u32,
}

impl FwCfg {
    pub fn new(cpus: u32, low_ram: usize, files: Vec<(&str, Vec<u8>)>) -> Self {
        let mut directory = (files.len() as u32).to_be_bytes().to_vec();
        let mut items = vec![
            (SIGNATURE, b"QEMU".to_vec()),
            (VERSION, 3u32.to_le_bytes().to_vec()), // with DMA
            (RAM_SIZE, (low_ram as u64).to_le_bytes().to_vec()),
            (CPUS, (cpus as u16).to_le_bytes().to_vec()),
            (BOOT_MENU, 1u16.to_le_bytes().to_vec()),
            (MAX_CPUS, (cpus as u16).to_le_bytes().to_vec()),
        ];
        for (key, (name, data)) in (FIRST_FILE..).zip(files) {
            assert!(name.len() < 56, "long fw_cfg name");
            directory.extend((data.len() as u32).to_be_bytes());
            directory.extend(key.to_be_bytes());
            directory.extend([0; 2]);
            directory.extend(name.as_bytes());
            directory.resize(directory.len() + 56 - name.len(), 0);
            items.push((key, data));
        }
        items.push((DIRECTORY, directory));
        Self {
            items,
            at: Position::default(),
        }
    }

    pub fn contains(port: u16) -> bool {
        (SELECT..=DATA).contains(&port) || (DMA_HIGH..DMA_LOW + 4).contains(&port)
    }

    fn select(&mut self, key: u16) {
        self.at.key = key;
        self.at.offset = 0;
    }

    /// Behind the end of an item there are zeros.
    pub fn read(&mut self, out: &mut [u8]) {
        let item = self.items.iter().find(|item| item.0 == self.at.key);
        let rest = item
            .and_then(|item| item.1.get(self.at.offset..))
            .unwrap_or_default();
        let n = rest.len().min(out.len());
        out[..n].copy_from_slice(&rest[..n]);
        out[n..].fill(0);
        self.at.offset = self.at.offset.saturating_add(out.len());
    }

    pub fn io(&mut self, ram: &Ram, port: u16, width: u8, write: Option<u32>) -> u32 {
        match (port, width, write) {
            (SELECT, 2, Some(key)) => self.select(key as u16),
            (DATA, 1, None) => {
                let mut byte = [0];
                self.read(&mut byte);
                return byte[0].into();
            }
            (DMA_HIGH, 4, None) => return u32::from_le_bytes(*b"QEMU"),
            (DMA_LOW, 4, None) => return u32::from_le_bytes(*b" CFG"),
            (DMA_HIGH, 4, Some(v)) => self.at.dma_high = v.swap_bytes(),
            (DMA_LOW, 4, Some(v)) => {
                let high = std::mem::take(&mut self.at.dma_high);
                let gpa = u64::from(high) << 32 | u64::from(v.swap_bytes());
                if let Err(error) = self.dma(ram, gpa) {
                    tracing::warn!(%error, "firmware configuration request failed");
                }
            }
            _ => (),
        }
        0
    }

    /// Carry out the request at this address and report the result there.
    fn dma(&mut self, ram: &Ram, gpa: u64) -> Result<()> {
        let request = ram.read::<16>(gpa)?;
        let word = |i: usize| u32::from_be_bytes(request[i..i + 4].try_into().unwrap());
        let (control, len) = (word(0), word(4) as usize);
        let addr = u64::from(word(8)) << 32 | u64::from(word(12));
        let result = self.transfer(ram, control, len, addr);
        let status = if result.is_ok() { 0 } else { DMA_ERROR };
        ram.put(gpa, &status.to_be_bytes())?;
        result
    }

    fn transfer(&mut self, ram: &Ram, control: u32, len: usize, addr: u64) -> Result<()> {
        if control & DMA_SELECT != 0 {
            self.select((control >> 16) as u16);
        }
        if control & DMA_READ != 0 {
            ram.check_range(addr, len)?;
            let mut buffer = [0; 4096];
            for start in (0..len).step_by(buffer.len()) {
                let part = &mut buffer[..(len - start).min(4096)];
                self.read(part);
                ram.put(addr + start as u64, part)?;
            }
        } else if control & DMA_WRITE != 0 {
            anyhow::bail!("item {:#x} is read-only", self.at.key);
        } else if control & DMA_SKIP != 0 {
            self.at.offset = self.at.offset.saturating_add(len);
        }
        Ok(())
    }
}

/// Commands that tell the firmware how to place tables which contain addresses
/// of each other (`etc/table-loader`).
#[derive(Default)]
pub struct Loader(Vec<u8>);
impl Loader {
    fn command(&mut self, kind: u32, fields: &[&[u8]]) {
        let start = self.0.len();
        self.0.extend(kind.to_le_bytes());
        for field in fields {
            self.0.extend(*field);
        }
        self.0.resize(start + 128, 0);
    }

    fn name(file: &str) -> [u8; 56] {
        let mut name = [0; 56];
        name[..file.len()].copy_from_slice(file.as_bytes());
        name
    }

    /// Place a file in memory, below 1 MiB if `low`.
    pub fn allocate(&mut self, file: &str, align: u32, low: bool) {
        let zone = [if low { 2 } else { 1 }];
        self.command(1, &[&Self::name(file), &align.to_le_bytes(), &zone]);
    }

    /// Add the address of file `to` to the pointer at this offset in file `at`.
    pub fn pointer(&mut self, at: &str, offset: usize, size: u8, to: &str) {
        let offset = (offset as u32).to_le_bytes();
        self.command(2, &[&Self::name(at), &Self::name(to), &offset, &[size]]);
    }

    /// Update the checksum at this offset, which covers `start..start + len`.
    pub fn checksum(&mut self, file: &str, offset: usize, start: usize, len: usize) {
        let [offset, start, len] = [offset, start, len].map(|v| (v as u32).to_le_bytes());
        self.command(3, &[&Self::name(file), &offset, &start, &len]);
    }

    pub fn finish(self) -> Vec<u8> {
        self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> FwCfg {
        FwCfg::new(
            3,
            1 << 20,
            vec![("a", vec![7; 5000]), ("etc/b", b"second".to_vec())],
        )
    }

    fn select(config: &mut FwCfg, ram: &Ram, key: u16) {
        config.io(ram, SELECT, 2, Some(key.into()));
    }

    #[test]
    fn firmware_finds_files_by_name() -> Result<()> {
        let ram = Ram::new(1 << 20)?;
        let mut config = config();
        assert_eq!(config.io(&ram, DATA, 1, None), u32::from(b'Q'));
        select(&mut config, &ram, CPUS);
        assert_eq!(config.io(&ram, DATA, 1, None), 3);
        select(&mut config, &ram, DIRECTORY);
        let mut directory = [0; 4 + 2 * 64];
        config.read(&mut directory);
        assert_eq!(directory[..4], 2u32.to_be_bytes());
        let entry = &directory[4 + 64..];
        assert_eq!(entry[..4], 6u32.to_be_bytes());
        assert_eq!(entry[8..14], *b"etc/b\0");
        select(&mut config, &ram, u16::from_be_bytes([entry[4], entry[5]]));
        // There are only zeros behind the end.
        let mut data = [1; 9];
        config.read(&mut data);
        assert_eq!(&data, b"second\0\0\0");
        config.read(&mut data);
        assert_eq!(data, [0; 9]);
        select(&mut config, &ram, 0x7fff);
        assert_eq!(config.io(&ram, DATA, 1, None), 0);
        Ok(())
    }

    #[test]
    fn requests_stay_inside_the_memory() -> Result<()> {
        let ram = Ram::new(1 << 20)?;
        let mut config = config();
        let request = |config: &mut FwCfg, at: u64, control: u32, len: u32, to: u64| {
            let mut data = [control.to_be_bytes(), len.to_be_bytes()].concat();
            data.extend(to.to_be_bytes());
            let _ = ram.put(at, &data);
            config.io(&ram, DMA_HIGH, 4, Some(((at >> 32) as u32).swap_bytes()));
            config.io(&ram, DMA_LOW, 4, Some((at as u32).swap_bytes()));
            ram.read::<4>(at).map(u32::from_be_bytes)
        };
        let first = u32::from(FIRST_FILE) << 16 | DMA_SELECT;
        assert_eq!(request(&mut config, 64, first | DMA_READ, 5000, 0x1000)?, 0);
        assert_eq!(ram.read::<5001>(0x1000)?[4998..], [7, 7, 0]);
        assert_eq!(request(&mut config, 64, first | DMA_SKIP, 4999, 0)?, 0);
        assert_eq!(request(&mut config, 64, DMA_READ, 2, 0x3000)?, 0);
        assert_eq!(ram.read::<2>(0x3000)?, [7, 0]);
        for (len, to) in [
            (1, 1 << 20),
            (4096, (1 << 20) - 4095),
            (u32::MAX, 0),
            (16, u64::MAX - 7),
        ] {
            let result = request(&mut config, 64, first | DMA_READ, len, to)?;
            assert_eq!(result, DMA_ERROR, "{len} bytes to {to:#x}");
        }
        assert_eq!(
            request(&mut config, 64, first | DMA_WRITE, 4, 0)?,
            DMA_ERROR
        );
        // Not even the request is in memory.
        for at in [1 << 20, u64::MAX - 3] {
            assert!(request(&mut config, at, first | DMA_READ, 4, 0).is_err());
        }
        assert_eq!(request(&mut config, (1 << 20) - 8, DMA_READ, 4, 0)?, 0);

        // The place in a file survives a suspend.
        select(&mut config, &ram, FIRST_FILE + 1);
        config.read(&mut [0; 3]);
        let mut config = crate::state::reload(config);
        assert_eq!(config.io(&ram, DATA, 1, None), u32::from(b'o'));
        Ok(())
    }
}
