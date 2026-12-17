//! Transitional virtio-blk PCI devices. One split ring, direct descriptors,
//! synchronous I/O, and legacy INTx. No indirect buffers or offloaded writes.
use super::machine::Ram;
use anyhow::{Context, Result, bail, ensure};
use std::{
    fs::File,
    io::{Read, Seek, SeekFrom, Write},
};

const Q: u16 = 128;
const PAGE: u64 = 4096;
const RO: u32 = 1 << 5;
const FLUSH: u32 = 1 << 9;
const MAX_IO: usize = 4 << 20;
pub struct Pci {
    address: u32,
    devices: Vec<Block>,
}
struct Block {
    file: File,
    capacity: u64,
    ro: bool,
    config: [u8; 256],
    probing: bool,
    pfn: u32,
    last: u16,
    selected: u16,
    status: u8,
    isr: u8,
    features: u32,
}
#[derive(Clone, Copy)]
struct Desc {
    addr: u64,
    len: usize,
    write: bool,
}

#[cfg(test)]
#[path = "block_tests.rs"]
mod tests;

impl Pci {
    pub fn new(disk: File, iso: Option<File>) -> Result<Self> {
        let mut devices = vec![Block::new(disk, false)?];
        if let Some(f) = iso {
            devices.push(Block::new(f, true)?)
        }
        Ok(Self {
            address: 0,
            devices,
        })
    }
    pub fn flush(&self) -> Result<()> {
        self.devices[0].file.sync_all()?;
        Ok(())
    }
    pub fn access(
        &mut self,
        ram: &Ram,
        port: u16,
        width: u8,
        write: Option<u32>,
    ) -> Result<(u32, Option<u8>)> {
        if port == 0xcf8 {
            if let Some(v) = write {
                self.address = v
            }
            return Ok((self.address, None));
        }
        if (0xcfc..=0xcff).contains(&port) {
            let offset = ((self.address & 252) + u32::from(port - 0xcfc)) as usize;
            let dev = (self.address >> 11 & 31) as usize;
            let data = if self.address & 0xffff0700 != 0x80000000 || offset + width as usize > 256 {
                u32::MAX
            } else if dev == 0 {
                let mut cfg = [0u8; 256];
                cfg[..4].copy_from_slice(&0x12378086u32.to_le_bytes());
                cfg[11] = 6;
                extract(&cfg, offset, width)
            } else if let Some(b) = self.devices.get_mut(dev - 1) {
                b.pci(offset, width, write)
            } else {
                u32::MAX
            };
            return Ok((data, None));
        }
        for b in &mut self.devices {
            let base = u16::from_le_bytes([b.config[16] & 0xc0, b.config[17]]);
            if base >= 0x1000 && port >= base && port - base < 64 {
                let ret = b.io(ram, port - base, width, write)?;
                return Ok((
                    ret,
                    if b.isr != 0 && write.is_some() {
                        Some(b.config[60])
                    } else {
                        None
                    },
                ));
            }
        }
        Ok((u32::MAX, None))
    }
}
fn extract(bytes: &[u8], off: usize, n: u8) -> u32 {
    let mut buf = [0; 4];
    buf[..n as usize].copy_from_slice(&bytes[off..off + n as usize]);
    u32::from_le_bytes(buf)
}
impl Block {
    fn new(file: File, ro: bool) -> Result<Self> {
        let mut c = [0; 256];
        c[..4].copy_from_slice(&0x10011af4u32.to_le_bytes());
        c[4] = 5;
        c[10] = 0;
        c[11] = 1;
        c[16] = 1;
        c[17] = if ro { 0x11 } else { 0x10 };
        c[44..48].copy_from_slice(&0x00021af4u32.to_le_bytes());
        c[60] = if ro { 11 } else { 10 };
        c[61] = 1;
        Ok(Self {
            capacity: file.metadata()?.len() / 512,
            file,
            ro,
            config: c,
            probing: false,
            pfn: 0,
            last: 0,
            selected: 0,
            status: 0,
            isr: 0,
            features: 0,
        })
    }
    fn pci(&mut self, off: usize, n: u8, val: Option<u32>) -> u32 {
        if let Some(v) = val {
            match off {
                4 => self.config[4] = v as u8,
                16 if n == 4 => {
                    self.probing = v & !3 == 0xffff_fffc;
                    if !self.probing {
                        self.config[16..20].copy_from_slice(&((v & 0xffc0) | 1).to_le_bytes());
                    }
                }
                60 if (3..16).contains(&v) => self.config[60] = v as u8,
                _ => (),
            }
        }
        if self.probing && off == 16 {
            return 0xffff_ffc1;
        }
        extract(&self.config, off, n)
    }
    fn io(&mut self, r: &Ram, port: u16, width: u8, val: Option<u32>) -> Result<u32> {
        if let Some(v) = val {
            match port {
                4 => self.features = v,
                8 if self.selected == 0 => {
                    self.pfn = v;
                    self.last = 0;
                }
                14 => self.selected = v as u16,
                16 if v == 0 && self.pfn != 0 => self.process(r)?,
                18 => {
                    self.status = v as u8;
                    if v == 0 {
                        self.pfn = 0;
                        self.isr = 0;
                        self.last = 0;
                        self.selected = 0;
                        self.features = 0;
                    }
                }
                _ => (),
            }
            return Ok(0);
        }
        Ok(match port {
            0 => {
                if self.ro {
                    RO
                } else {
                    FLUSH
                }
            }
            4 => self.features,
            8 => self.pfn,
            12 if self.selected == 0 => u32::from(Q),
            14 => u32::from(self.selected),
            18 => u32::from(self.status),
            19 => u32::from(std::mem::take(&mut self.isr)),
            20..=27 if port + u16::from(width) <= 28 => {
                extract(&self.capacity.to_le_bytes(), (port - 20) as usize, width)
            }
            _ => 0,
        })
    }
    fn process(&mut self, r: &Ram) -> Result<()> {
        let base = u64::from(self.pfn) * PAGE;
        let avail = base + 16 * u64::from(Q);
        let used = base + PAGE;
        let end = u16::from_le_bytes(r.read(avail + 2)?);
        ensure!(end.wrapping_sub(self.last) <= Q, "virtqueue overflow");
        while self.last != end {
            let slot = u64::from(self.last % Q);
            let head = u16::from_le_bytes(r.read(avail + 4 + slot * 2)?);
            let mut idx = head;
            let mut chain = vec![];
            let mut total = 0;
            loop {
                ensure!(
                    idx < Q && chain.len() < Q as usize,
                    "invalid descriptor chain"
                );
                let ptr = base + 16 * u64::from(idx);
                let flags = u16::from_le_bytes(r.read(ptr + 12)?);
                ensure!(flags & !3 == 0, "unsupported descriptor");
                let d = Desc {
                    addr: u64::from_le_bytes(r.read(ptr)?),
                    len: u32::from_le_bytes(r.read(ptr + 8)?) as usize,
                    write: flags & 2 != 0,
                };
                total += d.len;
                ensure!(total <= MAX_IO, "excessive virtio request");
                chain.push(d);
                if flags & 1 == 0 {
                    break;
                }
                idx = u16::from_le_bytes(r.read(ptr + 14)?);
            }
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
            let rec = used + 4 + slot * 8;
            r.put(rec, &u32::from(head).to_le_bytes())?;
            r.put(rec + 4, &(n + 1).to_le_bytes())?;
            self.last = self.last.wrapping_add(1);
            r.put(used + 2, &self.last.to_le_bytes())?;
            self.isr = 1;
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
