//! Modern Virtio 1.0 multi-queue block device (`1af4:1042`) with an offloaded
//! worker thread so disk I/O and flushes never block vCPU threads.
use crate::{
    ioapic::InterruptSink,
    machine::Ram,
    pci::extract,
    virtio::{
        DRIVER_OK, DescChain, DeviceSpec, FAILED, FEATURES_OK, NEEDS_RESET, NO_VECTOR, PciCore,
        PciStep, Ring, VIRTIO_F_VERSION_1, VIRTIO_RING_F_INDIRECT_DESC,
    },
};
use anyhow::{Context, Result, bail, ensure};
use async_channel::{Receiver, Sender, bounded};
use bluevm_core::Disk;
use std::{
    collections::VecDeque,
    sync::Arc,
    thread::{self, JoinHandle},
};

pub const SIZE_MAX: u32 = 128 << 10;
pub const SEG_MAX: u32 = 32;
pub const MAX_IO: usize = (SIZE_MAX * SEG_MAX) as usize;
const MAX_QUEUE: u16 = 128;
const NOTIFY: usize = 56;
const CHANNEL_CAPACITY: usize = 256;

const VIRTIO_BLK_F_SIZE_MAX: u64 = 1 << 1;
const VIRTIO_BLK_F_SEG_MAX: u64 = 1 << 2;
const VIRTIO_BLK_F_RO: u64 = 1 << 5;
const VIRTIO_BLK_F_BLK_SIZE: u64 = 1 << 6;
const VIRTIO_BLK_F_FLUSH: u64 = 1 << 9;
const VIRTIO_BLK_F_MQ: u64 = 1 << 12;

#[cfg(test)]
#[path = "block_tests.rs"]
mod tests;

enum BlockOp {
    Read { sector: u64, len: usize },
    Write { sector: u64, data: Vec<u8> },
    Flush,
    GetId,
}

struct BlockCmd {
    generation: u64,
    queue: usize,
    head: u16,
    chain: DescChain,
    op: BlockOp,
}

struct BlockDone {
    generation: u64,
    queue: usize,
    head: u16,
    chain: DescChain,
    data: Vec<u8>,
    written: u32,
    status: u8,
}

trait BlockBackend: Send {
    fn submit(&mut self, cmd: BlockCmd);
    fn try_recv(&mut self) -> Option<BlockDone>;
    fn close(self: Box<Self>) -> Result<()>;
}

fn exec_op(disk: &Disk, capacity: u64, ro: bool, op: BlockOp) -> (Vec<u8>, u32, u8) {
    match (|| -> Result<(Vec<u8>, u32)> {
        match op {
            BlockOp::Flush => {
                if !ro {
                    disk.flush()?;
                }
                Ok((Vec::new(), 0))
            }
            BlockOp::GetId => {
                let id = if ro {
                    b"BlueVM installer    "
                } else {
                    b"BlueVM system disk  "
                };
                Ok((id.to_vec(), 20))
            }
            BlockOp::Read { sector, len } => {
                ensure!(
                    len.is_multiple_of(512)
                        && sector <= capacity
                        && (len / 512) as u64 <= capacity - sector,
                    "block read beyond disk"
                );
                let mut buf = vec![0u8; len];
                disk.read_at(sector * 512, &mut buf)?;
                Ok((buf, len as u32))
            }
            BlockOp::Write { sector, data } => {
                ensure!(!ro, "write to read-only block device");
                ensure!(
                    data.len().is_multiple_of(512)
                        && sector <= capacity
                        && (data.len() / 512) as u64 <= capacity - sector,
                    "block write beyond disk"
                );
                disk.write_at(sector * 512, &data)?;
                Ok((Vec::new(), 0))
            }
        }
    })() {
        Ok((data, n)) => (data, n, 0),
        Err(error) => {
            tracing::warn!(%error, "block I/O failed");
            (Vec::new(), 0, 1)
        }
    }
}

struct AsyncBackend {
    cmd_tx: Option<Sender<BlockCmd>>,
    done_rx: Receiver<BlockDone>,
    worker: Option<JoinHandle<Result<()>>>,
}

impl AsyncBackend {
    fn spawn(disk: Disk, ro: bool, wake: Arc<dyn Fn() + Send + Sync>) -> Result<Self> {
        let capacity = disk.capacity() / 512;
        let (cmd_tx, cmd_rx) = bounded::<BlockCmd>(CHANNEL_CAPACITY);
        let (done_tx, done_rx) = bounded::<BlockDone>(CHANNEL_CAPACITY);
        let worker =
            thread::Builder::new()
                .name("bluevm-blk".into())
                .spawn(move || -> Result<()> {
                    while let Ok(cmd) = cmd_rx.recv_blocking() {
                        let (data, written, status) = exec_op(&disk, capacity, ro, cmd.op);
                        if done_tx
                            .send_blocking(BlockDone {
                                generation: cmd.generation,
                                queue: cmd.queue,
                                head: cmd.head,
                                chain: cmd.chain,
                                data,
                                written,
                                status,
                            })
                            .is_err()
                        {
                            break;
                        }
                        wake();
                    }
                    if ro { Ok(()) } else { disk.close() }
                })?;
        Ok(Self {
            cmd_tx: Some(cmd_tx),
            done_rx,
            worker: Some(worker),
        })
    }
}

impl BlockBackend for AsyncBackend {
    fn submit(&mut self, cmd: BlockCmd) {
        if let Some(tx) = &self.cmd_tx
            && tx.send_blocking(cmd).is_err()
        {
            tracing::warn!("virtio-blk worker stopped");
        }
    }

    fn try_recv(&mut self) -> Option<BlockDone> {
        self.done_rx.try_recv().ok()
    }

    fn close(mut self: Box<Self>) -> Result<()> {
        self.cmd_tx.take();
        if let Some(worker) = self.worker.take() {
            return worker
                .join()
                .map_err(|_| anyhow::anyhow!("virtio-blk worker panicked"))?;
        }
        Ok(())
    }
}

impl Drop for AsyncBackend {
    fn drop(&mut self) {
        self.cmd_tx.take();
        if let Some(worker) = self.worker.take()
            && let Err(e) = worker.join()
        {
            tracing::error!(?e, "virtio-blk worker panicked during drop");
        }
    }
}

#[cfg(test)]
struct SyncBackend {
    disk: Option<Disk>,
    capacity: u64,
    ro: bool,
    done: VecDeque<BlockDone>,
}

#[cfg(test)]
impl SyncBackend {
    fn new(disk: Disk, ro: bool) -> Self {
        Self {
            capacity: disk.capacity() / 512,
            disk: Some(disk),
            ro,
            done: VecDeque::new(),
        }
    }
}

#[cfg(test)]
impl BlockBackend for SyncBackend {
    fn submit(&mut self, cmd: BlockCmd) {
        let Some(disk) = &self.disk else { return };
        let (data, written, status) = exec_op(disk, self.capacity, self.ro, cmd.op);
        self.done.push_back(BlockDone {
            generation: cmd.generation,
            queue: cmd.queue,
            head: cmd.head,
            chain: cmd.chain,
            data,
            written,
            status,
        });
    }

    fn try_recv(&mut self) -> Option<BlockDone> {
        self.done.pop_front()
    }

    fn close(mut self: Box<Self>) -> Result<()> {
        if let Some(disk) = self.disk.take()
            && !self.ro
        {
            return disk.close();
        }
        Ok(())
    }
}

struct QueueState {
    ring: Ring,
    used_idx: u16,
}

impl QueueState {
    fn new() -> Self {
        Self {
            ring: Ring::new(MAX_QUEUE),
            used_idx: 0,
        }
    }

    fn reset(&mut self) {
        self.ring.reset();
        self.used_idx = 0;
    }
}

struct Transport {
    capacity: u64,
    ro: bool,
    offered: u64,
    feature_select: u32,
    driver_select: u32,
    features: u64,
    status: u8,
    isr: u8,
    selected: u16,
    generation: u64,
    queues: Vec<QueueState>,
    deferred: VecDeque<BlockDone>,
    backend: Option<Box<dyn BlockBackend>>,
    notify_len: usize,
    isr_off: usize,
    device_off: usize,
}

impl Transport {
    fn new(
        capacity: u64,
        ro: bool,
        num_queues: usize,
        backend: Box<dyn BlockBackend>,
        notify_len: usize,
        isr_off: usize,
        device_off: usize,
    ) -> Self {
        let offered = VIRTIO_F_VERSION_1
            | VIRTIO_RING_F_INDIRECT_DESC
            | VIRTIO_BLK_F_SIZE_MAX
            | VIRTIO_BLK_F_SEG_MAX
            | VIRTIO_BLK_F_BLK_SIZE
            | VIRTIO_BLK_F_MQ
            | if ro {
                VIRTIO_BLK_F_RO
            } else {
                VIRTIO_BLK_F_FLUSH
            };
        Self {
            capacity,
            ro,
            offered,
            feature_select: 0,
            driver_select: 0,
            features: 0,
            status: 0,
            isr: 0,
            selected: 0,
            generation: 0,
            queues: (0..num_queues).map(|_| QueueState::new()).collect(),
            deferred: VecDeque::new(),
            backend: Some(backend),
            notify_len,
            isr_off,
            device_off,
        }
    }

    fn reset(&mut self) {
        self.feature_select = 0;
        self.driver_select = 0;
        self.features = 0;
        self.status = 0;
        self.isr = 0;
        self.selected = 0;
        self.generation = self.generation.wrapping_add(1);
        for q in &mut self.queues {
            q.reset();
        }
        self.deferred.clear();
    }

    fn enabled(&self) -> bool {
        self.status & (DRIVER_OK | FEATURES_OK | NEEDS_RESET | FAILED) == DRIVER_OK | FEATURES_OK
    }

    fn device_config(&self) -> [u8; 36] {
        let mut cfg = [0u8; 36];
        cfg[..8].copy_from_slice(&self.capacity.to_le_bytes());
        cfg[8..12].copy_from_slice(&SIZE_MAX.to_le_bytes());
        cfg[12..16].copy_from_slice(&SEG_MAX.to_le_bytes());
        cfg[20..24].copy_from_slice(&512u32.to_le_bytes());
        cfg[34..36].copy_from_slice(&(self.queues.len() as u16).to_le_bytes());
        cfg
    }

    fn parse_op(&self, ram: &Ram, chain: &DescChain) -> Result<BlockOp> {
        ensure!(chain.has_write_after_read(), "bad block descriptor order");
        ensure!(
            chain.readable_len() >= 16 && chain.writable_len() >= 1,
            "bad block request framing"
        );
        let readable = chain.read_all(ram)?;
        let op = u32::from_le_bytes(readable[..4].try_into()?);
        let sector = u64::from_le_bytes(readable[8..16].try_into()?);
        let data_write_len = chain.writable_len() - 1;
        match op {
            0 => Ok(BlockOp::Read {
                sector,
                len: data_write_len,
            }),
            1 => {
                ensure!(!self.ro, "write to read-only block device");
                Ok(BlockOp::Write {
                    sector,
                    data: readable[16..].to_vec(),
                })
            }
            4 => Ok(BlockOp::Flush),
            8 => {
                ensure!(data_write_len >= 20, "bad ID buffer");
                Ok(BlockOp::GetId)
            }
            _ => bail!("unsupported block operation {op}"),
        }
    }

    fn kick(
        &mut self,
        pci: &mut PciCore,
        ram: &Ram,
        qidx: usize,
        sink: &dyn InterruptSink,
    ) -> Result<()> {
        if !self.enabled() || qidx >= self.queues.len() || !self.queues[qidx].ring.enabled {
            return Ok(());
        }
        for _ in 0..MAX_QUEUE {
            let head = self.queues[qidx].ring.next_head(ram)?;
            let Some(head) = head else { break };
            let chain = self.queues[qidx].ring.chain(ram, head, MAX_IO + 16 + 1)?;
            self.queues[qidx].ring.advance();
            let op = match self.parse_op(ram, &chain) {
                Ok(op) => op,
                Err(error) => {
                    tracing::warn!(%error, "invalid virtio-blk request");
                    self.deferred.push_back(BlockDone {
                        generation: self.generation,
                        queue: qidx,
                        head,
                        chain,
                        data: Vec::new(),
                        written: 0,
                        status: 1,
                    });
                    continue;
                }
            };
            if let Some(backend) = self.backend.as_mut() {
                backend.submit(BlockCmd {
                    generation: self.generation,
                    queue: qidx,
                    head,
                    chain,
                    op,
                });
            }
        }
        self.poll(pci, ram, sink)
    }

    fn poll(&mut self, pci: &mut PciCore, ram: &Ram, sink: &dyn InterruptSink) -> Result<()> {
        let mut notified = 0u16;
        while let Some(done) = self
            .deferred
            .pop_front()
            .or_else(|| self.backend.as_mut().and_then(|b| b.try_recv()))
        {
            if done.generation != self.generation {
                continue;
            }
            let Some(q) = self.queues.get_mut(done.queue) else {
                continue;
            };
            if !q.ring.enabled {
                continue;
            }
            let mut total_written = 1u32;
            if done.status == 0 && !done.data.is_empty() {
                let n = done.chain.write_all(ram, &done.data)?;
                total_written = total_written.saturating_add(n.min(done.written as usize) as u32);
            }
            done.chain.write_at_end(ram, done.status)?;
            if q.ring
                .push_used(ram, &mut q.used_idx, done.head, total_written)?
            {
                notified |= 1u16 << done.queue;
            }
        }
        for qidx in 0..self.queues.len() {
            if (notified & (1u16 << qidx)) != 0 {
                pci.signal_queue(qidx, &mut self.isr, sink);
            }
        }
        Ok(())
    }

    fn access(
        &mut self,
        pci: &mut PciCore,
        ram: &Ram,
        off: usize,
        width: u8,
        write: Option<u32>,
        sink: &dyn InterruptSink,
    ) -> Result<u32> {
        if off >= self.device_off {
            return Ok(extract(&self.device_config(), off - self.device_off, width));
        }
        if off >= NOTIFY && off < NOTIFY + self.notify_len {
            if let Some(v) = write
                && width == 2
            {
                self.kick(pci, ram, v as usize, sink)?;
            }
            return Ok(0);
        }
        if off == self.isr_off {
            return if write.is_some() {
                Ok(0)
            } else {
                Ok(u32::from(std::mem::take(&mut self.isr)))
            };
        }
        if let Some(v) = write {
            match (off, width) {
                (0, 4) => self.feature_select = v,
                (8, 4) => self.driver_select = v,
                (12, 4) if self.driver_select < 2 && self.status & FEATURES_OK == 0 => {
                    let shift = 32 * self.driver_select;
                    self.features = ((self.features & !(0xffff_ffffu64 << shift))
                        | (u64::from(v) << shift))
                        & self.offered;
                }
                (16, 2) => {
                    pci.set_config_vector(v as u16);
                }
                (20, 1) if v == 0 => {
                    self.reset();
                    pci.reset_vectors();
                }
                (20, 1) => {
                    self.status = v as u8 | (self.status & NEEDS_RESET);
                    if (self.features & VIRTIO_F_VERSION_1) == 0 {
                        self.status &= !(FEATURES_OK | DRIVER_OK);
                    }
                }
                (22, 2) => self.selected = v as u16,
                (26, 2) if usize::from(self.selected) < self.queues.len() => {
                    pci.set_queue_vector(usize::from(self.selected), v as u16);
                }
                _ => {
                    if let Some(q) = self.queues.get_mut(usize::from(self.selected))
                        && !q.ring.enabled
                    {
                        match (off, width) {
                            (24, 2) => q.ring.size = v as u16,
                            (28, 2) if v == 1 => q.ring.enable(ram)?,
                            (32 | 36 | 40 | 44 | 48 | 52, 4) => {
                                let addr = match off {
                                    32 | 36 => &mut q.ring.desc,
                                    40 | 44 => &mut q.ring.avail,
                                    _ => &mut q.ring.used,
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
            4 if self.feature_select < 2 => (self.offered >> (32 * self.feature_select)) as u32,
            8 => self.driver_select,
            12 if self.driver_select < 2 => (self.features >> (32 * self.driver_select)) as u32,
            16 => u32::from(pci.config_vector),
            18 => self.queues.len() as u32,
            20 => u32::from(self.status),
            22 => u32::from(self.selected),
            24 => q.map_or(0, |q| u32::from(q.ring.size)),
            26 => pci
                .queue_vectors
                .get(usize::from(self.selected))
                .copied()
                .map_or(u32::from(NO_VECTOR), u32::from),
            28 => q.map_or(0, |q| u32::from(q.ring.enabled)),
            30 => u32::from(self.selected),
            32 | 36 | 40 | 44 | 48 | 52 => q.map_or(0, |q| {
                let addr = match off {
                    32 | 36 => q.ring.desc,
                    40 | 44 => q.ring.avail,
                    _ => q.ring.used,
                };
                (addr >> (8 * (off % 8))) as u32
            }),
            _ => 0,
        })
    }
}

pub struct Block {
    pci: PciCore,
    state: Transport,
}

impl Block {
    fn layout(num_queues: usize) -> (usize, usize, usize) {
        let notify_len = (2 * num_queues).max(4).next_multiple_of(4);
        let isr_off = NOTIFY + notify_len;
        let device_off = isr_off + 4;
        (notify_len, isr_off, device_off)
    }

    fn make_spec(slot: u8, num_queues: usize) -> DeviceSpec {
        let (notify_len, isr_off, device_off) = Self::layout(num_queues);
        DeviceSpec {
            slot,
            device_id: 0x1042,
            subsystem_id: 0x0002,
            class: 1,
            subclass: 0x80,
            notify_off: NOTIFY,
            notify_len: notify_len as u8,
            isr_off,
            device_off,
            device_len: 36,
            num_queues,
            num_vectors: 1 + num_queues,
        }
    }

    pub fn new(
        slot: u8,
        disk: Disk,
        ro: bool,
        num_queues: u32,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Self> {
        let nq = (num_queues as usize).clamp(1, bluevm_core::MAX_CPUS as usize);
        let capacity = disk.capacity() / 512;
        let backend = AsyncBackend::spawn(disk, ro, wake).context("start virtio-blk worker")?;
        Ok(Self::from_backend(
            slot,
            capacity,
            ro,
            nq,
            Box::new(backend),
        ))
    }

    #[cfg(test)]
    fn new_sync(slot: u8, disk: Disk, ro: bool, num_queues: u32) -> Self {
        let nq = (num_queues as usize).clamp(1, bluevm_core::MAX_CPUS as usize);
        let capacity = disk.capacity() / 512;
        Self::from_backend(slot, capacity, ro, nq, Box::new(SyncBackend::new(disk, ro)))
    }

    fn from_backend(
        slot: u8,
        capacity: u64,
        ro: bool,
        num_queues: usize,
        backend: Box<dyn BlockBackend>,
    ) -> Self {
        let (notify_len, isr_off, device_off) = Self::layout(num_queues);
        let pci = PciCore::new(Self::make_spec(slot, num_queues));
        Self {
            pci,
            state: Transport::new(
                capacity, ro, num_queues, backend, notify_len, isr_off, device_off,
            ),
        }
    }

    pub fn close(mut self) -> Result<()> {
        if let Some(backend) = self.state.backend.take() {
            return backend.close();
        }
        Ok(())
    }

    pub fn intx_asserted(&self) -> bool {
        self.pci.intx_asserted(self.state.isr)
    }

    pub fn offset(&self, port: u16) -> Option<usize> {
        self.pci.bar0_offset(port)
    }

    pub fn bar1_offset(&self, gpa: u64, len: usize) -> Option<u64> {
        self.pci.bar1_offset(gpa, len)
    }

    pub fn mmio(&mut self, offset: u64, data: &mut [u8], write: bool, sink: &dyn InterruptSink) {
        self.pci.mmio(offset, data, write, sink);
    }

    pub fn poll(&mut self, ram: &Ram, sink: &dyn InterruptSink) {
        if let Err(error) = self.state.poll(&mut self.pci, ram, sink) {
            tracing::warn!(%error, "disabling invalid virtio-blk queue");
            self.state.status |= NEEDS_RESET;
            self.pci.signal_config(&mut self.state.isr, sink);
        }
    }

    pub fn pci(
        &mut self,
        ram: &Ram,
        off: usize,
        width: u8,
        write: Option<u32>,
        sink: &dyn InterruptSink,
    ) -> u32 {
        match self.pci.pci_begin(off, width, write, sink) {
            PciStep::Done(v) => v,
            PciStep::Bar0 { offset, len, data } => {
                let value = self.io(ram, offset, len, data, sink);
                self.pci.pci_finish(off, width, write.is_some(), value)
            }
        }
    }

    pub fn io(
        &mut self,
        ram: &Ram,
        off: usize,
        width: u8,
        write: Option<u32>,
        sink: &dyn InterruptSink,
    ) -> u32 {
        Self::io_inner(&mut self.pci, &mut self.state, ram, off, width, write, sink)
    }

    fn io_inner(
        pci: &mut PciCore,
        state: &mut Transport,
        ram: &Ram,
        off: usize,
        width: u8,
        write: Option<u32>,
        sink: &dyn InterruptSink,
    ) -> u32 {
        state
            .access(pci, ram, off, width, write, sink)
            .unwrap_or_else(|error| {
                tracing::warn!(%error, "disabling invalid virtio-blk queue");
                state.status |= NEEDS_RESET;
                pci.signal_config(&mut state.isr, sink);
                0
            })
    }
}
