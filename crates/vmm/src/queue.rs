//! Legacy split virtqueues. Direct descriptors only, one page each for
//! descriptors/available entries and used entries with our fixed queue size.
use super::machine::Ram;
use anyhow::{Result, ensure};

pub const Q: u16 = 128;
pub const PAGE: u64 = 4096;

#[derive(Clone, Copy)]
pub struct Desc {
    pub addr: u64,
    pub len: usize,
    pub write: bool,
}

#[derive(Default, Clone, Copy)]
pub struct Queue {
    pub pfn: u32,
    pub last: u16,
}

impl Queue {
    fn base(&self) -> u64 {
        u64::from(self.pfn) * PAGE
    }
    fn slot(&self) -> u64 {
        u64::from(self.last % Q)
    }
    pub fn head(&self, ram: &Ram) -> Result<Option<u16>> {
        if self.pfn == 0 {
            return Ok(None);
        }
        let avail = self.base() + 16 * u64::from(Q);
        let end = u16::from_le_bytes(ram.read(avail + 2)?);
        ensure!(end.wrapping_sub(self.last) <= Q, "virtqueue overflow");
        if end == self.last {
            return Ok(None);
        }
        let head = u16::from_le_bytes(ram.read(avail + 4 + self.slot() * 2)?);
        ensure!(head < Q, "invalid descriptor head");
        Ok(Some(head))
    }
    pub fn chain(&self, ram: &Ram, mut index: u16, limit: usize) -> Result<Vec<Desc>> {
        let mut chain = Vec::new();
        let mut total = 0;
        loop {
            ensure!(
                index < Q && chain.len() < Q as usize,
                "invalid descriptor chain"
            );
            let ptr = self.base() + 16 * u64::from(index);
            let flags = u16::from_le_bytes(ram.read(ptr + 12)?);
            ensure!(flags & !3 == 0, "unsupported descriptor");
            let desc = Desc {
                addr: u64::from_le_bytes(ram.read(ptr)?),
                len: u32::from_le_bytes(ram.read(ptr + 8)?) as usize,
                write: flags & 2 != 0,
            };
            total += desc.len;
            ensure!(total <= limit, "excessive virtio request");
            ram.check_range(desc.addr, desc.len)?;
            chain.push(desc);
            if flags & 1 == 0 {
                return Ok(chain);
            }
            index = u16::from_le_bytes(ram.read(ptr + 14)?);
        }
    }
    pub fn complete(&mut self, ram: &Ram, head: u16, written: u32) -> Result<()> {
        let used = self.base() + PAGE;
        let rec = used + 4 + self.slot() * 8;
        ram.put(rec, &u32::from(head).to_le_bytes())?;
        ram.put(rec + 4, &written.to_le_bytes())?;
        self.last = self.last.wrapping_add(1);
        ram.put(used + 2, &self.last.to_le_bytes())
    }
}
