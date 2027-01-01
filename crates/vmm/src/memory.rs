//! Modern Virtio 1.0 memory balloon (`1af4:1045`). It returns RAM to Windows
//! that the guest does not need at the moment.
//!
//! - **Linux reports free memory by itself.** It does not use a reported block
//!   again before it has the answer, so the answer waits until the block is gone.
//! - **To drop cached files**, the balloon grows until only a reserve is left to
//!   the guest, and then shrinks to nothing at once.
//! - **Windows cannot report.** It fills free memory with zeros in the
//!   background, so BlueVM looks for those while the guest runs. The guest has to
//!   stand still for a moment when they go.
//!
//! A thread returns the memory, because that takes too long for a vCPU.
use crate::{
    ioapic::InterruptSink,
    machine::Ram,
    pages::{self, MIN_RUN, PAGE, PIECE, Pages, join},
    pci::extract,
    state::saved,
    virtio::{
        DRIVER_OK, DescChain, DeviceSpec, FAILED, FEATURES_OK, NEEDS_RESET, NO_VECTOR, PciCore,
        PciStep, Ring, VIRTIO_F_VERSION_1, VIRTIO_RING_F_INDIRECT_DESC,
    },
};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    ops::Range,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{Receiver, Sender, channel},
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

pub const SLOT: u8 = 10;
const NOTIFY: usize = 56;
const ISR: usize = 60;
const DEVICE: usize = 64;
const DEVICE_LEN: usize = 16;

/// The guest has to wait for the answer before it takes pages out of the balloon.
const MUST_TELL_HOST: u64 = 1 << 0;
const STATISTICS: u64 = 1 << 1;
/// The guest may take pages back if it runs out of memory.
const DEFLATE_ON_OOM: u64 = 1 << 2;
const REPORTING: u64 = 1 << 5;
const OFFERED: u64 = VIRTIO_F_VERSION_1
    | VIRTIO_RING_F_INDIRECT_DESC
    | MUST_TELL_HOST
    | STATISTICS
    | DEFLATE_ON_OOM
    | REPORTING;

/// Linux reports 32 blocks at once, and does not report at all if they do not
/// fit into the queue.
const MAX_QUEUE: u16 = 128;
const INFLATE: usize = 0;
const DEFLATE: usize = 1;
const STATS: usize = 2;
/// Linux reports in queue 4, or in queue 3 if it leaves out the numbers of
/// queues that it does not use.
const QUEUES: usize = 5;
/// Page numbers in one request. Drivers send up to 1024.
const MAX_LIST: usize = 64 << 10;
/// How much memory programs in the guest can still get, in bytes.
const TAG_AVAILABLE: u16 = 6;

/// The balloon hands over memory in parts of about this size.
const BATCH: usize = 64 << 20;
/// It does not grow for less than this.
const MIN_GAIN: usize = 16 << 20;
/// What the guest keeps, besides a quarter of its RAM.
const MIN_RESERVE: usize = 512 << 20;
/// The guest does nothing for this long.
const STUCK: Duration = Duration::from_millis(if cfg!(test) { 300 } else { 3000 });
const MAX_GROWTH: Duration = Duration::from_secs(15);
const STATS_INTERVAL: Duration = Duration::from_secs(1);
/// How long Windows gets to clear the memory that it has just got back.
const CLEARING: Duration = Duration::from_millis(if cfg!(test) { 20 } else { 2000 });
/// How long the guest stands still at a time, and how long it runs in between.
const PAUSE: Duration = Duration::from_millis(100);
const REST: Duration = Duration::from_millis(if cfg!(test) { 5 } else { 500 });
/// Small enough to end a pause in time.
const PAUSE_STEP: usize = 8 << 20;

pub const NO_DRIVER: &str = "The guest has no driver for this. In Linux, it is virtio_balloon";
const NO_STATISTICS: &str = "The guest did not say how much memory it can spare";
const RESTARTED: &str = "The guest stopped or restarted first";

/// How a request to return memory is going.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum MemoryReclaim {
    #[default]
    Idle,
    Running,
    /// Bytes that Windows got back.
    Done(u64),
    Failed(String),
}

/// A request of the guest: how often the device was reset before it, its queue
/// and its descriptor.
type Request = (u64, usize, u16);

enum Job {
    /// Return this memory, and then answer the request.
    Discard(Vec<Range<usize>>, Option<Request>),
    /// Find memory that only contains zeros.
    Search,
}

enum Done {
    Discarded(Option<Request>),
    Found(Vec<Range<usize>>),
}

struct Worker {
    jobs: Option<Sender<Job>>,
    done: Receiver<Done>,
    /// How many discards have not come back.
    discards: usize,
    searching: bool,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Worker {
    fn new(pages: Arc<Pages>, wake: Arc<dyn Fn() + Send + Sync>) -> Result<Self> {
        let (jobs, todo) = channel();
        let (finished, done) = channel();
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let thread = std::thread::Builder::new()
            .name("bluevm-memory".into())
            .spawn(move || {
                for job in todo {
                    let result = match job {
                        Job::Discard(runs, request) => {
                            for run in runs {
                                // The guest does not need the contents, so
                                // nothing is wrong if they stay.
                                if let Err(error) = pages.discard(run) {
                                    tracing::warn!("{error:#}");
                                }
                            }
                            Done::Discarded(request)
                        }
                        Job::Search => Done::Found(search(&pages, &stopped)),
                    };
                    if finished.send(result).is_err() {
                        break;
                    }
                    wake();
                }
            })?;
        Ok(Self {
            jobs: Some(jobs),
            done,
            discards: 0,
            searching: false,
            stop,
            thread: Some(thread),
        })
    }

    fn discard(&mut self, mut runs: Vec<Range<usize>>, request: Option<Request>) {
        runs.sort_unstable_by_key(|run| run.start);
        self.send(Job::Discard(join(runs), request));
        self.discards += 1;
    }

    fn search(&mut self) {
        self.send(Job::Search);
        self.searching = true;
    }

    fn send(&self, job: Job) {
        let jobs = self.jobs.as_ref().expect("the worker runs until it drops");
        jobs.send(job).expect("the memory thread has panicked");
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.jobs = None;
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn search(pages: &Pages, stop: &AtomicBool) -> Vec<Range<usize>> {
    let pieces = pages.split(0..pages.ram());
    pieces
        .take_while(|_| !stop.load(Ordering::Relaxed))
        .flat_map(|piece| pages.find_zeros(piece))
        .flat_map(|run| {
            let end = run.end;
            run.step_by(PAUSE_STEP)
                .map(move |start| start..end.min(start + PAUSE_STEP))
        })
        .collect()
}

/// The pages that the guest has put into the balloon.
#[derive(Default)]
struct Balloon {
    /// A bit for each page that still takes memory on Windows.
    present: Vec<u64>,
    /// Pages that came since the last batch.
    new: usize,
    moved: Option<Instant>,
}

impl Balloon {
    fn new(ram: usize) -> Self {
        Self {
            present: vec![0; (ram / PAGE).div_ceil(64)],
            ..Self::default()
        }
    }

    fn put(&mut self, page: usize) {
        self.present[page / 64] |= 1 << (page % 64);
        self.new += 1;
    }

    fn take(&mut self, page: usize) {
        self.present[page / 64] &= !(1 << (page % 64));
    }

    /// Runs of pages that are long enough to return. They are no longer
    /// `present` then. Shorter ones stay, because their neighbors can follow.
    fn batch(&mut self) -> Vec<Range<usize>> {
        self.new = 0;
        let words = self.present.iter().enumerate().filter(|(_, w)| **w != 0);
        let pages = words.flat_map(|(i, &word)| {
            (0..64)
                .filter(move |bit| word >> bit & 1 != 0)
                .map(move |bit| i * 64 + bit)
        });
        let mut runs = join(pages.map(|page| page * PAGE..(page + 1) * PAGE));
        runs.retain(|run| run.len() >= MIN_RUN);
        for page in runs.iter().flat_map(|run| run.clone().step_by(PAGE)) {
            let page = page / PAGE;
            self.present[page / 64] &= !(1 << (page % 64));
        }
        runs
    }
}

/// What happens on request, in this order. Windows guests skip `Rest`, and only
/// they go through what follows `Shrink`.
enum Phase {
    /// Wait until the guest says how much memory it can spare.
    Ask,
    /// The balloon takes this memory, which makes the guest drop its cache.
    Grow {
        asked: Instant,
    },
    /// Return the rest of it.
    Rest,
    /// The guest gets everything back.
    Shrink,
    /// Windows clears it.
    Clear,
    Search,
    /// Return the pages that contain only zeros, in several pauses.
    Trim {
        runs: Vec<Range<usize>>,
        next: Instant,
    },
}

struct Squeeze {
    phase: Phase,
    /// When this phase began.
    since: Instant,
    before: u64,
    balloon: Balloon,
}

struct Transport {
    feature_select: u32,
    driver_select: u32,
    features: u64,
    status: u8,
    isr: u8,
    selected: u16,
    /// Each with its used index.
    queues: [(Ring, u16); QUEUES],
    /// How many pages the balloon should have, and has according to the guest.
    target: u32,
    actual: u32,
    /// The buffer in which the guest has sent statistics. It sends new ones as
    /// soon as it gets this back.
    stats: Option<u16>,
    /// What they said, if nobody has looked at it yet.
    available: Option<u64>,

    windows: bool,
    pages: Arc<Pages>,
    worker: Worker,
    resets: u64,
    /// The guest has reset the device, but some of its memory is still on the
    /// way out. It must not use that before the reset is complete.
    leaving: bool,
    /// Requests to take pages out of the balloon, which wait for the same.
    held: Vec<u16>,
    /// The guest has to look at `target` again after a restore.
    announce: bool,
    wanted: bool,
    squeeze: Option<Squeeze>,
    report: Option<MemoryReclaim>,
}

saved! {
    struct Fields of Transport {
        feature_select: u32,
        driver_select: u32,
        features: u64,
        status: u8,
        isr: u8,
        selected: u16,
        target: u32,
        actual: u32,
        stats: Option<u16>,
    }
}

#[derive(Serialize, Deserialize)]
pub struct SavedMemory {
    pci: PciCore,
    fields: Fields,
    queues: Vec<(Ring, u16)>,
}

impl Transport {
    fn reset(&mut self) {
        self.feature_select = 0;
        self.driver_select = 0;
        self.features = 0;
        self.status = 0;
        self.isr = 0;
        self.selected = 0;
        self.target = 0;
        self.actual = 0;
        self.stats = None;
        self.available = None;
        self.announce = false;
        for (ring, used) in &mut self.queues {
            ring.reset();
            *used = 0;
        }
        self.resets += 1;
        self.leaving = self.worker.discards > 0;
        self.held.clear();
        self.fail(RESTARTED);
    }

    fn enabled(&self) -> bool {
        self.status & (DRIVER_OK | FEATURES_OK | NEEDS_RESET | FAILED) == DRIVER_OK | FEATURES_OK
    }

    fn answer(
        &mut self,
        pci: &mut PciCore,
        ram: &Ram,
        queue: usize,
        head: u16,
        sink: &dyn InterruptSink,
    ) -> Result<()> {
        let (ring, used) = &mut self.queues[queue];
        if ring.push_used(ram, used, head, 0)? {
            pci.signal_queue(queue, &mut self.isr, sink);
        }
        Ok(())
    }

    fn kick(
        &mut self,
        pci: &mut PciCore,
        ram: &Ram,
        queue: usize,
        sink: &dyn InterruptSink,
    ) -> Result<()> {
        if !self.enabled() || queue >= QUEUES {
            return Ok(());
        }
        // The queue cannot hold more, so a guest cannot keep this going.
        for _ in 0..MAX_QUEUE {
            let ring = &mut self.queues[queue].0;
            let Some(head) = ring.next_head(ram)? else {
                break;
            };
            let limit = if queue <= STATS { MAX_LIST } else { ram.len };
            let chain = ring.chain(ram, head, limit)?;
            ring.advance();
            match queue {
                INFLATE | DEFLATE => {
                    self.move_pages(ram, &chain, queue == INFLATE)?;
                    if queue == DEFLATE && self.worker.discards > 0 {
                        self.held.push(head);
                    } else {
                        self.answer(pci, ram, queue, head, sink)?;
                    }
                }
                STATS => {
                    ensure!(self.stats.is_none(), "unexpected statistics");
                    self.stats = Some(head);
                    self.available = available(&chain.read_all(ram)?, ram.len);
                }
                _ => {
                    let runs = reported(ram, &chain)?;
                    let request = (self.resets, queue, head);
                    self.worker.discard(runs, Some(request));
                }
            }
        }
        Ok(())
    }

    /// The guest puts pages into the balloon or takes them out. The driver for
    /// Windows sends numbers of 64 bits, so page 0 follows each page. That does
    /// no harm, because nothing returns single pages.
    fn move_pages(&mut self, ram: &Ram, chain: &DescChain, inflate: bool) -> Result<()> {
        let list = chain.read_all(ram)?;
        ensure!(
            list.len().is_multiple_of(4) && chain.writable_len() == 0,
            "invalid list of pages"
        );
        // Nobody asked for pages that come at another time.
        let Some(squeeze) = &mut self.squeeze else {
            return Ok(());
        };
        for page in list.as_chunks::<4>().0 {
            let address = u64::from(u32::from_le_bytes(*page)) * PAGE as u64;
            let Ok(offset) = ram.offset(address, PAGE) else {
                continue;
            };
            if inflate {
                squeeze.balloon.put(offset / PAGE);
            } else {
                squeeze.balloon.take(offset / PAGE);
            }
        }
        squeeze.balloon.moved = Some(Instant::now());
        Ok(())
    }

    /// Take over what the thread has done.
    fn poll(&mut self, pci: &mut PciCore, ram: &Ram, sink: &dyn InterruptSink) -> Result<()> {
        if self.worker.discards == 0 && !self.worker.searching {
            return Ok(());
        }
        while let Ok(done) = self.worker.done.try_recv() {
            match done {
                Done::Discarded(request) => {
                    self.worker.discards -= 1;
                    if let Some((resets, queue, head)) = request
                        && resets == self.resets
                    {
                        self.answer(pci, ram, queue, head, sink)?;
                    }
                }
                Done::Found(runs) => {
                    self.worker.searching = false;
                    if let Some(squeeze) = &mut self.squeeze
                        && matches!(squeeze.phase, Phase::Search)
                    {
                        let next = Instant::now();
                        squeeze.phase = Phase::Trim { runs, next };
                    }
                }
            }
        }
        if self.worker.discards == 0 {
            self.leaving = false;
            for head in std::mem::take(&mut self.held) {
                self.answer(pci, ram, DEFLATE, head, sink)?;
            }
        }
        Ok(())
    }

    fn set_target(&mut self, pci: &mut PciCore, pages: usize, sink: &dyn InterruptSink) {
        self.target = pages as u32;
        pci.signal_config(&mut self.isr, sink);
    }

    fn ask(&mut self, pci: &mut PciCore, ram: &Ram, sink: &dyn InterruptSink) -> Result<()> {
        self.available = None;
        match self.stats.take() {
            Some(head) => self.answer(pci, ram, STATS, head, sink),
            None => Ok(()),
        }
    }

    fn fail(&mut self, reason: &str) {
        if self.squeeze.take().is_some() {
            tracing::warn!(reason, "cannot return memory");
            self.report = Some(MemoryReclaim::Failed(reason.into()));
        }
    }

    fn start(&mut self, pci: &mut PciCore, ram: &Ram, sink: &dyn InterruptSink) -> Result<()> {
        self.squeeze = Some(Squeeze {
            phase: Phase::Ask,
            since: Instant::now(),
            before: pages::in_use(),
            balloon: Balloon::new(ram.len),
        });
        if self.enabled() {
            return self.ask(pci, ram, sink);
        }
        if self.windows {
            // What is zero already can go without the driver.
            self.enter(Phase::Clear);
        } else {
            self.fail(NO_DRIVER);
        }
        Ok(())
    }

    fn enter(&mut self, phase: Phase) {
        if let Some(squeeze) = &mut self.squeeze {
            squeeze.phase = phase;
            squeeze.since = Instant::now();
            squeeze.balloon.moved = None;
        }
    }

    fn finish(&mut self) {
        if let Some(squeeze) = self.squeeze.take() {
            let after = pages::in_use();
            let bytes = squeeze.before.saturating_sub(after);
            tracing::info!(bytes, after, "returned memory to Windows");
            self.report = Some(MemoryReclaim::Done(bytes));
        }
    }

    /// Go on with the request to return memory. Returns whether the guest has to
    /// stop for `Memory::trim`.
    fn step(&mut self, pci: &mut PciCore, ram: &Ram, sink: &dyn InterruptSink) -> Result<bool> {
        if self.announce && self.enabled() {
            self.announce = false;
            pci.signal_config(&mut self.isr, sink);
        }
        if std::mem::take(&mut self.wanted) && self.squeeze.is_none() {
            self.start(pci, ram, sink)?;
        }
        let Some(squeeze) = &mut self.squeeze else {
            return Ok(false);
        };
        let now = Instant::now();
        let elapsed = now - squeeze.since;
        let balloon = &mut squeeze.balloon;
        let stuck = now - balloon.moved.unwrap_or(squeeze.since) >= STUCK;
        let reserve = (ram.len / 4).max(MIN_RESERVE) as u64;
        match &mut squeeze.phase {
            Phase::Ask => match self.available.take() {
                Some(available) => {
                    let gain = available.saturating_sub(reserve) as usize;
                    tracing::debug!(available, reserve, gain, "the guest can spare memory");
                    if gain < MIN_GAIN {
                        self.enter(Phase::Shrink);
                    } else {
                        self.set_target(pci, gain / PAGE, sink);
                        self.enter(Phase::Grow { asked: now });
                    }
                }
                None if elapsed < STUCK => (),
                None if self.windows => self.enter(Phase::Clear),
                None => self.fail(NO_STATISTICS),
            },
            Phase::Grow { asked } => {
                // Something in the guest needs the memory after all.
                let short = self.available.is_some_and(|bytes| bytes < reserve / 2);
                let full = self.actual >= self.target;
                if full || stuck || short || elapsed >= MAX_GROWTH {
                    tracing::debug!(pages = self.actual, stuck, short, ?elapsed, "balloon");
                    self.enter(Phase::Rest);
                    return Ok(false);
                }
                let ask = now - *asked >= STATS_INTERVAL;
                if ask {
                    *asked = now;
                }
                // Windows would clear these pages later, which gives them
                // memory again.
                if !self.windows && balloon.new * PAGE >= BATCH && self.worker.discards == 0 {
                    self.worker.discard(balloon.batch(), None);
                }
                if ask {
                    self.ask(pci, ram, sink)?;
                }
            }
            Phase::Rest => {
                if self.worker.discards == 0 {
                    let runs = match self.windows {
                        true => Vec::new(),
                        false => balloon.batch(),
                    };
                    if runs.is_empty() {
                        self.set_target(pci, 0, sink);
                        self.enter(Phase::Shrink);
                    } else {
                        self.worker.discard(runs, None);
                    }
                }
            }
            Phase::Shrink => {
                if self.actual == 0 || stuck {
                    if self.windows {
                        self.enter(Phase::Clear);
                    } else {
                        self.finish();
                    }
                }
            }
            Phase::Clear => {
                if elapsed >= CLEARING {
                    self.worker.search();
                    self.enter(Phase::Search);
                }
            }
            Phase::Search => (),
            Phase::Trim { runs, next } => {
                if runs.is_empty() {
                    self.finish();
                } else {
                    return Ok(now >= *next);
                }
            }
        }
        Ok(false)
    }

    fn device_config(&self) -> [u8; DEVICE_LEN] {
        let mut config = [0; DEVICE_LEN];
        config[..4].copy_from_slice(&self.target.to_le_bytes());
        config[4..8].copy_from_slice(&self.actual.to_le_bytes());
        config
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
        let selected = usize::from(self.selected);
        if let Some(v) = write {
            match (off, width) {
                (0, 4) => self.feature_select = v,
                (8, 4) => self.driver_select = v,
                (12, 4) if self.driver_select < 2 && self.status & FEATURES_OK == 0 => {
                    let shift = 32 * self.driver_select;
                    self.features = ((self.features & !(0xffff_ffffu64 << shift))
                        | (u64::from(v) << shift))
                        & OFFERED;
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
                    // Linux sends its first statistics before it is ready.
                    for queue in 0..QUEUES {
                        self.kick(pci, ram, queue, sink)?;
                    }
                }
                (22, 2) => self.selected = v as u16,
                (26, 2) if selected < QUEUES => {
                    pci.set_queue_vector(selected, v as u16);
                }
                (NOTIFY, 2) => self.kick(pci, ram, v as usize, sink)?,
                (off, 4) if off == DEVICE + 4 => self.actual = v,
                _ => {
                    if let Some((ring, _)) = self.queues.get_mut(selected)
                        && !ring.enabled
                    {
                        match (off, width) {
                            (24, 2) => ring.size = v as u16,
                            (28, 2) if v == 1 => ring.enable(ram)?,
                            (32 | 36 | 40 | 44 | 48 | 52, 4) => {
                                let addr = match off {
                                    32 | 36 => &mut ring.desc,
                                    40 | 44 => &mut ring.avail,
                                    _ => &mut ring.used,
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
        let ring = self.queues.get(selected).map(|(ring, _)| ring);
        Ok(match off {
            0 => self.feature_select,
            4 if self.feature_select < 2 => (OFFERED >> (32 * self.feature_select)) as u32,
            8 => self.driver_select,
            12 if self.driver_select < 2 => (self.features >> (32 * self.driver_select)) as u32,
            16 => u32::from(pci.config_vector),
            18 => QUEUES as u32,
            20 => u32::from(self.status) | u32::from(self.leaving),
            22 => u32::from(self.selected),
            24 => ring.map_or(0, |r| u32::from(r.size)),
            26 => {
                let vector = pci.queue_vectors.get(selected).copied();
                vector.unwrap_or(NO_VECTOR).into()
            }
            28 => ring.map_or(0, |r| u32::from(r.enabled)),
            32 | 36 | 40 | 44 | 48 | 52 => ring.map_or(0, |r| {
                let addr = match off {
                    32 | 36 => r.desc,
                    40 | 44 => r.avail,
                    _ => r.used,
                };
                (addr >> (8 * (off % 8))) as u32
            }),
            ISR => u32::from(std::mem::take(&mut self.isr)),
            DEVICE.. => extract(&self.device_config(), off - DEVICE, width),
            _ => 0,
        })
    }
}

/// How many bytes the guest can spare, if it says something plausible. Each
/// entry has a tag and a value.
fn available(statistics: &[u8], ram: usize) -> Option<u64> {
    let entries = statistics.as_chunks::<10>().0;
    entries.iter().find_map(|&[t0, t1, value @ ..]| {
        let value = u64::from_le_bytes(value);
        (u16::from_le_bytes([t0, t1]) == TAG_AVAILABLE && value <= ram as u64).then_some(value)
    })
}

/// The blocks that the guest does not use.
fn reported(ram: &Ram, chain: &DescChain) -> Result<Vec<Range<usize>>> {
    ensure!(chain.readable_len() == 0, "invalid report of free memory");
    let mut runs = Vec::with_capacity(chain.descs.len());
    for block in &chain.descs {
        let start = ram.offset(block.addr, block.len)?;
        // Only whole pages can go.
        let end = (start + block.len) / PAGE * PAGE;
        let start = start.next_multiple_of(PAGE);
        if start < end {
            runs.push(start..end);
        }
    }
    Ok(runs)
}

pub struct Memory {
    pci: PciCore,
    state: Transport,
}

impl Memory {
    pub fn new(ram: &Ram, windows: bool, wake: Arc<dyn Fn() + Send + Sync>) -> Result<Self> {
        const { assert!(BATCH <= PIECE && PAUSE_STEP <= PIECE) };
        let pci = PciCore::new(DeviceSpec {
            slot: SLOT,
            device_id: 0x1045,
            subsystem_id: 0x0005,
            class: 0,
            subclass: 0xff,
            notify_off: NOTIFY,
            notify_len: 4,
            isr_off: ISR,
            device_off: DEVICE,
            device_len: DEVICE_LEN as u8,
            num_queues: QUEUES,
            num_vectors: 1 + QUEUES,
        });
        let pages = ram.pages().clone();
        let state = Transport {
            feature_select: 0,
            driver_select: 0,
            features: 0,
            status: 0,
            isr: 0,
            selected: 0,
            queues: [(Ring::new(MAX_QUEUE), 0); QUEUES],
            target: 0,
            actual: 0,
            stats: None,
            available: None,
            windows,
            worker: Worker::new(pages.clone(), wake)?,
            pages,
            resets: 0,
            leaving: false,
            held: Vec::new(),
            announce: false,
            wanted: false,
            squeeze: None,
            report: None,
        };
        Ok(Self { pci, state })
    }

    /// Whether no memory is on its way to Windows, and nobody reads it.
    pub fn idle(&self) -> bool {
        self.state.worker.discards == 0 && !self.state.worker.searching
    }

    pub fn save(&self) -> SavedMemory {
        SavedMemory {
            pci: self.pci.clone(),
            fields: self.state.save_fields(),
            queues: self.state.queues.to_vec(),
        }
    }

    pub fn restore(&mut self, saved: SavedMemory, ram: &Ram) -> Result<()> {
        let state = &mut self.state;
        ensure!(saved.queues.len() == QUEUES, "saved memory device mismatch");
        self.pci.restore(saved.pci)?;
        state.load_fields(saved.fields);
        for ((ring, used), saved) in state.queues.iter_mut().zip(saved.queues) {
            ring.restore(saved.0, ram)?;
            *used = saved.1;
        }
        // The guest gets back what is in the balloon.
        state.announce = state.target != 0 || state.actual != 0;
        state.target = 0;
        Ok(())
    }

    /// Return as much memory as the guest can do without. `take_report` tells
    /// how it went.
    pub fn reclaim(&mut self) {
        self.state.wanted = true;
    }

    pub fn take_report(&mut self) -> Option<MemoryReclaim> {
        self.state.report.take()
    }

    /// Handle answers of the thread.
    pub fn poll(&mut self, ram: &Ram, sink: &dyn InterruptSink) {
        let result = self.state.poll(&mut self.pci, ram, sink);
        self.check(result, sink);
    }

    /// Go on with `reclaim` while the guest runs. Returns whether it has to stop
    /// for `trim`.
    pub fn step(&mut self, ram: &Ram, sink: &dyn InterruptSink) -> bool {
        let result = self.state.step(&mut self.pci, ram, sink);
        self.check(result, sink).unwrap_or(false)
    }

    /// Return memory that contains only zeros. No vCPU may run.
    pub fn trim(&mut self) {
        let Some(squeeze) = &mut self.state.squeeze else {
            return;
        };
        if let Phase::Trim { runs, next } = &mut squeeze.phase {
            let began = Instant::now();
            let bytes = self.state.pages.discard_zeros(runs, began + PAUSE);
            let elapsed = began.elapsed();
            tracing::debug!(bytes, ?elapsed, left = runs.len(), "paused the guest");
            *next = Instant::now() + REST;
        }
    }

    fn check<T>(&mut self, result: Result<T>, sink: &dyn InterruptSink) -> Option<T> {
        result
            .inspect_err(|error| {
                tracing::warn!(%error, "disabling invalid memory device");
                self.state.status |= NEEDS_RESET;
                self.state.fail("The guest sent an invalid request");
                self.pci.signal_config(&mut self.state.isr, sink);
            })
            .ok()
    }

    pub fn irq_line(&self) -> u8 {
        self.pci.irq_line()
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
        let result = self
            .state
            .access(&mut self.pci, ram, off, width, write, sink);
        self.check(result, sink).unwrap_or(0)
    }
}

#[cfg(test)]
#[path = "memory_tests.rs"]
mod tests;
