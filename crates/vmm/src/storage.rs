//! A thread that reads and writes a disk for an emulated device, so that disk
//! I/O and flushes never block vCPU threads.
use crate::virtio::DescChain;
use anyhow::{Context, Result, bail};
use bluevm_core::Disk;
#[cfg(test)]
use std::collections::VecDeque;
use std::{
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
pub const CHANNEL_CAPACITY: usize = 256;
pub const S_IOERR: u8 = 1;

pub const BATCH_COUNT: usize = 32;
pub const BATCH_BYTES: usize = 1 << 20;
pub const IN_FLIGHT_BYTES: usize = 64 << 20;
pub const POOL_SIZE: usize = 8;
// Sync deferred flushes once no request has arrived for this long. A sync holds
// up later requests, and an installer's writes can pause for several seconds.
pub const IDLE_SYNC: Duration = Duration::from_secs(30);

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
pub enum Op {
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

pub struct Request {
    pub head: u16,
    pub chain: DescChain,
    pub offset: u64,
    /// Payload in guest memory.
    pub len: usize,
    /// Bytes to discard or zero. They have no payload.
    pub span: u64,
    pub status: u8,
    /// Another part of the same request follows.
    pub more: bool,
}

// Only RAW writes can share a batch. All other operations travel alone.
// The worker owns the payload until it returns the entire batch to the device.
pub struct Batch {
    pub generation: u64,
    pub queue: usize,
    pub op: Op,
    pub requests: Vec<Request>,
    pub data: Vec<u8>,
}

impl Batch {
    pub fn new() -> Self {
        Self {
            generation: 0,
            queue: 0,
            op: Op::Invalid,
            requests: Vec::new(),
            data: Vec::new(),
        }
    }

    pub fn execute(&mut self, disk: &Disk, ro: bool, flush: FlushPolicy, stats: &mut Stats) {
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

    pub fn sync() -> Self {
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

    pub fn write_runs(
        &mut self,
        stats: &mut Stats,
        mut write: impl FnMut(u64, &[u8]) -> Result<()>,
    ) {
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
pub struct Stats {
    pub timing: bool,
    pub requests: u64,
    pub host_writes: u64,
    pub merged: u64,
    /// Bytes discarded or zeroed without writing them.
    pub punched: u64,
    pub wakeups: u64,
    pub flushes: u64,
    pub flush_time: Duration,
    pub deferred: u64,
    // A deferred flush has been acknowledged but not yet performed.
    pub owed: bool,
}

impl Stats {
    pub fn flush(&mut self, disk: &Disk) -> Result<()> {
        let start = self.timing.then(std::time::Instant::now);
        let result = disk.flush();
        self.flushes += 1;
        if let Some(start) = start {
            self.flush_time += start.elapsed();
        }
        result
    }
}

pub trait BlockBackend: Send {
    fn batch_writes(&self) -> bool;
    fn submit(&mut self, batch: Batch) -> Result<()>;
    fn try_recv(&mut self) -> Option<Batch>;
    /// Wait for a completion. Only call this with a batch in flight.
    fn recv(&mut self) -> Result<Batch>;
    fn close(self: Box<Self>) -> Result<()>;
}

pub struct AsyncBackend {
    pub raw: bool,
    pub cmd_tx: Option<SyncSender<Batch>>,
    pub done_rx: Receiver<Batch>,
    pub worker: Option<JoinHandle<Result<()>>>,
}

impl AsyncBackend {
    pub fn spawn(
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

    pub fn finish(&mut self) -> Result<()> {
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
pub struct SyncBackend {
    pub disk: Disk,
    pub ro: bool,
    pub done: VecDeque<Batch>,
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
