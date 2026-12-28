//! Synchronous virtio-blk requests for the read-write disk and read-only ISO.
use super::{
    machine::Ram,
    queue::{Desc, Q, Queue},
};
use anyhow::{Context, Result, bail, ensure};
use bluevm_core::Disk;

pub const SIZE_MAX: u32 = 128 << 10;
pub const SEG_MAX: u32 = 32;
const MAX_IO: usize = (SIZE_MAX * SEG_MAX) as usize;
pub struct Block {
    pub disk: Disk,
    pub capacity: u64,
    pub ro: bool,
}

#[cfg(test)]
#[path = "block_tests.rs"]
mod tests;

impl Block {
    pub fn new(disk: Disk, ro: bool) -> Self {
        Self {
            capacity: disk.capacity() / 512,
            disk,
            ro,
        }
    }
    pub fn process(&mut self, r: &Ram, queue: &mut Queue) -> Result<()> {
        for _ in 0..Q {
            let Some(head) = queue.head(r)? else { break };
            // The advertised limit covers data only, excluding the request
            // header and the one-byte completion status.
            let mut chain = queue.chain(r, head, MAX_IO + 16 + 1)?;
            let status = chain.pop().context("empty block request")?;
            ensure!(
                status.write && status.len >= 1 && !chain.is_empty(),
                "no block status"
            );
            let (code, n) = match self.request(r, &chain) {
                Ok(n) => (0, n),
                Err(e) => {
                    tracing::warn!(error=%e,"block I/O failed");
                    (1, 0)
                }
            };
            r.put(status.addr, &[code])?;
            queue.complete(r, head, n + 1)?;
        }
        Ok(())
    }
    fn request(&mut self, r: &Ram, chain: &[Desc]) -> Result<u32> {
        let header = chain[0];
        ensure!(!header.write && header.len == 16, "bad virtio header");
        let hdr = r.read::<16>(header.addr)?;
        let op = u32::from_le_bytes(hdr[..4].try_into()?);
        let sector = u64::from_le_bytes(hdr[8..].try_into()?);
        let data = &chain[1..];
        if op == 4 {
            if !self.ro {
                self.disk.flush()?;
            }
            return Ok(0);
        }
        if op == 8 {
            let d = data.first().context("no ID buffer")?;
            ensure!(d.write && d.len >= 20, "bad ID buffer");
            let id = if self.ro {
                b"BlueVM installer    "
            } else {
                b"BlueVM system disk  "
            };
            r.put(d.addr, id)?;
            return Ok(20);
        }
        if op > 1 || (op == 1 && self.ro) {
            bail!("unsupported block operation")
        }
        let total: usize = data.iter().map(|d| d.len).sum();
        ensure!(
            total.is_multiple_of(512)
                && sector <= self.capacity
                && (total / 512) as u64 <= self.capacity - sector,
            "block I/O beyond disk"
        );
        let mut buf = vec![0; total];
        let mut offset = 0;
        if op == 0 {
            self.disk.read_at(sector * 512, &mut buf)?
        }
        for d in data {
            ensure!(d.write == (op == 0), "wrong DMA direction");
            let slice = &mut buf[offset..offset + d.len];
            if op == 0 {
                r.put(d.addr, slice)?
            } else {
                r.get(d.addr, slice)?
            }
            offset += d.len;
        }
        if op == 1 {
            self.disk.write_at(sector * 512, &buf)?;
            Ok(0)
        } else {
            Ok(total as u32)
        }
    }
}
