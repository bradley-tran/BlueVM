//! Synchronous virtio-blk requests for the read-write disk and read-only ISO.
use super::{
    machine::Ram,
    queue::{Desc, Q, Queue},
};
use anyhow::{Context, Result, bail, ensure};
use std::{
    fs::File,
    io::{Read, Seek, SeekFrom, Write},
};

const MAX_IO: usize = 4 << 20;
pub struct Block {
    pub file: File,
    pub capacity: u64,
    pub ro: bool,
}

#[cfg(test)]
#[path = "block_tests.rs"]
mod tests;

impl Block {
    pub fn new(file: File, ro: bool) -> Result<Self> {
        Ok(Self {
            capacity: file.metadata()?.len() / 512,
            file,
            ro,
        })
    }
    pub fn process(&mut self, r: &Ram, queue: &mut Queue) -> Result<()> {
        for _ in 0..Q {
            let Some(head) = queue.head(r)? else { break };
            let mut chain = queue.chain(r, head, MAX_IO)?;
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
            self.file.sync_data()?;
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
        self.file.seek(SeekFrom::Start(sector * 512))?;
        let mut buf = vec![0; total];
        let mut offset = 0;
        if op == 0 {
            self.file.read_exact(&mut buf)?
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
            self.file.write_all(&buf)?;
            Ok(0)
        } else {
            Ok(total as u32)
        }
    }
}
