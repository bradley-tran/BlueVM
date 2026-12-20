//! Modern virtio-fs PCI device (`1af4:105a`). All PCI capabilities use port
//! I/O so device accesses follow the same CPU 0 serialization as the rest of
//! the bus. Offers `VIRTIO_F_VERSION_1` and `VIRTIO_RING_F_INDIRECT_DESC` with
//! no DAX shared-memory region.
use crate::{machine::Ram, pci::extract};
use anyhow::{Result, ensure};
use bluevm_core::SHARE_TAG;
use std::collections::HashMap;

pub const IRQ: u8 = 14;

const VERSION_1: u64 = 1 << 32;
const INDIRECT_DESC: u64 = 1 << 28;
const OFFERED: u64 = VERSION_1 | INDIRECT_DESC;

const FEATURES_OK: u8 = 8;
const DRIVER_OK: u8 = 4;
const NEEDS_RESET: u8 = 64;
const FAILED: u8 = 128;

const MAX_QUEUE: u16 = 128;
const MAX_INDIRECT: usize = 512;
const NUM_QUEUES: usize = 2;
const HIPRIOQ: usize = 0;
const REQUESTQ: usize = 1;
const MAX_PENDING: usize = 2 * MAX_QUEUE as usize;

const MAX_READ: usize = 2 << 20;
const MAX_WRITE: usize = 2 << 20;

const NOTIFY: usize = 56;
const ISR: usize = 64;
const DEVICE: usize = 68;
const DEVICE_LEN: usize = 40;
const PCI_CFG: usize = 0x84;

pub(crate) enum FsCmd {
    Request {
        generation: u64,
        seq: u64,
        data: Vec<u8>,
        max_reply: usize,
    },
    Reset,
}

pub(crate) struct FsDone {
    pub generation: u64,
    pub seq: u64,
    pub reply: Vec<u8>,
}

pub(crate) trait FsBackend: Send {
    fn send(&mut self, cmd: FsCmd);
    fn try_recv(&mut self) -> Option<FsDone>;
}

struct Chain {
    read: Vec<u8>,
    write: Vec<(u64, usize)>,
}

impl Chain {
    fn write_len(&self) -> usize {
        self.write.iter().map(|(_, n)| *n).sum()
    }
}

fn write_out(ram: &Ram, segs: &[(u64, usize)], data: &[u8]) -> Result<usize> {
    let mut written = 0;
    for &(addr, len) in segs {
        if written >= data.len() {
            break;
        }
        let n = len.min(data.len() - written);
        ram.put(addr, &data[written..written + n])?;
        written += n;
    }
    Ok(written)
}

#[derive(Clone, Copy)]
struct Ring {
    size: u16,
    enabled: bool,
    desc: u64,
    avail: u64,
    used: u64,
    last: u16,
}

impl Default for Ring {
    fn default() -> Self {
        Self {
            size: MAX_QUEUE,
            enabled: false,
            desc: 0,
            avail: 0,
            used: 0,
            last: 0,
        }
    }
}

impl Ring {
    fn enable(&mut self, ram: &Ram) -> Result<()> {
        ensure!(
            self.size.is_power_of_two() && (1..=MAX_QUEUE).contains(&self.size),
            "invalid virtio-fs queue size"
        );
        let n = usize::from(self.size);
        for (base, align, len) in [
            (self.desc, 16, 16 * n),
            (self.avail, 2, 6 + 2 * n),
            (self.used, 4, 6 + 8 * n),
        ] {
            ensure!(base.is_multiple_of(align), "misaligned virtio-fs ring");
            ram.check_range(base, len)?;
        }
        self.enabled = true;
        Ok(())
    }

    fn walk_table(
        ram: &Ram,
        table_base: u64,
        table_len: usize,
        start_index: u16,
        max_read: usize,
        max_write: usize,
    ) -> Result<Chain> {
        let mut index = start_index;
        let mut count = 0usize;
        let mut seen_write = false;
        let mut read = Vec::new();
        let mut write = Vec::new();
        let mut write_total = 0usize;
        loop {
            ensure!(
                usize::from(index) < table_len && count < table_len,
                "invalid virtio-fs descriptor chain"
            );
            count += 1;
            let d = table_base + 16 * u64::from(index);
            let addr = u64::from_le_bytes(ram.read(d)?);
            let len = u32::from_le_bytes(ram.read(d + 8)?) as usize;
            let flags = u16::from_le_bytes(ram.read(d + 12)?);
            ensure!(flags & !3 == 0, "unsupported virtio-fs descriptor flags");
            ram.check_range(addr, len)?;
            if flags & 2 != 0 {
                seen_write = true;
                write_total = write_total
                    .checked_add(len)
                    .filter(|&n| n <= max_write)
                    .ok_or_else(|| anyhow::anyhow!("oversized virtio-fs write chain"))?;
                write.push((addr, len));
            } else {
                ensure!(!seen_write, "readable descriptor after writable");
                let start = read.len();
                let end = start
                    .checked_add(len)
                    .filter(|&n| n <= max_read)
                    .ok_or_else(|| anyhow::anyhow!("oversized virtio-fs read chain"))?;
                read.resize(end, 0);
                ram.get(addr, &mut read[start..end])?;
            }
            if flags & 1 == 0 {
                return Ok(Chain { read, write });
            }
            index = u16::from_le_bytes(ram.read(d + 14)?);
        }
    }

    fn chain(
        &self,
        ram: &Ram,
        head: u16,
        allow_indirect: bool,
        max_read: usize,
        max_write: usize,
    ) -> Result<Chain> {
        ensure!(head < self.size, "bad virtio-fs descriptor head");
        let d = self.desc + 16 * u64::from(head);
        let addr = u64::from_le_bytes(ram.read(d)?);
        let len = u32::from_le_bytes(ram.read(d + 8)?) as usize;
        let flags = u16::from_le_bytes(ram.read(d + 12)?);
        if flags & 4 != 0 {
            ensure!(
                allow_indirect && flags == 4,
                "unsupported indirect descriptor flags"
            );
            ensure!(
                len >= 16 && len.is_multiple_of(16),
                "invalid indirect descriptor table length"
            );
            let table_len = len / 16;
            ensure!(
                table_len <= MAX_INDIRECT,
                "indirect descriptor table too large"
            );
            ram.check_range(addr, len)?;
            Self::walk_table(ram, addr, table_len, 0, max_read, max_write)
        } else {
            Self::walk_table(
                ram,
                self.desc,
                usize::from(self.size),
                head,
                max_read,
                max_write,
            )
        }
    }

    fn complete(&mut self, ram: &Ram, id: u16, written: u32) -> Result<()> {
        let slot = self.used + 4 + 8 * u64::from(self.last % self.size);
        ram.put(slot, &u32::from(id).to_le_bytes())?;
        ram.put(slot + 4, &written.to_le_bytes())?;
        self.last = self.last.wrapping_add(1);
        Ok(())
    }

    fn publish(&self, ram: &Ram) -> Result<bool> {
        ram.store_index(self.used + 2, self.last)?;
        Ok(u16::from_le_bytes(ram.read(self.avail)?) & 1 == 0)
    }
}

struct PendingReq {
    queue: usize,
    head: u16,
    write_segs: Vec<(u64, usize)>,
}

struct Transport {
    feature_select: u32,
    driver_select: u32,
    features: u64,
    status: u8,
    isr: u8,
    selected: u16,
    queues: [Ring; NUM_QUEUES],
    avail_cursor: [u16; NUM_QUEUES],
    generation: u64,
    next_seq: u64,
    pending: HashMap<u64, PendingReq>,
    backend: Box<dyn FsBackend>,
}

impl Transport {
    fn new(backend: Box<dyn FsBackend>) -> Self {
        Self {
            feature_select: 0,
            driver_select: 0,
            features: 0,
            status: 0,
            isr: 0,
            selected: 0,
            queues: [Ring::default(); NUM_QUEUES],
            avail_cursor: [0; NUM_QUEUES],
            generation: 0,
            next_seq: 0,
            pending: HashMap::new(),
            backend,
        }
    }

    fn reset(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.backend.send(FsCmd::Reset);
        self.feature_select = 0;
        self.driver_select = 0;
        self.features = 0;
        self.status = 0;
        self.isr = 0;
        self.selected = 0;
        self.queues = [Ring::default(); NUM_QUEUES];
        self.avail_cursor = [0; NUM_QUEUES];
        self.pending.clear();
    }

    fn enabled(&self) -> bool {
        self.status & (DRIVER_OK | FEATURES_OK | NEEDS_RESET | FAILED) == DRIVER_OK | FEATURES_OK
            && self.queues.iter().all(|q| q.enabled)
    }

    fn device_config(&self) -> [u8; DEVICE_LEN] {
        let mut cfg = [0u8; DEVICE_LEN];
        let tag = SHARE_TAG.as_bytes();
        let len = tag.len().min(36);
        cfg[..len].copy_from_slice(&tag[..len]);
        cfg[36..40].copy_from_slice(&1u32.to_le_bytes()); // num_request_queues
        cfg
    }

    fn handle_queue(&mut self, ram: &Ram, idx: usize) -> Result<()> {
        let q = self.queues[idx];
        let avail_idx = ram.load_index(q.avail + 2)?;
        let pending_in_ring = avail_idx.wrapping_sub(q.last);
        ensure!(pending_in_ring <= q.size, "virtio-fs queue overflow");
        let cursor = self.avail_cursor[idx];
        let new_count = avail_idx.wrapping_sub(cursor);
        ensure!(new_count <= pending_in_ring, "virtio-fs queue overflow");
        if new_count == 0 {
            return Ok(());
        }
        ensure!(
            self.pending.len().saturating_add(usize::from(new_count)) <= MAX_PENDING,
            "virtio-fs pending request limit exceeded"
        );
        let allow_indirect = self.features & INDIRECT_DESC != 0;
        let size = u64::from(q.size);
        let mut batch = Vec::with_capacity(usize::from(new_count));
        for i in 0..new_count {
            let slot = u64::from(cursor.wrapping_add(i)) % size;
            let head = u16::from_le_bytes(ram.read(q.avail + 4 + 2 * slot)?);
            let chain = q.chain(ram, head, allow_indirect, MAX_READ, MAX_WRITE)?;
            batch.push((head, chain));
        }
        self.avail_cursor[idx] = avail_idx;
        for (head, chain) in batch {
            let seq = self.next_seq;
            self.next_seq = self.next_seq.wrapping_add(1);
            let max_reply = chain.write_len();
            self.pending.insert(
                seq,
                PendingReq {
                    queue: idx,
                    head,
                    write_segs: chain.write,
                },
            );
            self.backend.send(FsCmd::Request {
                generation: self.generation,
                seq,
                data: chain.read,
                max_reply,
            });
        }
        Ok(())
    }

    fn poll_completions(&mut self, ram: &Ram) -> Result<()> {
        if !self.enabled() {
            while self.backend.try_recv().is_some() {}
            return Ok(());
        }
        let mut touched = [false; NUM_QUEUES];
        while let Some(done) = self.backend.try_recv() {
            if done.generation != self.generation {
                continue;
            }
            let Some(pending) = self.pending.remove(&done.seq) else {
                continue;
            };
            let max_len: usize = pending.write_segs.iter().map(|(_, n)| *n).sum();
            ensure!(
                done.reply.len() <= max_len,
                "virtio-fs reply exceeds guest buffer"
            );
            let written = if done.reply.is_empty() {
                0
            } else {
                write_out(ram, &pending.write_segs, &done.reply)? as u32
            };
            self.queues[pending.queue].complete(ram, pending.head, written)?;
            touched[pending.queue] = true;
        }
        let mut notify = false;
        for (idx, changed) in touched.into_iter().enumerate() {
            if changed && self.queues[idx].publish(ram)? {
                notify = true;
            }
        }
        if notify {
            self.isr |= 1;
        }
        Ok(())
    }

    fn process(&mut self, ram: &Ram, index: usize) -> Result<()> {
        if !self.enabled() || index >= NUM_QUEUES {
            return Ok(());
        }
        match index {
            HIPRIOQ | REQUESTQ => self.handle_queue(ram, index),
            _ => Ok(()),
        }
    }

    fn access(&mut self, ram: &Ram, off: usize, width: u8, write: Option<u32>) -> Result<u32> {
        if off >= DEVICE {
            return Ok(extract(&self.device_config(), off - DEVICE, width));
        }
        if let Some(v) = write {
            match (off, width) {
                (0, 4) => self.feature_select = v,
                (8, 4) => self.driver_select = v,
                (12, 4) if self.driver_select < 2 && self.status & FEATURES_OK == 0 => {
                    let shift = 32 * self.driver_select;
                    self.features =
                        (self.features & !(0xffff_ffffu64 << shift)) | (u64::from(v) << shift);
                }
                (20, 1) if v == 0 => self.reset(),
                (20, 1) => {
                    self.status = v as u8 | (self.status & NEEDS_RESET);
                    if self.features & !OFFERED != 0 || self.features & VERSION_1 == 0 {
                        self.status &= !(FEATURES_OK | DRIVER_OK);
                    }
                }
                (22, 2) => self.selected = v as u16,
                (NOTIFY..ISR, 2) => self.process(ram, v as usize)?,
                _ => {
                    if let Some(q) = self.queues.get_mut(usize::from(self.selected))
                        && !q.enabled
                    {
                        match (off, width) {
                            (24, 2) => q.size = v as u16,
                            (28, 2) if v == 1 => {
                                let idx = usize::from(self.selected);
                                q.enable(ram)?;
                                self.avail_cursor[idx] = q.last;
                            }
                            (32 | 36 | 40 | 44 | 48 | 52, 4) => {
                                let addr = match off {
                                    32 | 36 => &mut q.desc,
                                    40 | 44 => &mut q.avail,
                                    _ => &mut q.used,
                                };
                                let shift = 8 * (off % 8);
                                *addr =
                                    (*addr & !(0xffff_ffffu64 << shift)) | (u64::from(v) << shift);
                            }
                            _ => (),
                        }
                    }
                }
            }
            return Ok(0);
        }
        let q = self.queues.get(usize::from(self.selected));
        Ok(match off {
            0 => self.feature_select,
            4 => match self.feature_select {
                0 => INDIRECT_DESC as u32,
                1 => 1,
                _ => 0,
            },
            8 => self.driver_select,
            12 if self.driver_select < 2 => (self.features >> (32 * self.driver_select)) as u32,
            16 | 26 => 0xffff, // no MSI-X
            18 => NUM_QUEUES as u32,
            20 => self.status.into(),
            22 => self.selected.into(),
            24 => q.map_or(0, |q| q.size.into()),
            28 => q.map_or(0, |q| q.enabled.into()),
            30 => self.selected.into(),
            32 | 36 | 40 | 44 | 48 | 52 => q.map_or(0, |q| {
                let addr = match off {
                    32 | 36 => q.desc,
                    40 | 44 => q.avail,
                    _ => q.used,
                };
                (addr >> (8 * (off % 8))) as u32
            }),
            ISR => std::mem::take(&mut self.isr).into(),
            _ => 0,
        })
    }
}

pub struct Fs {
    config: [u8; 256],
    probing: bool,
    state: Transport,
}

impl Fs {
    pub(crate) fn new(backend: Box<dyn FsBackend>) -> Self {
        let mut c = [0u8; 256];
        c[..4].copy_from_slice(&0x105a_1af4u32.to_le_bytes());
        c[4] = 5; // I/O space + bus master
        c[6] = 0x10; // capabilities list
        c[8] = 1; // revision
        c[10] = 0x80; // mass storage, other
        c[11] = 1;
        c[16..20].copy_from_slice(&0x1501u32.to_le_bytes());
        c[44..48].copy_from_slice(&0x001a_1af4u32.to_le_bytes());
        c[52] = 0x40;
        c[60] = IRQ;
        c[61] = 1;
        for (pos, next, kind, offset, len) in [
            (0x40, 0x50, 1, 0, 56),
            (0x50, 0x64, 2, NOTIFY, 4),
            (0x64, 0x74, 3, ISR, 1),
            (0x74, PCI_CFG as u8, 4, DEVICE, DEVICE_LEN as u8),
            (PCI_CFG, 0, 5, 0, 0),
        ] {
            let size = if kind == 2 || kind == 5 { 20 } else { 16 };
            c[pos..pos + 4].copy_from_slice(&[9, next, size, kind]);
            c[pos + 8] = offset as u8;
            c[pos + 12] = len;
        }
        c[0x60] = 2; // queue_notify_off multiplier
        Self {
            config: c,
            probing: false,
            state: Transport::new(backend),
        }
    }

    pub fn offset(&self, port: u16) -> Option<usize> {
        (self.config[4] & 1 != 0 && self.config[17] >= 0x10 && (port >> 8) as u8 == self.config[17])
            .then_some(usize::from(port & 255))
    }

    pub fn pci(
        &mut self,
        ram: &Ram,
        off: usize,
        width: u8,
        write: Option<u32>,
    ) -> (u32, Option<u8>) {
        if off >= PCI_CFG + 16 && off + width as usize <= PCI_CFG + 20 {
            let bar = self.config[PCI_CFG + 4];
            let offset = extract(&self.config, PCI_CFG + 8, 4) as usize;
            let len = extract(&self.config, PCI_CFG + 12, 4) as usize;
            if bar != 0
                || !matches!(len, 1 | 2 | 4)
                || !offset.is_multiple_of(len)
                || offset + len > DEVICE + DEVICE_LEN
            {
                return (u32::MAX, None);
            }
            if let Some(v) = write {
                self.config[off..off + width as usize]
                    .copy_from_slice(&v.to_le_bytes()[..width as usize]);
            }
            let data = write.map(|_| extract(&self.config, PCI_CFG + 16, len as u8));
            let (value, irq) = self.io(ram, offset, len as u8, data);
            if write.is_none() {
                self.config[PCI_CFG + 16..PCI_CFG + 20].copy_from_slice(&value.to_le_bytes());
            }
            return (extract(&self.config, off, width), irq);
        }
        if let Some(v) = write {
            match off {
                4 => self.config[4] = v as u8 & 5,
                16 if width == 4 => {
                    self.probing = v & !3 == 0xffff_fffc;
                    if !self.probing {
                        self.config[17] = (v >> 8) as u8;
                    }
                }
                _ if (off == PCI_CFG + 4 && width == 1)
                    || (off >= PCI_CFG + 8 && off + width as usize <= PCI_CFG + 16) =>
                {
                    self.config[off..off + width as usize]
                        .copy_from_slice(&v.to_le_bytes()[..width as usize]);
                }
                _ => (),
            }
        }
        if off == 16 && self.probing {
            return (0xffff_ff01, None);
        }
        (extract(&self.config, off, width), None)
    }

    fn finish(&mut self, old: u8, result: Result<u32>) -> (u32, Option<u8>) {
        let value = result.unwrap_or_else(|error| {
            tracing::warn!(%error, "disabling invalid virtio-fs queue");
            self.state.status |= NEEDS_RESET;
            self.state.isr |= 2;
            self.state.pending.clear();
            0
        });
        (value, (old == 0 && self.state.isr != 0).then_some(IRQ))
    }

    pub fn poll(&mut self, ram: &Ram) -> Option<u8> {
        let old = self.state.isr;
        let result = self.state.poll_completions(ram).map(|_| 0);
        self.finish(old, result).1
    }

    pub fn io(
        &mut self,
        ram: &Ram,
        off: usize,
        width: u8,
        write: Option<u32>,
    ) -> (u32, Option<u8>) {
        let old = self.state.isr;
        let result = self.state.access(ram, off, width, write);
        self.finish(old, result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{pci::Pci, share::ShareSession};
    use anyhow::Context;
    use bluevm_core::{AudioMode, Network, Resolution, SharedFolder, Uuid, Vm};
    use fuse::protocol::*;
    use std::{
        collections::VecDeque,
        fs,
        sync::{Arc, Mutex},
        time::{Duration, Instant},
    };

    const Q_SIZE: u16 = 8;

    fn q_base(idx: usize) -> u64 {
        0x10000 + idx as u64 * 0x4000
    }

    fn configure_device(fs: &mut Fs, ram: &Ram, features: u64) {
        fs.io(ram, 20, 1, Some(0)); // reset
        fs.io(ram, 8, 4, Some(0));
        fs.io(ram, 12, 4, Some(features as u32));
        fs.io(ram, 8, 4, Some(1));
        fs.io(ram, 12, 4, Some((features >> 32) as u32));
        fs.io(ram, 20, 1, Some(u32::from(FEATURES_OK)));
        assert_ne!(fs.io(ram, 20, 1, None).0 as u8 & FEATURES_OK, 0);
        for idx in 0..NUM_QUEUES {
            let base = q_base(idx);
            fs.io(ram, 22, 2, Some(idx as u32));
            fs.io(ram, 24, 2, Some(u32::from(Q_SIZE)));
            fs.io(ram, 32, 4, Some(base as u32));
            fs.io(ram, 36, 4, Some(0));
            fs.io(ram, 40, 4, Some((base + 0x1000) as u32));
            fs.io(ram, 44, 4, Some(0));
            fs.io(ram, 48, 4, Some((base + 0x2000) as u32));
            fs.io(ram, 52, 4, Some(0));
            fs.io(ram, 28, 2, Some(1));
        }
        fs.io(ram, 20, 1, Some(u32::from(FEATURES_OK | DRIVER_OK)));
        assert_eq!(fs.io(ram, 20, 1, None).0 as u8, FEATURES_OK | DRIVER_OK);
    }

    fn put_desc(ram: &Ram, base: u64, slot: u16, addr: u64, len: u32, flags: u16, next: u16) {
        let d = base + 16 * u64::from(slot);
        ram.put(d, &addr.to_le_bytes()).unwrap();
        ram.put(d + 8, &len.to_le_bytes()).unwrap();
        ram.put(d + 12, &flags.to_le_bytes()).unwrap();
        ram.put(d + 14, &next.to_le_bytes()).unwrap();
    }

    fn roundtrip(
        fs: &mut Fs,
        ram: &Ram,
        queue: usize,
        req: &[u8],
        resp_cap: usize,
        indirect: bool,
    ) -> (Vec<u8>, u32) {
        let base = q_base(queue);
        let avail_idx = ram.load_index(base + 0x1000 + 2).unwrap();
        let req_addr = 0x10_0000u64 + u64::from(avail_idx % Q_SIZE) * 0x10_000;
        let resp_addr = req_addr + 0x8000;
        ram.put(req_addr, req).unwrap();
        if resp_cap > 0 {
            ram.put(resp_addr, &vec![0u8; resp_cap]).unwrap();
        }
        if indirect {
            let tbl = req_addr + 0x7000;
            if resp_cap > 0 {
                put_desc(ram, tbl, 0, req_addr, req.len() as u32, 1, 1);
                put_desc(ram, tbl, 1, resp_addr, resp_cap as u32, 2, 0);
                put_desc(ram, base, avail_idx % Q_SIZE, tbl, 32, 4, 0);
            } else {
                put_desc(ram, tbl, 0, req_addr, req.len() as u32, 0, 0);
                put_desc(ram, base, avail_idx % Q_SIZE, tbl, 16, 4, 0);
            }
        } else if resp_cap > 0 {
            let d0 = (avail_idx * 2) % Q_SIZE;
            let d1 = (d0 + 1) % Q_SIZE;
            put_desc(ram, base, d0, req_addr, req.len() as u32, 1, d1);
            put_desc(ram, base, d1, resp_addr, resp_cap as u32, 2, 0);
            ram.put(
                base + 0x1000 + 4 + 2 * u64::from(avail_idx % Q_SIZE),
                &d0.to_le_bytes(),
            )
            .unwrap();
        } else {
            let d0 = (avail_idx * 2) % Q_SIZE;
            put_desc(ram, base, d0, req_addr, req.len() as u32, 0, 0);
            ram.put(
                base + 0x1000 + 4 + 2 * u64::from(avail_idx % Q_SIZE),
                &d0.to_le_bytes(),
            )
            .unwrap();
        }
        if indirect {
            ram.put(
                base + 0x1000 + 4 + 2 * u64::from(avail_idx % Q_SIZE),
                &(avail_idx % Q_SIZE).to_le_bytes(),
            )
            .unwrap();
        }
        ram.store_index(base + 0x1000 + 2, avail_idx.wrapping_add(1))
            .unwrap();
        let (_, irq) = fs.io(ram, NOTIFY, 2, Some(queue as u32));
        assert!(irq.is_none());

        let deadline = Instant::now() + Duration::from_secs(5);
        while ram.load_index(base + 0x2000 + 2).unwrap() == avail_idx {
            let _ = fs.poll(ram);
            if Instant::now() >= deadline {
                panic!("timed out waiting for virtio-fs completion");
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        let used_slot = base + 0x2000 + 4 + 8 * u64::from(avail_idx % Q_SIZE);
        let written = u32::from_le_bytes(ram.read(used_slot + 4).unwrap());
        let mut out = vec![0u8; written as usize];
        if written > 0 {
            ram.get(resp_addr, &mut out).unwrap();
        }
        (out, written)
    }

    fn fuse_req(opcode: u32, unique: u64, nodeid: u64, payload: &[u8]) -> Vec<u8> {
        let len = 40 + payload.len();
        let mut buf = Vec::with_capacity(len);
        buf.extend_from_slice(&(len as u32).to_le_bytes());
        buf.extend_from_slice(&opcode.to_le_bytes());
        buf.extend_from_slice(&unique.to_le_bytes());
        buf.extend_from_slice(&nodeid.to_le_bytes());
        buf.extend_from_slice(&1000u32.to_le_bytes()); // uid
        buf.extend_from_slice(&1000u32.to_le_bytes()); // gid
        buf.extend_from_slice(&123u32.to_le_bytes()); // pid
        buf.extend_from_slice(&0u32.to_le_bytes()); // padding
        buf.extend_from_slice(payload);
        buf
    }

    fn fuse_error(resp: &[u8]) -> i32 {
        i32::from_le_bytes(resp[4..8].try_into().unwrap())
    }

    fn fuse_init_msg(unique: u64) -> Vec<u8> {
        let mut p = Vec::new();
        p.extend_from_slice(&7u32.to_le_bytes());
        p.extend_from_slice(&38u32.to_le_bytes());
        p.extend_from_slice(&131072u32.to_le_bytes());
        p.extend_from_slice(
            &(FUSE_DO_READDIRPLUS | FUSE_READDIRPLUS_AUTO | FUSE_INIT_EXT).to_le_bytes(),
        );
        p.extend_from_slice(&FUSE_DIRECT_IO_ALLOW_MMAP_FLAG2.to_le_bytes());
        p.extend_from_slice(&[0u8; 44]);
        fuse_req(FUSE_INIT, unique, 0, &p)
    }

    fn make_vm(shares: Vec<SharedFolder>) -> Vm {
        Vm {
            version: 1,
            id: Uuid::new_v4(),
            name: "FsTest".into(),
            cpus: 2,
            memory_mib: 2048,
            display: bluevm_core::DisplayMode::Framebuffer,
            resolution: Resolution::Hd,
            audio: AudioMode::Off,
            clipboard: bluevm_core::ClipboardMode::Off,
            disk_gib: 16,
            installer_id: Default::default(),
            iso: "unused.iso".into(),
            installed: true,
            storage: None,
            network: Network::offline(),
            shares,
        }
    }

    #[derive(Default)]
    struct MockState {
        cmds: Vec<FsCmd>,
        done: VecDeque<FsDone>,
    }

    struct MockBackend(Arc<Mutex<MockState>>);

    impl FsBackend for MockBackend {
        fn send(&mut self, cmd: FsCmd) {
            self.0.lock().unwrap().cmds.push(cmd);
        }

        fn try_recv(&mut self) -> Option<FsDone> {
            self.0.lock().unwrap().done.pop_front()
        }
    }

    #[test]
    fn pci_config_elcr_and_feature_negotiation() -> Result<()> {
        let ram = Ram::new(8 << 20)?;
        let mock_state = Arc::new(Mutex::new(MockState::default()));
        let mut fs = Fs::new(Box::new(MockBackend(mock_state.clone())));
        assert_eq!(fs.pci(&ram, 0, 4, None).0, 0x105a_1af4);
        assert_eq!(fs.pci(&ram, 16, 4, Some(0xffff_ffff)).0, 0xffff_ff01);
        assert_eq!(fs.pci(&ram, 16, 4, None).0, 0xffff_ff01);
        assert_eq!(fs.pci(&ram, 16, 4, Some(0x1601)).0, 0x1601);
        assert_eq!(fs.offset(0x1614), Some(20));
        assert_eq!(fs.offset(0x1514), None);

        // Device config exposes tag "bluevm" and 1 request queue.
        let mut tag = [0u8; 36];
        for (i, b) in tag.iter_mut().enumerate() {
            *b = fs.io(&ram, DEVICE + i, 1, None).0 as u8;
        }
        assert_eq!(&tag[..6], SHARE_TAG.as_bytes());
        assert_eq!(&tag[6..], &[0u8; 30]);
        assert_eq!(fs.io(&ram, DEVICE + 36, 4, None).0, 1);

        // Features: VERSION_1 required, INDIRECT_DESC optional, unknown rejected.
        fs.io(&ram, 0, 4, Some(0));
        assert_eq!(fs.io(&ram, 4, 4, None).0, INDIRECT_DESC as u32);
        fs.io(&ram, 0, 4, Some(1));
        assert_eq!(fs.io(&ram, 4, 4, None).0, 1);
        fs.io(&ram, 8, 4, Some(0));
        fs.io(&ram, 12, 4, Some(1)); // unsupported feature bit
        fs.io(&ram, 20, 1, Some(u32::from(FEATURES_OK)));
        assert_eq!(fs.io(&ram, 20, 1, None).0 as u8 & FEATURES_OK, 0);

        // Valid feature set works.
        configure_device(&mut fs, &ram, OFFERED);

        // Verify PCI slot 6 and ELCR high bit 14.
        let file = tempfile::tempfile()?;
        let mut no_fs = Pci::new(
            bluevm_core::Disk::raw(file.try_clone()?)?,
            None,
            None,
            None,
            None,
            None,
            None,
        )?;
        assert_eq!(no_fs.elcr_high(), 0x0e);
        no_fs.access(&ram, 0xcf8, 4, Some(0x8000_0000 | (6 << 11)))?;
        assert_eq!(no_fs.access(&ram, 0xcfc, 4, None)?.0, u32::MAX);

        let mut with_fs = Pci::new(
            bluevm_core::Disk::raw(file)?,
            None,
            None,
            None,
            Some(fs),
            None,
            None,
        )?;
        assert_eq!(with_fs.elcr_high(), 0x0e | (1 << (IRQ - 8)));
        with_fs.access(&ram, 0xcf8, 4, Some(0x8000_0000 | (6 << 11)))?;
        assert_eq!(with_fs.access(&ram, 0xcfc, 4, None)?.0, 0x105a_1af4);
        Ok(())
    }

    #[test]
    fn malformed_chain_sets_needs_reset_and_stale_completions_are_dropped() -> Result<()> {
        let ram = Ram::new(8 << 20)?;
        let mock_state = Arc::new(Mutex::new(MockState::default()));
        let mut fs = Fs::new(Box::new(MockBackend(mock_state.clone())));
        configure_device(&mut fs, &ram, OFFERED);

        // Push stale completion from generation 0 after a reset.
        let base = q_base(REQUESTQ);
        put_desc(&ram, base, 0, 0x20_0000, 16, 0, 0);
        ram.put(base + 0x1000 + 4, &0u16.to_le_bytes())?;
        ram.store_index(base + 0x1000 + 2, 1)?;
        fs.io(&ram, NOTIFY, 2, Some(REQUESTQ as u32));
        fs.io(&ram, 20, 1, Some(0)); // reset -> generation 1
        configure_device(&mut fs, &ram, OFFERED);
        mock_state.lock().unwrap().done.push_back(FsDone {
            generation: 0,
            seq: 0,
            reply: vec![1, 2, 3, 4],
        });
        assert!(fs.poll(&ram).is_none());
        assert_eq!(ram.load_index(base + 0x2000 + 2)?, 0);

        // Nested indirect flag triggers NEEDS_RESET and config-change ISR bit 1.
        put_desc(&ram, base, 0, 0x21_0000, 16, 4, 0);
        put_desc(&ram, 0x21_0000, 0, 0x22_0000, 16, 4, 0);
        ram.put(base + 0x1000 + 4, &0u16.to_le_bytes())?;
        ram.store_index(base + 0x1000 + 2, 1)?;
        let (_, irq) = fs.io(&ram, NOTIFY, 2, Some(REQUESTQ as u32));
        assert_eq!(irq, Some(IRQ));
        assert_ne!(fs.io(&ram, 20, 1, None).0 as u8 & NEEDS_RESET, 0);
        assert_eq!(fs.io(&ram, ISR, 1, None).0, 2);
        Ok(())
    }

    #[test]
    fn end_to_end_fuse_ro_rw_exdev_traversal_and_reset() -> Result<()> {
        let ro_dir = tempfile::tempdir()?;
        let rw_dir = tempfile::tempdir()?;
        fs::write(ro_dir.path().join("hello.txt"), b"from-windows")?;
        let vm = make_vm(vec![
            SharedFolder {
                name: "ro".into(),
                path: ro_dir.path().to_path_buf(),
                read_only: true,
            },
            SharedFolder {
                name: "rw".into(),
                path: rw_dir.path().to_path_buf(),
                read_only: false,
            },
        ]);
        let session = ShareSession::new(&vm)?;
        let mut fs_dev = session
            .device(Arc::new(|| {}))?
            .context("expected Fs device")?;
        let ram = Ram::new(8 << 20)?;
        configure_device(&mut fs_dev, &ram, OFFERED);

        // FUSE_INIT negotiates FUSE_DIRECT_IO_ALLOW_MMAP_FLAG2 & READDIRPLUS.
        let (init_resp, _) = roundtrip(&mut fs_dev, &ram, REQUESTQ, &fuse_init_msg(1), 256, false);
        assert_eq!(fuse_error(&init_resp), 0);
        let init_flags = u32::from_le_bytes(init_resp[28..32].try_into().unwrap());
        let init_flags2 = u32::from_le_bytes(init_resp[48..52].try_into().unwrap());
        assert_ne!(init_flags & FUSE_DO_READDIRPLUS, 0);
        assert_ne!(init_flags2 & FUSE_DIRECT_IO_ALLOW_MMAP_FLAG2, 0);

        // Synthetic root READDIR lists ".", "..", "ro", "rw".
        let mut open_in = [0u8; 8];
        open_in[..4].copy_from_slice(&(lx::O_RDONLY as u32).to_le_bytes());
        let (od, _) = roundtrip(
            &mut fs_dev,
            &ram,
            REQUESTQ,
            &fuse_req(FUSE_OPENDIR, 2, 1, &open_in),
            64,
            false,
        );
        assert_eq!(fuse_error(&od), 0);
        let root_fh = u64::from_le_bytes(od[16..24].try_into().unwrap());
        let mut rd = [0u8; 40];
        rd[..8].copy_from_slice(&root_fh.to_le_bytes());
        rd[16..20].copy_from_slice(&4096u32.to_le_bytes());
        let (entries, _) = roundtrip(
            &mut fs_dev,
            &ram,
            REQUESTQ,
            &fuse_req(FUSE_READDIR, 3, 1, &rd),
            4096,
            false,
        );
        assert_eq!(fuse_error(&entries), 0);
        let listing = String::from_utf8_lossy(&entries[16..]);
        assert!(listing.contains("ro") && listing.contains("rw"));

        // LOOKUP "ro" and "rw".
        let (ro_entry, _) = roundtrip(
            &mut fs_dev,
            &ram,
            REQUESTQ,
            &fuse_req(FUSE_LOOKUP, 4, 1, b"ro\0"),
            256,
            false,
        );
        assert_eq!(fuse_error(&ro_entry), 0);
        let ro_node = u64::from_le_bytes(ro_entry[16..24].try_into().unwrap());
        let (rw_entry, _) = roundtrip(
            &mut fs_dev,
            &ram,
            REQUESTQ,
            &fuse_req(FUSE_LOOKUP, 5, 1, b"rw\0"),
            256,
            false,
        );
        assert_eq!(fuse_error(&rw_entry), 0);
        let rw_node = u64::from_le_bytes(rw_entry[16..24].try_into().unwrap());

        // Path traversal rejected.
        let (trav1, _) = roundtrip(
            &mut fs_dev,
            &ram,
            REQUESTQ,
            &fuse_req(FUSE_LOOKUP, 6, ro_node, b"..\0"),
            256,
            false,
        );
        assert_eq!(fuse_error(&trav1), -lx::EINVAL);
        let (trav2, _) = roundtrip(
            &mut fs_dev,
            &ram,
            REQUESTQ,
            &fuse_req(FUSE_LOOKUP, 7, ro_node, b"a/b\0"),
            256,
            false,
        );
        assert_eq!(fuse_error(&trav2), -lx::EINVAL);

        // Read-only share: READ works, all mutations return -EROFS.
        let (h_entry, _) = roundtrip(
            &mut fs_dev,
            &ram,
            REQUESTQ,
            &fuse_req(FUSE_LOOKUP, 8, ro_node, b"hello.txt\0"),
            256,
            false,
        );
        assert_eq!(fuse_error(&h_entry), 0);
        let h_node = u64::from_le_bytes(h_entry[16..24].try_into().unwrap());
        let (open_ro, _) = roundtrip(
            &mut fs_dev,
            &ram,
            REQUESTQ,
            &fuse_req(FUSE_OPEN, 9, h_node, &open_in),
            64,
            false,
        );
        assert_eq!(fuse_error(&open_ro), 0);
        let h_fh = u64::from_le_bytes(open_ro[16..24].try_into().unwrap());
        let mut read_in = [0u8; 40];
        read_in[..8].copy_from_slice(&h_fh.to_le_bytes());
        read_in[16..20].copy_from_slice(&64u32.to_le_bytes());
        let (read_out, _) = roundtrip(
            &mut fs_dev,
            &ram,
            REQUESTQ,
            &fuse_req(FUSE_READ, 10, h_node, &read_in),
            256,
            true,
        );
        assert_eq!(fuse_error(&read_out), 0);
        assert_eq!(&read_out[16..], b"from-windows");

        let mut open_w = [0u8; 8];
        open_w[..4].copy_from_slice(&(lx::O_WRONLY as u32).to_le_bytes());
        let (w_err, _) = roundtrip(
            &mut fs_dev,
            &ram,
            REQUESTQ,
            &fuse_req(FUSE_OPEN, 11, h_node, &open_w),
            64,
            false,
        );
        assert_eq!(fuse_error(&w_err), -lx::EROFS);

        let mut create_p = Vec::new();
        create_p.extend_from_slice(&(lx::O_RDWR as u32).to_le_bytes());
        create_p.extend_from_slice(&(lx::S_IFREG | 0o644).to_le_bytes());
        create_p.extend_from_slice(&0u32.to_le_bytes());
        create_p.extend_from_slice(&0u32.to_le_bytes());
        create_p.extend_from_slice(b"nope.txt\0");
        assert_eq!(
            fuse_error(
                &roundtrip(
                    &mut fs_dev,
                    &ram,
                    REQUESTQ,
                    &fuse_req(FUSE_CREATE, 12, ro_node, &create_p),
                    256,
                    false
                )
                .0
            ),
            -lx::EROFS
        );
        assert!(!ro_dir.path().join("nope.txt").exists());

        let mut mkdir_p = Vec::new();
        mkdir_p.extend_from_slice(&0o755u32.to_le_bytes());
        mkdir_p.extend_from_slice(&0u32.to_le_bytes());
        mkdir_p.extend_from_slice(b"sub\0");
        assert_eq!(
            fuse_error(
                &roundtrip(
                    &mut fs_dev,
                    &ram,
                    REQUESTQ,
                    &fuse_req(FUSE_MKDIR, 13, ro_node, &mkdir_p),
                    256,
                    false
                )
                .0
            ),
            -lx::EROFS
        );
        assert_eq!(
            fuse_error(
                &roundtrip(
                    &mut fs_dev,
                    &ram,
                    REQUESTQ,
                    &fuse_req(FUSE_UNLINK, 14, ro_node, b"hello.txt\0"),
                    64,
                    false
                )
                .0
            ),
            -lx::EROFS
        );
        let mut trunc_p = [0u8; 88];
        trunc_p[..4].copy_from_slice(&FATTR_SIZE.to_le_bytes());
        assert_eq!(
            fuse_error(
                &roundtrip(
                    &mut fs_dev,
                    &ram,
                    REQUESTQ,
                    &fuse_req(FUSE_SETATTR, 15, h_node, &trunc_p),
                    256,
                    false
                )
                .0
            ),
            -lx::EROFS
        );

        // Cross-share rename fails with -EXDEV.
        let mut ren_p = Vec::new();
        ren_p.extend_from_slice(&rw_node.to_le_bytes());
        ren_p.extend_from_slice(b"hello.txt\0moved.txt\0");
        assert_eq!(
            fuse_error(
                &roundtrip(
                    &mut fs_dev,
                    &ram,
                    REQUESTQ,
                    &fuse_req(FUSE_RENAME, 16, ro_node, &ren_p),
                    64,
                    false
                )
                .0
            ),
            -lx::EXDEV
        );

        // Read-write share: CREATE -> WRITE (indirect) -> READ -> TRUNCATE -> RENAME -> UNLINK -> MKDIR -> RMDIR.
        let mut rw_create = Vec::new();
        rw_create.extend_from_slice(&(lx::O_RDWR as u32).to_le_bytes());
        rw_create.extend_from_slice(&(lx::S_IFREG | 0o644).to_le_bytes());
        rw_create.extend_from_slice(&0u32.to_le_bytes());
        rw_create.extend_from_slice(&0u32.to_le_bytes());
        rw_create.extend_from_slice(b"test.txt\0");
        let (cr, _) = roundtrip(
            &mut fs_dev,
            &ram,
            REQUESTQ,
            &fuse_req(FUSE_CREATE, 17, rw_node, &rw_create),
            256,
            false,
        );
        assert_eq!(fuse_error(&cr), 0);
        let rw_file_node = u64::from_le_bytes(cr[16..24].try_into().unwrap());
        let rw_fh = u64::from_le_bytes(cr[144..152].try_into().unwrap());

        let payload = b"hello-indirect-virtiofs!";
        let mut wr = Vec::new();
        wr.extend_from_slice(&rw_fh.to_le_bytes());
        wr.extend_from_slice(&0u64.to_le_bytes());
        wr.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        wr.extend_from_slice(&0u32.to_le_bytes());
        wr.extend_from_slice(&0u64.to_le_bytes());
        wr.extend_from_slice(&0u32.to_le_bytes());
        wr.extend_from_slice(&0u32.to_le_bytes());
        wr.extend_from_slice(payload);
        let (wr_out, _) = roundtrip(
            &mut fs_dev,
            &ram,
            REQUESTQ,
            &fuse_req(FUSE_WRITE, 18, rw_file_node, &wr),
            64,
            true,
        );
        assert_eq!(fuse_error(&wr_out), 0);
        assert_eq!(fs::read(rw_dir.path().join("test.txt"))?, payload);

        let mut trunc5 = [0u8; 88];
        trunc5[..4].copy_from_slice(&FATTR_SIZE.to_le_bytes());
        trunc5[16..24].copy_from_slice(&5u64.to_le_bytes());
        assert_eq!(
            fuse_error(
                &roundtrip(
                    &mut fs_dev,
                    &ram,
                    REQUESTQ,
                    &fuse_req(FUSE_SETATTR, 19, rw_file_node, &trunc5),
                    256,
                    false
                )
                .0
            ),
            0
        );
        assert_eq!(fs::read(rw_dir.path().join("test.txt"))?, b"hello");

        let mut rel = [0u8; 24];
        rel[..8].copy_from_slice(&rw_fh.to_le_bytes());
        assert_eq!(
            fuse_error(
                &roundtrip(
                    &mut fs_dev,
                    &ram,
                    REQUESTQ,
                    &fuse_req(FUSE_RELEASE, 20, rw_file_node, &rel),
                    64,
                    false
                )
                .0
            ),
            0
        );

        let mut ren_rw = Vec::new();
        ren_rw.extend_from_slice(&rw_node.to_le_bytes());
        ren_rw.extend_from_slice(b"test.txt\0renamed.txt\0");
        assert_eq!(
            fuse_error(
                &roundtrip(
                    &mut fs_dev,
                    &ram,
                    REQUESTQ,
                    &fuse_req(FUSE_RENAME, 21, rw_node, &ren_rw),
                    64,
                    false
                )
                .0
            ),
            0
        );
        assert!(rw_dir.path().join("renamed.txt").exists());
        assert_eq!(
            fuse_error(
                &roundtrip(
                    &mut fs_dev,
                    &ram,
                    REQUESTQ,
                    &fuse_req(FUSE_UNLINK, 22, rw_node, b"renamed.txt\0"),
                    64,
                    false
                )
                .0
            ),
            0
        );
        assert!(!rw_dir.path().join("renamed.txt").exists());

        assert_eq!(
            fuse_error(
                &roundtrip(
                    &mut fs_dev,
                    &ram,
                    REQUESTQ,
                    &fuse_req(FUSE_MKDIR, 23, rw_node, &mkdir_p),
                    256,
                    false
                )
                .0
            ),
            0
        );
        assert!(rw_dir.path().join("sub").is_dir());
        assert_eq!(
            fuse_error(
                &roundtrip(
                    &mut fs_dev,
                    &ram,
                    REQUESTQ,
                    &fuse_req(FUSE_RMDIR, 24, rw_node, b"sub\0"),
                    64,
                    false
                )
                .0
            ),
            0
        );
        assert!(!rw_dir.path().join("sub").exists());

        // Zero-writable FUSE_FORGET on hiprio queue succeeds with 0 bytes written.
        let mut forget_p = [0u8; 8];
        forget_p[..8].copy_from_slice(&1u64.to_le_bytes());
        let (_, written) = roundtrip(
            &mut fs_dev,
            &ram,
            HIPRIOQ,
            &fuse_req(FUSE_FORGET, 25, rw_file_node, &forget_p),
            0,
            false,
        );
        assert_eq!(written, 0);

        // Device reset destroys session and allows a fresh FUSE_INIT remount.
        fs_dev.io(&ram, 20, 1, Some(0));
        for idx in 0..NUM_QUEUES {
            ram.store_index(q_base(idx) + 0x1000 + 2, 0)?;
            ram.store_index(q_base(idx) + 0x2000 + 2, 0)?;
        }
        configure_device(&mut fs_dev, &ram, OFFERED);
        let (reinit, _) = roundtrip(&mut fs_dev, &ram, REQUESTQ, &fuse_init_msg(26), 256, false);
        assert_eq!(fuse_error(&reinit), 0);
        Ok(())
    }

    #[test]
    fn host_junction_is_exposed_as_symlink_not_followed() -> Result<()> {
        let share_dir = tempfile::tempdir()?;
        let outside_dir = tempfile::tempdir()?;
        fs::write(outside_dir.path().join("secret.txt"), b"outside")?;
        let link = share_dir.path().join("escape");
        let status = std::process::Command::new("cmd")
            .args([
                "/C",
                "mklink",
                "/J",
                &link.to_string_lossy(),
                &outside_dir.path().to_string_lossy(),
            ])
            .output()?;
        ensure!(status.status.success(), "mklink /J failed: {status:?}");

        let vm = make_vm(vec![SharedFolder {
            name: "s".into(),
            path: share_dir.path().to_path_buf(),
            read_only: true,
        }]);
        let session = ShareSession::new(&vm)?;
        let mut fs_dev = session.device(Arc::new(|| {}))?.context("expected Fs")?;
        let ram = Ram::new(8 << 20)?;
        configure_device(&mut fs_dev, &ram, OFFERED);
        assert_eq!(
            fuse_error(&roundtrip(&mut fs_dev, &ram, REQUESTQ, &fuse_init_msg(1), 256, false).0),
            0
        );
        let (root_e, _) = roundtrip(
            &mut fs_dev,
            &ram,
            REQUESTQ,
            &fuse_req(FUSE_LOOKUP, 2, 1, b"s\0"),
            256,
            false,
        );
        let root_node = u64::from_le_bytes(root_e[16..24].try_into().unwrap());
        let (link_e, _) = roundtrip(
            &mut fs_dev,
            &ram,
            REQUESTQ,
            &fuse_req(FUSE_LOOKUP, 3, root_node, b"escape\0"),
            256,
            false,
        );
        assert_eq!(fuse_error(&link_e), 0);
        let link_node = u64::from_le_bytes(link_e[16..24].try_into().unwrap());
        // fuse_entry_out: 16 (hdr) + 40 (nodeid/gen/timeouts) + 60 (mode offset in fuse_attr) = 116.
        let mode = u32::from_le_bytes(link_e[16 + 40 + 60..16 + 40 + 64].try_into().unwrap());
        assert_eq!(mode & lx::S_IFMT, lx::S_IFLNK);
        // Attempting to open/traverse through the junction must fail rather than read outside_dir.
        let (trav, _) = roundtrip(
            &mut fs_dev,
            &ram,
            REQUESTQ,
            &fuse_req(FUSE_LOOKUP, 4, link_node, b"secret.txt\0"),
            256,
            false,
        );
        assert_ne!(fuse_error(&trav), 0);
        let _ = fs::remove_dir(&link);
        Ok(())
    }

    #[test]
    fn share_session_fails_clearly_for_missing_or_file_path() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let missing = temp.path().join("does-not-exist");
        let err = ShareSession::new(&make_vm(vec![SharedFolder {
            name: "Docs".into(),
            path: missing.clone(),
            read_only: true,
        }]))
        .err()
        .context("expected error for missing directory")?;
        let msg = format!("{err:#}");
        assert!(msg.contains("Docs"), "{msg}");

        let file = temp.path().join("plain.txt");
        fs::write(&file, b"hi")?;
        let err = ShareSession::new(&make_vm(vec![SharedFolder {
            name: "Plain".into(),
            path: file,
            read_only: true,
        }]))
        .err()
        .context("expected error for file")?;
        let msg = format!("{err:#}");
        assert!(msg.contains("Plain"), "{msg}");
        Ok(())
    }
}
