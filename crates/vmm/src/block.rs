//! Modern Virtio 1.0 multi-queue block device (`1af4:1042`) with an offloaded
//! worker thread so disk I/O and flushes never block vCPU threads.
use crate::{
    ioapic::InterruptSink,
    machine::Ram,
    pci::extract,
    state::saved,
    virtio::{
        DRIVER_OK, DescChain, DeviceSpec, FAILED, FEATURES_OK, NEEDS_RESET, NO_VECTOR, PciCore,
        PciStep, Ring, VIRTIO_F_VERSION_1, VIRTIO_RING_F_INDIRECT_DESC,
    },
};
use anyhow::{Context, Result, bail, ensure};
use bluevm_core::Disk;
use serde::{Deserialize, Serialize};
use std::{
    collections::VecDeque,
    sync::{
        Arc,
        mpsc::{Receiver, RecvTimeoutError, SyncSender, sync_channel},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

pub const SIZE_MAX: u32 = 128 << 10;
pub const SEG_MAX: u32 = 32;
pub const MAX_IO: usize = (SIZE_MAX * SEG_MAX) as usize;
/// The UEFI firmware ignores the limits above and reads whole files at once.
const MAX_REQUEST: usize = 1 << 30;
const MAX_QUEUE: u16 = 128;
const NOTIFY: usize = 56;
const CHANNEL_CAPACITY: usize = 256;

const VIRTIO_BLK_F_SIZE_MAX: u64 = 1 << 1;
const VIRTIO_BLK_F_SEG_MAX: u64 = 1 << 2;
const VIRTIO_BLK_F_RO: u64 = 1 << 5;
const VIRTIO_BLK_F_BLK_SIZE: u64 = 1 << 6;
const VIRTIO_BLK_F_FLUSH: u64 = 1 << 9;
const VIRTIO_BLK_F_MQ: u64 = 1 << 12;
const VIRTIO_BLK_F_DISCARD: u64 = 1 << 13;
const VIRTIO_BLK_F_WRITE_ZEROES: u64 = 1 << 14;

const DEVICE_LEN: usize = 60;
// Freeing space holds up other requests, so a guest has to split large ranges.
const MAX_SPAN: u32 = (256 << 20) / 512;
// NTFS frees the space of a sparse file in units of 64 KiB.
const SPAN_ALIGN: u32 = (64 << 10) / 512;
const S_IOERR: u8 = 1;
const S_UNSUPP: u8 = 2;

#[cfg(test)]
#[path = "block_tests.rs"]
mod tests;

const BATCH_COUNT: usize = 32;
const BATCH_BYTES: usize = 1 << 20;
const IN_FLIGHT_BYTES: usize = 64 << 20;
const POOL_SIZE: usize = 8;
// Sync deferred flushes once no request has arrived for this long. A sync holds
// up later requests, and an installer's writes can pause for several seconds.
const IDLE_SYNC: Duration = Duration::from_secs(30);

/// How the system disk answers guest flushes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FlushPolicy {
    /// Complete a flush only after Windows has written the data to the device.
    Durable,
    /// Complete a flush immediately. Sync once the disk is idle and on close.
    /// Only for the live installer: if the host crashes during installation,
    /// the disk has to be installed again whether or not flushes were durable.
    Deferred,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Op {
    Read,
    Write,
    Flush,
    GetId,
    Discard,
    WriteZeroes,
    /// Flush for a suspend, regardless of the flush policy.
    Sync,
    Invalid,
    Unsupported,
}

struct Request {
    head: u16,
    chain: DescChain,
    offset: u64,
    /// Payload in guest memory.
    len: usize,
    /// Bytes to discard or zero. They have no payload.
    span: u64,
    status: u8,
    /// Another part of the same request follows.
    more: bool,
}

impl Request {
    /// Divide a large read or write into parts that each fit in one batch.
    fn split(self, op: Op) -> VecDeque<Self> {
        (0..self.len)
            .step_by(MAX_IO)
            .map(|done| {
                let len = MAX_IO.min(self.len - done);
                let more = done + len < self.len;
                let status = usize::from(!more);
                let descs = if op == Op::Read {
                    self.chain.part(true, done, len + status).collect()
                } else {
                    self.chain
                        .part(false, 0, 16)
                        .chain(self.chain.part(false, 16 + done, len))
                        .chain(self.chain.part(true, 0, status))
                        .collect()
                };
                Self {
                    head: self.head,
                    chain: DescChain { descs },
                    offset: self.offset + done as u64,
                    len,
                    span: 0,
                    status: self.status,
                    more,
                }
            })
            .collect()
    }
}

// Only RAW writes can share a batch. All other operations travel alone.
// The worker owns the payload until it returns the entire batch to the device.
struct Batch {
    generation: u64,
    queue: usize,
    op: Op,
    requests: Vec<Request>,
    data: Vec<u8>,
}

impl Batch {
    fn new() -> Self {
        Self {
            generation: 0,
            queue: 0,
            op: Op::Invalid,
            requests: Vec::new(),
            data: Vec::new(),
        }
    }

    fn execute(&mut self, disk: &Disk, ro: bool, flush: FlushPolicy, stats: &mut Stats) {
        stats.requests += self.requests.len() as u64;
        let req = &mut self.requests[0];
        let result = match self.op {
            Op::Write => {
                self.write_runs(stats, |offset, data| disk.write_at(offset, data));
                return;
            }
            Op::Read => disk.read_at(req.offset, &mut self.data),
            Op::Flush if !ro && flush == FlushPolicy::Deferred => {
                stats.deferred += 1;
                stats.owed = true;
                Ok(())
            }
            Op::Flush | Op::Sync if !ro => stats.flush(disk).inspect(|()| stats.owed = false),
            Op::Flush | Op::Sync => Ok(()),
            Op::GetId => {
                self.data.copy_from_slice(if ro {
                    b"BlueVM installer    "
                } else {
                    b"BlueVM system disk  "
                });
                Ok(())
            }
            Op::Discard | Op::WriteZeroes => {
                stats.punched += req.span;
                if self.op == Op::Discard {
                    disk.discard(req.offset, req.span)
                } else {
                    disk.zero(req.offset, req.span)
                }
            }
            Op::Invalid | Op::Unsupported => return,
        };
        if let Err(error) = result {
            tracing::warn!(%error, "block I/O failed");
            req.status = S_IOERR;
        }
    }

    fn sync() -> Self {
        Self {
            op: Op::Sync,
            requests: vec![Request {
                head: 0,
                chain: DescChain { descs: Vec::new() },
                offset: 0,
                len: 0,
                span: 0,
                status: 0,
                more: false,
            }],
            ..Self::new()
        }
    }

    fn write_runs(&mut self, stats: &mut Stats, mut write: impl FnMut(u64, &[u8]) -> Result<()>) {
        // Do not sort: a later overlapping write must win. A failed host
        // write may have partially succeeded, so fail every request in its run.
        let mut pending = &mut self.requests[..];
        let mut data = &self.data[..];
        while let Some(first) = pending.first() {
            let offset = first.offset;
            let mut len = first.len;
            let mut count = 1;
            for next in &pending[1..] {
                if next.offset != offset + len as u64 {
                    break;
                }
                len += next.len;
                count += 1;
            }
            stats.host_writes += 1;
            stats.merged += count as u64 - 1;
            if let Err(error) = write(offset, &data[..len]) {
                tracing::warn!(%error, offset, len, "block write failed");
                for req in &mut pending[..count] {
                    req.status = S_IOERR;
                }
            }
            pending = &mut pending[count..];
            data = &data[len..];
        }
    }
}

#[derive(Default, Debug)]
struct Stats {
    timing: bool,
    requests: u64,
    host_writes: u64,
    merged: u64,
    /// Bytes discarded or zeroed without writing them.
    punched: u64,
    wakeups: u64,
    flushes: u64,
    flush_time: Duration,
    deferred: u64,
    // A deferred flush has been acknowledged but not yet performed.
    owed: bool,
}

impl Stats {
    fn flush(&mut self, disk: &Disk) -> Result<()> {
        let start = self.timing.then(std::time::Instant::now);
        let result = disk.flush();
        self.flushes += 1;
        if let Some(start) = start {
            self.flush_time += start.elapsed();
        }
        result
    }
}

trait BlockBackend: Send {
    fn batch_writes(&self) -> bool;
    fn submit(&mut self, batch: Batch) -> Result<()>;
    fn try_recv(&mut self) -> Option<Batch>;
    /// Wait for a completion. Only call this with a batch in flight.
    fn recv(&mut self) -> Result<Batch>;
    fn close(self: Box<Self>) -> Result<()>;
}

struct AsyncBackend {
    raw: bool,
    cmd_tx: Option<SyncSender<Batch>>,
    done_rx: Receiver<Batch>,
    worker: Option<JoinHandle<Result<()>>>,
}

impl AsyncBackend {
    fn spawn(
        disk: Disk,
        ro: bool,
        flush: FlushPolicy,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Self> {
        let raw = disk.is_raw() && !ro;
        let (cmd_tx, cmd_rx) = sync_channel::<Batch>(CHANNEL_CAPACITY);
        let (done_tx, done_rx) = sync_channel(CHANNEL_CAPACITY);
        let worker =
            thread::Builder::new()
                .name("bluevm-blk".into())
                .spawn(move || -> Result<()> {
                    let mut stats = Stats {
                        timing: tracing::enabled!(tracing::Level::DEBUG),
                        ..Default::default()
                    };
                    loop {
                        let received = if stats.owed {
                            cmd_rx.recv_timeout(IDLE_SYNC)
                        } else {
                            cmd_rx.recv().map_err(Into::into)
                        };
                        let mut batch = match received {
                            Ok(batch) => batch,
                            Err(RecvTimeoutError::Timeout) => {
                                // The guest already saw this flush succeed.
                                // Keep owing it so close reports a lasting error.
                                match stats.flush(&disk) {
                                    Ok(()) => stats.owed = false,
                                    Err(error) => {
                                        tracing::error!(%error, "deferred disk sync failed");
                                    }
                                }
                                continue;
                            }
                            Err(RecvTimeoutError::Disconnected) => break,
                        };
                        batch.execute(&disk, ro, flush, &mut stats);
                        // Each submitted request reserves a completion slot until
                        // poll consumes it, even across resets and during shutdown.
                        if done_tx.try_send(batch).is_err() {
                            bail!("block completion channel unavailable");
                        }
                        stats.wakeups += 1;
                        wake();
                    }
                    tracing::debug!(?stats, raw, ro, "block worker totals");
                    if ro { Ok(()) } else { disk.close() }
                })?;
        Ok(Self {
            raw,
            cmd_tx: Some(cmd_tx),
            done_rx,
            worker: Some(worker),
        })
    }

    fn finish(&mut self) -> Result<()> {
        self.cmd_tx.take();
        if let Some(worker) = self.worker.take() {
            worker
                .join()
                .map_err(|_| anyhow::anyhow!("virtio-blk worker panicked"))??;
        }
        Ok(())
    }
}

impl BlockBackend for AsyncBackend {
    fn batch_writes(&self) -> bool {
        self.raw
    }

    fn submit(&mut self, batch: Batch) -> Result<()> {
        self.cmd_tx
            .as_ref()
            .context("block worker closed")?
            .try_send(batch)
            .map_err(|_| anyhow::anyhow!("block command channel unavailable"))
    }

    fn try_recv(&mut self) -> Option<Batch> {
        self.done_rx.try_recv().ok()
    }

    fn recv(&mut self) -> Result<Batch> {
        self.done_rx.recv().context("block worker stopped")
    }

    fn close(mut self: Box<Self>) -> Result<()> {
        self.finish()
    }
}

impl Drop for AsyncBackend {
    fn drop(&mut self) {
        if let Err(error) = self.finish() {
            tracing::error!(%error, "could not close block worker");
        }
    }
}

#[cfg(test)]
struct SyncBackend {
    disk: Disk,
    ro: bool,
    done: VecDeque<Batch>,
}

#[cfg(test)]
impl BlockBackend for SyncBackend {
    fn batch_writes(&self) -> bool {
        self.disk.is_raw() && !self.ro
    }

    fn submit(&mut self, mut batch: Batch) -> Result<()> {
        batch.execute(
            &self.disk,
            self.ro,
            FlushPolicy::Durable,
            &mut Stats::default(),
        );
        self.done.push_back(batch);
        Ok(())
    }

    fn try_recv(&mut self) -> Option<Batch> {
        self.done.pop_front()
    }

    fn recv(&mut self) -> Result<Batch> {
        self.done.pop_front().context("nothing in flight")
    }

    fn close(self: Box<Self>) -> Result<()> {
        if self.ro { Ok(()) } else { self.disk.close() }
    }
}

struct QueueState {
    ring: Ring,
    used_idx: u16,
    notified: u16,
}

impl QueueState {
    fn new() -> Self {
        Self {
            ring: Ring::new(MAX_QUEUE),
            used_idx: 0,
            notified: 0,
        }
    }

    fn reset(&mut self) {
        self.ring.reset();
        self.used_idx = 0;
        self.notified = 0;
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
    // Queue and exclusive available index, in notification order.
    pending: VecDeque<(usize, u16)>,
    // What is left to submit of a large request at the front of `pending`.
    parts: VecDeque<Request>,
    parts_op: Op,
    // Bytes read and first error of the completed parts of a request.
    partial: (usize, u8),
    in_flight: usize,
    payload_bytes: usize,
    pressure: u64,
    pool: Vec<Batch>,
    backend: Option<Box<dyn BlockBackend>>,
    notify_len: usize,
    isr_off: usize,
    device_off: usize,
}

saved! {
    struct Fields of Transport {
        feature_select: u32,
        driver_select: u32,
        features: u64,
        status: u8,
        isr: u8,
        selected: u16,
    }
}

#[derive(Serialize, Deserialize)]
pub struct SavedBlock {
    pci: PciCore,
    capacity: u64,
    fields: Fields,
    // Ring and used index. No request is in flight.
    queues: Vec<(Ring, u16)>,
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
                VIRTIO_BLK_F_FLUSH | VIRTIO_BLK_F_DISCARD | VIRTIO_BLK_F_WRITE_ZEROES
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
            pending: VecDeque::new(),
            parts: VecDeque::new(),
            parts_op: Op::Invalid,
            partial: (0, 0),
            in_flight: 0,
            payload_bytes: 0,
            pressure: 0,
            pool: Vec::new(),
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
        // Accepted commands still own their credits until they return.
        self.pending.clear();
        self.parts.clear();
        self.partial = (0, 0);
    }

    fn enabled(&self) -> bool {
        self.status & (DRIVER_OK | FEATURES_OK | NEEDS_RESET | FAILED) == DRIVER_OK | FEATURES_OK
    }

    fn device_config(&self) -> [u8; DEVICE_LEN] {
        let mut cfg = [0u8; DEVICE_LEN];
        cfg[..8].copy_from_slice(&self.capacity.to_le_bytes());
        cfg[8..12].copy_from_slice(&SIZE_MAX.to_le_bytes());
        cfg[12..16].copy_from_slice(&SEG_MAX.to_le_bytes());
        cfg[20..24].copy_from_slice(&512u32.to_le_bytes());
        cfg[34..36].copy_from_slice(&(self.queues.len() as u16).to_le_bytes());
        if !self.ro {
            // One range per request, for both kinds.
            for (at, value) in [
                (36, MAX_SPAN),
                (40, 1),
                (44, SPAN_ALIGN),
                (48, MAX_SPAN),
                (52, 1),
                (56, 1), // zeroing may free the space
            ] {
                cfg[at..at + 4].copy_from_slice(&value.to_le_bytes());
            }
        }
        cfg
    }

    fn parse_span(&self, ram: &Ram, chain: &DescChain, op: Op) -> Result<(Op, u64, u64)> {
        ensure!(!self.ro, "discard on read-only block device");
        ensure!(chain.readable_len() == 32, "expected a single range");
        let mut range = [0; 16];
        chain.read_into(ram, 16, &mut range)?;
        let sector = u64::from_le_bytes(range[..8].try_into()?);
        let count = u32::from_le_bytes(range[8..12].try_into()?);
        let flags = u32::from_le_bytes(range[12..].try_into()?);
        // The only flag lets a device free the space of zeroed sectors.
        if flags & !u32::from(op == Op::WriteZeroes) != 0 {
            return Ok((Op::Unsupported, 0, 0));
        }
        ensure!(
            count <= MAX_SPAN
                && sector <= self.capacity
                && u64::from(count) <= self.capacity - sector,
            "invalid disk range"
        );
        Ok((op, sector * 512, u64::from(count) * 512))
    }

    /// The operation, its offset, its payload and the bytes it affects without
    /// one.
    fn parse_op(&self, ram: &Ram, chain: &DescChain) -> Result<(Op, u64, usize, u64)> {
        ensure!(chain.has_write_after_read(), "bad block descriptor order");
        let readable = chain.readable_len();
        let writable = chain.writable_len();
        ensure!(readable >= 16 && writable >= 1, "bad block request framing");
        let mut header = [0; 16];
        chain.read_into(ram, 0, &mut header)?;
        let op = u32::from_le_bytes(header[..4].try_into()?);
        let sector = u64::from_le_bytes(header[8..].try_into()?);
        let (kind, len) = match op {
            0 => (Op::Read, writable - 1),
            1 => {
                ensure!(!self.ro, "write to read-only block device");
                (Op::Write, readable - 16)
            }
            4 => return Ok((Op::Flush, 0, 0, 0)),
            8 => {
                ensure!(writable > 20, "bad ID buffer");
                return Ok((Op::GetId, 0, 20, 0));
            }
            11 | 13 => {
                let kind = if op == 11 {
                    Op::Discard
                } else {
                    Op::WriteZeroes
                };
                let (kind, offset, span) = self.parse_span(ram, chain, kind)?;
                return Ok((kind, offset, 0, span));
            }
            _ => bail!("unsupported block operation {op}"),
        };
        ensure!(
            len.is_multiple_of(512)
                && sector <= self.capacity
                && (len / 512) as u64 <= self.capacity - sector,
            "invalid disk range"
        );
        Ok((kind, sector * 512, len, 0))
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
        let q = &mut self.queues[qidx];
        let end = ram.load_index(q.ring.avail + 2)?;
        let count = end.wrapping_sub(q.ring.last);
        ensure!(
            count <= q.ring.size && count >= q.notified.wrapping_sub(q.ring.last),
            "invalid block available index"
        );
        if end != q.notified {
            let idle = self.pending.is_empty();
            self.pending.push_back((qidx, end));
            q.notified = end;
            if idle {
                self.dispatch(ram)?;
            }
        }
        self.poll(pci, ram, sink)
    }

    fn dispatch(&mut self, ram: &Ram) -> Result<()> {
        while let Some(&(queue, end)) = self.pending.front() {
            if self.in_flight == CHANNEL_CAPACITY {
                self.pressure += 1;
                break;
            }
            let backend = self.backend.as_ref().context("block worker closed")?;
            let batch_writes = backend.batch_writes();
            // Speculate on a copy. Only advance the real ring after submission.
            let mut ring = self.queues[queue].ring;
            let mut batch = self.pool.pop().unwrap_or_else(Batch::new);
            batch.generation = self.generation;
            batch.queue = queue;
            let mut bytes = 0;
            while self.parts.is_empty()
                && ring.last != end
                && batch.requests.len() < BATCH_COUNT
                && self.in_flight + batch.requests.len() < CHANNEL_CAPACITY
            {
                let head = ring
                    .next_head(ram)?
                    .context("missing notified block descriptor")?;
                let chain = ring.chain(ram, head, MAX_REQUEST + 16 + 1)?;
                let (op, offset, len, span) = self.parse_op(ram, &chain).unwrap_or_else(|error| {
                    tracing::warn!(%error, "invalid virtio-blk request");
                    (Op::Invalid, 0, 0, 0)
                });
                if !batch.requests.is_empty() && (op != Op::Write || bytes + len > BATCH_BYTES) {
                    break;
                }
                let large = len > MAX_IO;
                if !large && self.payload_bytes + bytes + len > IN_FLIGHT_BYTES {
                    break;
                }
                batch.op = op;
                let request = Request {
                    head,
                    chain,
                    offset,
                    len,
                    span,
                    status: match op {
                        Op::Invalid => S_IOERR,
                        Op::Unsupported => S_UNSUPP,
                        _ => 0,
                    },
                    more: false,
                };
                ring.advance();
                if large {
                    self.parts = request.split(op);
                    self.parts_op = op;
                    self.queues[queue].ring = ring;
                    break;
                }
                batch.requests.push(request);
                bytes += len;
                if !batch_writes || op != Op::Write || bytes >= BATCH_BYTES {
                    break;
                }
            }
            if let Some(part) = self
                .parts
                .pop_front_if(|part| self.payload_bytes + part.len <= IN_FLIGHT_BYTES)
            {
                batch.op = self.parts_op;
                bytes = part.len;
                batch.requests.push(part);
            }
            if batch.requests.is_empty() {
                self.pool.push(batch);
                self.pressure += 1;
                break;
            }
            // Size once, then gather straight from guest memory into the final
            // contiguous buffer. No guest memory is borrowed by the worker.
            batch.data.resize(bytes, 0);
            if batch.op == Op::Write {
                let mut dest = &mut batch.data[..];
                for req in &batch.requests {
                    req.chain.read_into(ram, 16, &mut dest[..req.len])?;
                    dest = &mut dest[req.len..];
                }
            }
            let count = batch.requests.len();
            self.backend.as_mut().unwrap().submit(batch)?;
            self.in_flight += count;
            self.payload_bytes += bytes;
            self.queues[queue].ring = ring;
            if ring.last == end && self.parts.is_empty() {
                self.pending.pop_front();
            }
        }
        Ok(())
    }

    fn poll(&mut self, pci: &mut PciCore, ram: &Ram, sink: &dyn InterruptSink) -> Result<()> {
        let mut notified = 0u16;
        while let Some(mut batch) = self.backend.as_mut().and_then(|b| b.try_recv()) {
            self.in_flight -= batch.requests.len();
            self.payload_bytes -= batch.data.len();
            if batch.generation == self.generation && self.queues[batch.queue].ring.enabled {
                let q = &mut self.queues[batch.queue];
                for req in &batch.requests {
                    let (written, status) = &mut self.partial;
                    if req.status == 0 && matches!(batch.op, Op::Read | Op::GetId) {
                        *written += req.chain.write_all(ram, &batch.data)?;
                    }
                    *status = req.status.max(*status);
                    if req.more {
                        continue;
                    }
                    let (written, status) = std::mem::take(&mut self.partial);
                    req.chain.write_at_end(ram, status)?;
                    if q.ring
                        .push_used(ram, &mut q.used_idx, req.head, written as u32 + 1)?
                    {
                        notified |= 1u16 << batch.queue;
                    }
                }
            }
            if self.pool.len() < POOL_SIZE && batch.data.capacity() <= BATCH_BYTES {
                batch.requests.clear();
                self.pool.push(batch);
            }
            // A pending notification is blocked on credits. Retry only
            // after a completion releases some, not on every vCPU exit.
            if !self.pending.is_empty() && self.enabled() {
                self.dispatch(ram)?;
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
    /// The guest has to look at the size of the disk again.
    grown: bool,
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
            device_len: DEVICE_LEN as u8,
            num_queues,
            num_vectors: 1 + num_queues,
        }
    }

    pub fn new(
        slot: u8,
        disk: Disk,
        ro: bool,
        flush: FlushPolicy,
        num_queues: u32,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Self> {
        let nq = (num_queues as usize).clamp(1, bluevm_core::MAX_CPUS as usize);
        let capacity = disk.capacity() / 512;
        let backend =
            AsyncBackend::spawn(disk, ro, flush, wake).context("start virtio-blk worker")?;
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
        Self::from_backend(
            slot,
            capacity,
            ro,
            nq,
            Box::new(SyncBackend {
                disk,
                ro,
                done: VecDeque::new(),
            }),
        )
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
            grown: false,
        }
    }

    /// Whether every request that the guest announced has completed.
    pub fn idle(&self) -> bool {
        self.state.in_flight == 0 && (self.state.pending.is_empty() || !self.state.enabled())
    }

    /// Make completed writes durable. The device must be idle.
    pub fn sync(&mut self) -> Result<()> {
        ensure!(self.idle(), "block device is busy");
        let backend = self.state.backend.as_mut().context("block worker closed")?;
        backend.submit(Batch::sync())?;
        let done = backend.recv()?;
        ensure!(done.requests[0].status == 0, "could not flush the disk");
        Ok(())
    }

    pub fn save(&self) -> SavedBlock {
        SavedBlock {
            pci: self.pci.clone(),
            capacity: self.state.capacity,
            fields: self.state.save_fields(),
            queues: self
                .state
                .queues
                .iter()
                .map(|q| (q.ring, q.used_idx))
                .collect(),
        }
    }

    pub fn restore(&mut self, saved: SavedBlock, ram: &Ram) -> Result<()> {
        ensure!(
            saved.capacity <= self.state.capacity && saved.queues.len() == self.state.queues.len(),
            "saved disk mismatch"
        );
        self.grown = saved.capacity < self.state.capacity;
        self.pci.restore(saved.pci)?;
        self.state.load_fields(saved.fields);
        for (q, (ring, used_idx)) in self.state.queues.iter_mut().zip(saved.queues) {
            q.ring.restore(ring, ram)?;
            q.used_idx = used_idx;
            q.notified = ring.last;
        }
        Ok(())
    }

    /// Close the disk, but keep everything that the guest knows about it. The
    /// device must be idle and gets no requests until `attach`.
    pub fn detach(&mut self) -> Result<()> {
        ensure!(self.idle(), "block device is busy");
        let backend = self.state.backend.take().context("block worker closed")?;
        backend.close()
    }

    /// Continue with a disk that has the same contents.
    pub fn attach(
        &mut self,
        disk: Disk,
        flush: FlushPolicy,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<()> {
        ensure!(
            self.state.backend.is_none() && disk.capacity() / 512 == self.state.capacity,
            "disk mismatch"
        );
        let backend = AsyncBackend::spawn(disk, self.state.ro, flush, wake)
            .context("start virtio-blk worker")?;
        self.state.backend = Some(Box::new(backend));
        Ok(())
    }

    pub fn close(mut self) -> Result<()> {
        tracing::debug!(
            queue_pressure = self.state.pressure,
            ro = self.state.ro,
            "block submission stalls"
        );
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
        // The first poll comes after the vCPUs can receive interrupts again.
        if std::mem::take(&mut self.grown) && self.state.enabled() {
            self.pci.signal_config(&mut self.state.isr, sink);
        }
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
