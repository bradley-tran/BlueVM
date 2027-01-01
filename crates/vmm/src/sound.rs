//! Modern virtio-snd device (`1af4:1059`) with MSI-X and level INTx fallback.
//! Exposes one playback PCM stream, and one capture stream in a VM with a
//! microphone.
use crate::{
    ioapic::InterruptSink,
    machine::Ram,
    pci::extract,
    record::Recorder,
    state::saved,
    virtio::{DeviceSpec, NO_VECTOR, PciCore, PciStep},
};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

pub const SLOT: u8 = 5;

const VERSION_1: u64 = 1 << 32;
const FEATURES_OK: u8 = 8;
const DRIVER_OK: u8 = 4;
const NEEDS_RESET: u8 = 64;
const FAILED: u8 = 128;
const MAX_QUEUE: u16 = 128;
const NUM_QUEUES: usize = 4;
const CONTROLQ: usize = 0;
const EVENTQ: usize = 1;
const TXQ: usize = 2;
const RXQ: usize = 3;

const NOTIFY: usize = 56;
const ISR: usize = 64;
const DEVICE: usize = 68;
const DEVICE_LEN: usize = 16;
#[cfg(test)]
const PCI_CFG: usize = 0x84;

const R_PCM_INFO: u32 = 0x0100;
const R_PCM_SET_PARAMS: u32 = 0x0101;
const R_PCM_PREPARE: u32 = 0x0102;
const R_PCM_RELEASE: u32 = 0x0103;
const R_PCM_START: u32 = 0x0104;
const R_PCM_STOP: u32 = 0x0105;
const R_CHMAP_INFO: u32 = 0x0200;

const S_OK: u32 = 0x8000;
const S_BAD_MSG: u32 = 0x8001;
const S_NOT_SUPP: u32 = 0x8002;
const S_IO_ERR: u32 = 0x8003;

const D_OUTPUT: u8 = 0;
const D_INPUT: u8 = 1;
const CHMAP_MONO: u8 = 2;
const CHMAP_FL: u8 = 3;
const CHMAP_FR: u8 = 4;

const FMT_S16: u8 = 5;
const FMT_S32: u8 = 17;
const FMT_FLOAT: u8 = 19;
const SUPPORTED_FORMATS: u64 = (1 << FMT_S16) | (1 << FMT_S32) | (1 << FMT_FLOAT);
const SUPPORTED_RATES: u64 = 0x1ffe; // bits 1..=12 (8000..=192000 Hz)

const MAX_BUFFER_BYTES: u32 = 4 * 1024 * 1024;
const MAX_CTL_READ: usize = 256;
const MAX_CTL_WRITE: usize = 4096;
const MAX_TX_READ: usize = 1024 * 1024;
const MAX_TX_WRITE: usize = 256;

/// The most that a recording catches up after the host did not run the device.
const MAX_STEP: Duration = Duration::from_millis(100);

const PCM_INFO_SIZE: usize = 32;
const CHMAP_INFO_SIZE: usize = 24;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum SampleFormat {
    S16,
    S32,
    Float,
}

impl SampleFormat {
    pub(crate) fn from_virtio(code: u8) -> Option<Self> {
        match code {
            FMT_S16 => Some(Self::S16),
            FMT_S32 => Some(Self::S32),
            FMT_FLOAT => Some(Self::Float),
            _ => None,
        }
    }

    pub(crate) fn bytes(self) -> usize {
        match self {
            Self::S16 => 2,
            Self::S32 | Self::Float => 4,
        }
    }

    pub(crate) fn bits(self) -> u16 {
        (self.bytes() * 8) as u16
    }
}

fn rate_hz(code: u8) -> Option<u32> {
    Some(match code {
        1 => 8_000,
        2 => 11_025,
        3 => 16_000,
        4 => 22_050,
        5 => 32_000,
        6 => 44_100,
        7 => 48_000,
        8 => 64_000,
        9 => 88_200,
        10 => 96_000,
        11 => 176_400,
        12 => 192_000,
        _ => return None,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct StreamParams {
    pub(crate) format: SampleFormat,
    pub(crate) rate_hz: u32,
    pub(crate) channels: u8,
    pub(crate) buffer_bytes: u32,
    pub(crate) period_bytes: u32,
}

impl StreamParams {
    pub(crate) fn frame_bytes(self) -> usize {
        usize::from(self.channels) * self.format.bytes()
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum AudioCmd {
    Prepare {
        generation: u64,
        params: StreamParams,
    },
    Start {
        generation: u64,
    },
    Stop {
        generation: u64,
    },
    Release {
        generation: u64,
    },
    Write {
        generation: u64,
        seq: u64,
        pcm: Vec<u8>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AudioDone {
    pub(crate) generation: u64,
    pub(crate) seq: u64,
    pub(crate) latency_bytes: u32,
}

pub(crate) trait AudioBackend: Send {
    fn send(&mut self, cmd: AudioCmd);
    fn try_recv(&mut self) -> Option<AudioDone>;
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

/// Write to the parts of a buffer, from this position on.
fn write_at(ram: &Ram, segs: &[(u64, usize)], mut at: usize, mut data: &[u8]) -> Result<()> {
    for &(addr, len) in segs {
        let skipped = at.min(len);
        at -= skipped;
        let part;
        (part, data) = data.split_at(data.len().min(len - skipped));
        ram.put(addr + skipped as u64, part)?;
    }
    Ok(())
}

#[derive(Clone, Copy, Serialize, Deserialize)]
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
            "invalid sound queue size"
        );
        let n = usize::from(self.size);
        for (base, align, len) in [
            (self.desc, 16, 16 * n),
            (self.avail, 2, 6 + 2 * n),
            (self.used, 4, 6 + 8 * n),
        ] {
            ensure!(base.is_multiple_of(align), "misaligned sound ring");
            ram.check_range(base, len)?;
        }
        self.enabled = true;
        Ok(())
    }

    fn available(&self, ram: &Ram) -> Result<u16> {
        ensure!(self.enabled, "queue disabled");
        let n = ram.load_index(self.avail + 2)?.wrapping_sub(self.last);
        ensure!(n <= self.size, "sound queue overflow");
        Ok(n)
    }

    fn slot(&self, i: u16) -> u64 {
        u64::from(self.last.wrapping_add(i) % self.size)
    }

    fn next_head(&self, ram: &Ram, offset: u16) -> Result<u16> {
        let head = u16::from_le_bytes(ram.read(self.avail + 4 + 2 * self.slot(offset))?);
        ensure!(head < self.size, "bad sound descriptor head");
        Ok(head)
    }

    fn chain(&self, ram: &Ram, head: u16, max_read: usize, max_write: usize) -> Result<Chain> {
        let mut index = head;
        let mut count = 0usize;
        let mut seen_write = false;
        let mut read = Vec::new();
        let mut write = Vec::new();
        let mut write_total = 0usize;
        loop {
            ensure!(
                index < self.size && count < usize::from(self.size),
                "invalid sound descriptor chain"
            );
            count += 1;
            let d = self.desc + 16 * u64::from(index);
            let addr = u64::from_le_bytes(ram.read(d)?);
            let len = u32::from_le_bytes(ram.read(d + 8)?) as usize;
            let flags = u16::from_le_bytes(ram.read(d + 12)?);
            ensure!(flags & !3 == 0, "unsupported sound descriptor flags");
            ram.check_range(addr, len)?;
            if flags & 2 != 0 {
                seen_write = true;
                write_total = write_total
                    .checked_add(len)
                    .filter(|&n| n <= max_write)
                    .ok_or_else(|| anyhow::anyhow!("oversized sound write chain"))?;
                write.push((addr, len));
            } else {
                ensure!(!seen_write, "readable descriptor after writable");
                let start = read.len();
                let end = start
                    .checked_add(len)
                    .filter(|&n| n <= max_read)
                    .ok_or_else(|| anyhow::anyhow!("oversized sound read chain"))?;
                read.resize(end, 0);
                ram.get(addr, &mut read[start..end])?;
            }
            if flags & 1 == 0 {
                return Ok(Chain { read, write });
            }
            index = u16::from_le_bytes(ram.read(d + 14)?);
        }
    }

    fn complete(&mut self, ram: &Ram, id: u16, written: u32) -> Result<()> {
        let slot = self.used + 4 + 8 * self.slot(0);
        ram.put(slot, &u32::from(id).to_le_bytes())?;
        ram.put(slot + 4, &written.to_le_bytes())?;
        self.last = self.last.wrapping_add(1);
        Ok(())
    }

    fn publish(&self, ram: &Ram) -> Result<bool> {
        crate::virtio::publish(ram, self.used, self.avail, self.last)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum StreamState {
    Idle,
    Prepared,
    Started,
    Stopped,
}

/// What the guest knows about its recording.
#[derive(Clone, Copy, Serialize, Deserialize)]
struct Capture {
    params: Option<StreamParams>,
    state: StreamState,
    /// Bytes of sound that the first buffer in the queue already has.
    filled: usize,
}

impl Default for Capture {
    fn default() -> Self {
        Self {
            params: None,
            state: StreamState::Idle,
            filled: 0,
        }
    }
}

struct PendingTx {
    seq: u64,
    head: u16,
    status_segs: Vec<(u64, usize)>,
}

struct Transport {
    feature_select: u32,
    driver_select: u32,
    features: u64,
    status: u8,
    isr: u8,
    selected: u16,
    queues: [Ring; NUM_QUEUES],
    params: Option<StreamParams>,
    stream_state: StreamState,
    generation: u64,
    next_seq: u64,
    pending_tx: VecDeque<PendingTx>,
    tx_avail_cursor: u16,
    backend: Box<dyn AudioBackend>,
    capture: Capture,
    /// Missing without a microphone. The guest then sees no capture stream.
    recorder: Option<Recorder>,
    /// The last look at the host's clock while the guest records.
    clock: Option<Instant>,
    /// Bytes that should have been recorded by now.
    due: f64,
}

saved! {
    struct Fields of Transport {
        feature_select: u32,
        driver_select: u32,
        features: u64,
        status: u8,
        isr: u8,
        selected: u16,
        queues: [Ring; NUM_QUEUES],
        params: Option<StreamParams>,
        stream_state: StreamState,
        #[serde(default)]
        capture: Capture,
    }
}

#[derive(Serialize, Deserialize)]
pub struct SavedSound {
    pci: PciCore,
    fields: Fields,
}

impl Transport {
    fn new(backend: Box<dyn AudioBackend>, recorder: Option<Recorder>) -> Self {
        Self {
            feature_select: 0,
            driver_select: 0,
            features: 0,
            status: 0,
            isr: 0,
            selected: 0,
            queues: [Ring::default(); NUM_QUEUES],
            params: None,
            stream_state: StreamState::Idle,
            generation: 0,
            next_seq: 0,
            pending_tx: VecDeque::new(),
            tx_avail_cursor: 0,
            backend,
            capture: Capture::default(),
            recorder,
            clock: None,
            due: 0.,
        }
    }

    fn reset(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.backend.send(AudioCmd::Release {
            generation: self.generation,
        });
        self.feature_select = 0;
        self.driver_select = 0;
        self.features = 0;
        self.status = 0;
        self.isr = 0;
        self.selected = 0;
        self.queues = [Ring::default(); NUM_QUEUES];
        self.params = None;
        self.stream_state = StreamState::Idle;
        self.pending_tx.clear();
        self.tx_avail_cursor = 0;
        self.capture = Capture::default();
    }

    fn enabled(&self) -> bool {
        self.status & (DRIVER_OK | FEATURES_OK | NEEDS_RESET | FAILED) == DRIVER_OK | FEATURES_OK
            && self.queues.iter().all(|q| q.enabled)
    }

    /// The playback, and the recording in a VM with a microphone.
    fn streams(&self) -> u32 {
        1 + u32::from(self.recorder.is_some())
    }

    fn stream(&mut self, id: u32) -> Option<(&mut Option<StreamParams>, &mut StreamState)> {
        match id {
            0 => Some((&mut self.params, &mut self.stream_state)),
            1 if self.recorder.is_some() => {
                Some((&mut self.capture.params, &mut self.capture.state))
            }
            _ => None,
        }
    }

    fn device_config(&self) -> [u8; DEVICE_LEN] {
        let mut cfg = [0u8; DEVICE_LEN];
        cfg[0..4].copy_from_slice(&0u32.to_le_bytes()); // jacks
        cfg[4..8].copy_from_slice(&self.streams().to_le_bytes());
        cfg[8..12].copy_from_slice(&(2 * self.streams()).to_le_bytes()); // chmaps
        cfg[12..16].copy_from_slice(&0u32.to_le_bytes()); // controls
        cfg
    }

    fn u32_at(bytes: &[u8], off: usize) -> u32 {
        u32::from_le_bytes(bytes[off..off + 4].try_into().unwrap())
    }

    fn pcm_info(id: u32) -> [u8; PCM_INFO_SIZE] {
        let mut out = [0u8; PCM_INFO_SIZE];
        out[0..4].copy_from_slice(&0u32.to_le_bytes()); // hda_fn_nid
        out[4..8].copy_from_slice(&0u32.to_le_bytes()); // features
        out[8..16].copy_from_slice(&SUPPORTED_FORMATS.to_le_bytes());
        out[16..24].copy_from_slice(&SUPPORTED_RATES.to_le_bytes());
        out[24] = [D_OUTPUT, D_INPUT][id as usize];
        out[25] = 1; // channels_min
        out[26] = 2; // channels_max
        out
    }

    fn chmap_info(id: u32) -> [u8; CHMAP_INFO_SIZE] {
        let mut out = [0u8; CHMAP_INFO_SIZE];
        out[0..4].copy_from_slice(&0u32.to_le_bytes()); // hda_fn_nid
        out[4] = [D_OUTPUT, D_INPUT][id as usize / 2];
        if id.is_multiple_of(2) {
            out[5] = 1;
            out[6] = CHMAP_MONO;
        } else {
            out[5] = 2;
            out[6] = CHMAP_FL;
            out[7] = CHMAP_FR;
        }
        out
    }

    fn query_info(
        req: &[u8],
        total: u32,
        item_size: usize,
        mut fill: impl FnMut(u32, &mut Vec<u8>),
        write_len: usize,
    ) -> Vec<u8> {
        if req.len() != 16 {
            return S_BAD_MSG.to_le_bytes().to_vec();
        }
        let start = Self::u32_at(req, 4);
        let count = Self::u32_at(req, 8);
        let size = Self::u32_at(req, 12) as usize;
        let Some(end) = start.checked_add(count) else {
            return S_BAD_MSG.to_le_bytes().to_vec();
        };
        if count == 0 || end > total || size != item_size {
            return S_BAD_MSG.to_le_bytes().to_vec();
        }
        let needed = 4 + count as usize * item_size;
        if write_len < needed {
            return S_BAD_MSG.to_le_bytes().to_vec();
        }
        let mut resp = Vec::with_capacity(needed);
        resp.extend_from_slice(&S_OK.to_le_bytes());
        for id in start..end {
            fill(id, &mut resp);
        }
        resp
    }

    fn set_params(&mut self, req: &[u8]) -> u32 {
        if req.len() != 24 {
            return S_BAD_MSG;
        }
        let stream_id = Self::u32_at(req, 4);
        let buffer_bytes = Self::u32_at(req, 8);
        let period_bytes = Self::u32_at(req, 12);
        let features = Self::u32_at(req, 16);
        let channels = req[20];
        let format_code = req[21];
        let rate_code = req[22];
        let Some((stream_params, state)) = self.stream(stream_id) else {
            return S_BAD_MSG;
        };
        if features != 0
            || !(1..=2).contains(&channels)
            || !matches!(state, StreamState::Idle | StreamState::Prepared)
        {
            return S_BAD_MSG;
        }
        let (Some(format), Some(rate_hz)) =
            (SampleFormat::from_virtio(format_code), rate_hz(rate_code))
        else {
            return S_NOT_SUPP;
        };
        let params = StreamParams {
            format,
            rate_hz,
            channels,
            buffer_bytes,
            period_bytes,
        };
        let frame = params.frame_bytes();
        if period_bytes == 0
            || buffer_bytes < period_bytes
            || buffer_bytes > MAX_BUFFER_BYTES
            || !(period_bytes as usize).is_multiple_of(frame)
            || !(buffer_bytes as usize).is_multiple_of(frame)
        {
            return S_BAD_MSG;
        }
        *stream_params = Some(params);
        *state = StreamState::Idle;
        S_OK
    }

    /// Prepare, start, stop or release a stream.
    fn change_stream(
        &mut self,
        code: u32,
        req: &[u8],
        pci: &mut PciCore,
        ram: &Ram,
        sink: &dyn InterruptSink,
    ) -> Result<u32> {
        use StreamState::*;
        let generation = self.generation;
        if req.len() != 8 {
            return Ok(S_BAD_MSG);
        }
        let id = Self::u32_at(req, 4);
        let Some((params, state)) = self.stream(id) else {
            return Ok(S_BAD_MSG);
        };
        let (next, command) = match (code, *state, *params) {
            (R_PCM_PREPARE, Idle | Prepared, Some(params)) => {
                (Prepared, AudioCmd::Prepare { generation, params })
            }
            (R_PCM_START, Prepared | Stopped, _) => (Started, AudioCmd::Start { generation }),
            (R_PCM_STOP, Started, _) => (Stopped, AudioCmd::Stop { generation }),
            (R_PCM_RELEASE, ..) => {
                let generation = generation.wrapping_add(1);
                (Idle, AudioCmd::Release { generation })
            }
            _ => return Ok(S_BAD_MSG),
        };
        *state = next;
        // The guest gets all buffers back before the answer to a release.
        match (id, next) {
            (0, Idle) => {
                self.generation = generation.wrapping_add(1);
                self.backend.send(command);
                self.flush_tx(pci, ram, sink)?;
            }
            (0, _) => self.backend.send(command),
            (_, Idle) => self.return_rx(pci, ram, sink)?,
            _ => (),
        }
        Ok(S_OK)
    }

    fn flush_tx(&mut self, pci: &mut PciCore, ram: &Ram, sink: &dyn InterruptSink) -> Result<()> {
        if self.pending_tx.is_empty() {
            return Ok(());
        }
        let mut status = [0u8; 8];
        status[0..4].copy_from_slice(&S_OK.to_le_bytes());
        let q = &mut self.queues[TXQ];
        while let Some(pending) = self.pending_tx.pop_front() {
            let written = write_out(ram, &pending.status_segs, &status)? as u32;
            q.complete(ram, pending.head, written)?;
        }
        if q.publish(ram)? {
            pci.signal_queue(TXQ, &mut self.isr, sink);
        }
        self.tx_avail_cursor = q.last;
        Ok(())
    }

    /// Whether the buffers that still play are the next ones in the ring, so
    /// that the device can read them again.
    fn can_replay(&self, ram: &Ram) -> Result<bool> {
        let q = &self.queues[TXQ];
        let playing = matches!(
            self.stream_state,
            StreamState::Prepared | StreamState::Started
        );
        let taken = usize::from(self.tx_avail_cursor.wrapping_sub(q.last));
        if !playing || taken != self.pending_tx.len() {
            return Ok(false);
        }
        for (i, pending) in self.pending_tx.iter().enumerate() {
            let slot = u64::from(q.last.wrapping_add(i as u16) % q.size);
            if u16::from_le_bytes(ram.read(q.avail + 4 + 2 * slot)?) != pending.head {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Open the audio stream again, and play what the guest has queued.
    fn restart(&mut self, pci: &mut PciCore, ram: &Ram, sink: &dyn InterruptSink) -> Result<()> {
        let generation = self.generation;
        if self.stream_state != StreamState::Idle
            && let Some(params) = self.params
        {
            self.backend.send(AudioCmd::Prepare { generation, params });
            if self.stream_state == StreamState::Started {
                self.backend.send(AudioCmd::Start { generation });
            }
        }
        self.process(pci, ram, TXQ, sink)
    }

    fn handle_control(
        &mut self,
        pci: &mut PciCore,
        ram: &Ram,
        sink: &dyn InterruptSink,
    ) -> Result<()> {
        let count = self.queues[CONTROLQ].available(ram)?;
        if count == 0 {
            return Ok(());
        }
        let mut requests = Vec::with_capacity(usize::from(count));
        for i in 0..count {
            let head = self.queues[CONTROLQ].next_head(ram, i)?;
            let chain = self.queues[CONTROLQ].chain(ram, head, MAX_CTL_READ, MAX_CTL_WRITE)?;
            requests.push((head, chain));
        }
        let mut responses = Vec::with_capacity(requests.len());
        for (head, chain) in requests {
            let write_len = chain.write_len();
            ensure!(
                chain.read.len() >= 4 && write_len >= 4,
                "invalid sound control message"
            );
            let code = Self::u32_at(&chain.read, 0);
            let resp = match code {
                R_PCM_INFO => Self::query_info(
                    &chain.read,
                    self.streams(),
                    PCM_INFO_SIZE,
                    |id, buf| buf.extend_from_slice(&Self::pcm_info(id)),
                    write_len,
                ),
                R_CHMAP_INFO => Self::query_info(
                    &chain.read,
                    2 * self.streams(),
                    CHMAP_INFO_SIZE,
                    |id, buf| buf.extend_from_slice(&Self::chmap_info(id)),
                    write_len,
                ),
                R_PCM_SET_PARAMS => self.set_params(&chain.read).to_le_bytes().to_vec(),
                R_PCM_PREPARE | R_PCM_RELEASE | R_PCM_START | R_PCM_STOP => self
                    .change_stream(code, &chain.read, pci, ram, sink)?
                    .to_le_bytes()
                    .to_vec(),
                _ => S_NOT_SUPP.to_le_bytes().to_vec(),
            };
            responses.push((head, chain.write, resp));
        }
        let q = &mut self.queues[CONTROLQ];
        let start = q.last;
        for (head, segs, resp) in responses {
            let written = write_out(ram, &segs, &resp)? as u32;
            q.complete(ram, head, written)?;
        }
        if q.last != start && q.publish(ram)? {
            pci.signal_queue(CONTROLQ, &mut self.isr, sink);
        }
        Ok(())
    }

    fn handle_tx(&mut self, pci: &mut PciCore, ram: &Ram, sink: &dyn InterruptSink) -> Result<()> {
        let avail_idx = ram.load_index(self.queues[TXQ].avail + 2)?;
        let pending_in_ring = avail_idx.wrapping_sub(self.queues[TXQ].last);
        ensure!(
            pending_in_ring <= self.queues[TXQ].size,
            "sound tx queue overflow"
        );
        let new_count = avail_idx.wrapping_sub(self.tx_avail_cursor);
        ensure!(
            new_count <= self.queues[TXQ].size,
            "sound tx queue overflow"
        );
        if new_count == 0 {
            return Ok(());
        }
        let size = u64::from(self.queues[TXQ].size);
        let mut immediate = Vec::new();
        let mut posted = Vec::new();
        for i in 0..new_count {
            let slot = u64::from(self.tx_avail_cursor.wrapping_add(i)) % size;
            let head = u16::from_le_bytes(ram.read(self.queues[TXQ].avail + 4 + 2 * slot)?);
            ensure!(head < self.queues[TXQ].size, "bad sound tx descriptor head");
            let chain = self.queues[TXQ].chain(ram, head, MAX_TX_READ, MAX_TX_WRITE)?;
            if chain.read.len() < 4 || chain.write_len() < 8 {
                bail!("invalid sound tx message");
            }
            let stream_id = Self::u32_at(&chain.read, 0);
            let pcm = chain.read[4..].to_vec();
            let valid_state = matches!(
                self.stream_state,
                StreamState::Prepared | StreamState::Started
            );
            let valid_align = self
                .params
                .is_some_and(|p| !pcm.is_empty() && pcm.len().is_multiple_of(p.frame_bytes()));
            if stream_id != 0 {
                immediate.push((head, chain.write, S_BAD_MSG));
            } else if !valid_state || !valid_align {
                immediate.push((head, chain.write, S_IO_ERR));
            } else {
                posted.push((head, chain.write, pcm));
            }
        }
        self.tx_avail_cursor = avail_idx;
        if !immediate.is_empty() {
            let q = &mut self.queues[TXQ];
            let start = q.last;
            for (head, segs, code) in immediate {
                let mut status = [0u8; 8];
                status[0..4].copy_from_slice(&code.to_le_bytes());
                let written = write_out(ram, &segs, &status)? as u32;
                q.complete(ram, head, written)?;
            }
            if q.last != start && q.publish(ram)? {
                pci.signal_queue(TXQ, &mut self.isr, sink);
            }
        }
        for (head, status_segs, pcm) in posted {
            let seq = self.next_seq;
            self.next_seq = self.next_seq.wrapping_add(1);
            self.pending_tx.push_back(PendingTx {
                seq,
                head,
                status_segs,
            });
            self.backend.send(AudioCmd::Write {
                generation: self.generation,
                seq,
                pcm,
            });
        }
        Ok(())
    }

    /// Take a buffer for recordings. It stays in the queue until it is full, so
    /// a saved VM just continues to fill it.
    fn handle_rx(&mut self, pci: &mut PciCore, ram: &Ram, sink: &dyn InterruptSink) -> Result<()> {
        match self.capture.state {
            StreamState::Idle => self.return_rx(pci, ram, sink),
            _ => self.queues[RXQ].available(ram).map(|_| ()),
        }
    }

    /// Give back all buffers for recordings, with the sound that they have.
    fn return_rx(&mut self, pci: &mut PciCore, ram: &Ram, sink: &dyn InterruptSink) -> Result<()> {
        let count = self.queues[RXQ].available(ram)?;
        for _ in 0..count {
            let filled = std::mem::take(&mut self.capture.filled);
            let code = match self.recorder {
                Some(_) => S_IO_ERR,
                None => S_BAD_MSG,
            };
            self.complete_rx(ram, filled, code)?;
        }
        self.publish_rx(count, pci, ram, sink)
    }

    fn publish_rx(
        &mut self,
        count: u16,
        pci: &mut PciCore,
        ram: &Ram,
        sink: &dyn InterruptSink,
    ) -> Result<()> {
        if count != 0 && self.queues[RXQ].publish(ram)? {
            pci.signal_queue(RXQ, &mut self.isr, sink);
        }
        Ok(())
    }

    /// The first buffer for recordings: its descriptor, its parts, and the size
    /// without the status at its end.
    fn first_rx(&self, ram: &Ram) -> Result<(u16, Chain, usize)> {
        let q = &self.queues[RXQ];
        let head = q.next_head(ram, 0)?;
        let chain = q.chain(ram, head, MAX_CTL_READ, MAX_TX_READ + MAX_TX_WRITE)?;
        let size = chain.write_len().checked_sub(8);
        let size = size.filter(|_| chain.read.len() >= 4);
        Ok((head, chain, size.context("invalid sound rx message")?))
    }

    /// Return the first buffer for recordings. The guest expects the status
    /// behind the sound, and the size of both.
    fn complete_rx(&mut self, ram: &Ram, filled: usize, code: u32) -> Result<()> {
        let (head, chain, size) = self.first_rx(ram)?;
        let mut status = [0; 8];
        status[..4].copy_from_slice(&code.to_le_bytes());
        write_at(ram, &chain.write, size, &status)?;
        self.queues[RXQ].complete(ram, head, (filled + 8) as u32)
    }

    /// Fill the guest's buffers with what the microphone has recorded by now.
    fn record(
        &mut self,
        pci: &mut PciCore,
        ram: &Ram,
        sink: &dyn InterruptSink,
        now: Instant,
    ) -> Result<()> {
        let started = self.enabled() && self.capture.state == StreamState::Started;
        let params = self.capture.params.filter(|_| started);
        let Some(recorder) = &mut self.recorder else {
            return Ok(());
        };
        recorder.set(params);
        let Some(params) = params else {
            (self.clock, self.due) = (None, 0.);
            return Ok(());
        };
        let before = self.clock.replace(now).unwrap_or(now);
        let elapsed = now.saturating_duration_since(before).min(MAX_STEP);
        let frame = params.frame_bytes();
        let rate = f64::from(params.rate_hz) * recorder.speed();
        self.due += elapsed.as_secs_f64() * rate;
        let frames = self.due as usize;
        self.due -= frames as f64;
        if frames == 0 {
            return Ok(());
        }
        // The guest misses this sound if it has no buffer for it.
        let mut sound = vec![0; frames * frame];
        recorder.read(&mut sound);
        let mut rest = sound.as_slice();
        let count = self.queues[RXQ].available(ram)?;
        let mut done = 0;
        while !rest.is_empty() && done < count {
            let (_, chain, size) = self.first_rx(ram)?;
            let id = Self::u32_at(&chain.read, 0);
            if id != 1 || size == 0 || !size.is_multiple_of(frame) {
                self.capture.filled = 0;
                self.complete_rx(ram, 0, if id == 1 { S_IO_ERR } else { S_BAD_MSG })?;
                done += 1;
                continue;
            }
            // The guest can have replaced the buffer with a smaller one.
            let filled = self.capture.filled.min(size);
            let part;
            (part, rest) = rest.split_at(rest.len().min(size - filled));
            write_at(ram, &chain.write, filled, part)?;
            self.capture.filled = filled + part.len();
            if self.capture.filled == size {
                self.capture.filled = 0;
                self.complete_rx(ram, size, S_OK)?;
                done += 1;
            }
        }
        self.publish_rx(done, pci, ram, sink)
    }

    fn poll_completions(
        &mut self,
        pci: &mut PciCore,
        ram: &Ram,
        sink: &dyn InterruptSink,
    ) -> Result<()> {
        if !self.enabled() {
            while self.backend.try_recv().is_some() {}
            return Ok(());
        }
        let mut completed = Vec::new();
        while let Some(done) = self.backend.try_recv() {
            if done.generation != self.generation {
                continue;
            }
            if let Some(pending) = self.pending_tx.pop_front_if(|front| front.seq == done.seq) {
                completed.push((pending, done.latency_bytes));
            }
        }
        if completed.is_empty() {
            return Ok(());
        }
        let q = &mut self.queues[TXQ];
        let start = q.last;
        for (pending, latency_bytes) in completed {
            let mut status = [0u8; 8];
            status[0..4].copy_from_slice(&S_OK.to_le_bytes());
            status[4..8].copy_from_slice(&latency_bytes.to_le_bytes());
            let written = write_out(ram, &pending.status_segs, &status)? as u32;
            q.complete(ram, pending.head, written)?;
        }
        if q.last != start && q.publish(ram)? {
            pci.signal_queue(TXQ, &mut self.isr, sink);
        }
        Ok(())
    }

    fn process(
        &mut self,
        pci: &mut PciCore,
        ram: &Ram,
        index: usize,
        sink: &dyn InterruptSink,
    ) -> Result<()> {
        if !self.enabled() || index >= NUM_QUEUES {
            return Ok(());
        }
        match index {
            CONTROLQ => self.handle_control(pci, ram, sink),
            EVENTQ => Ok(()),
            TXQ => self.handle_tx(pci, ram, sink),
            RXQ => self.handle_rx(pci, ram, sink),
            _ => Ok(()),
        }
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
                (16, 2) => {
                    pci.set_config_vector(v as u16);
                }
                (20, 1) if v == 0 => {
                    self.reset();
                    pci.reset_vectors();
                }
                (20, 1) => {
                    self.status = v as u8 | (self.status & NEEDS_RESET);
                    if self.features != VERSION_1 {
                        self.status &= !(FEATURES_OK | DRIVER_OK);
                    }
                }
                (22, 2) => self.selected = v as u16,
                (26, 2) if usize::from(self.selected) < NUM_QUEUES => {
                    pci.set_queue_vector(usize::from(self.selected), v as u16);
                }
                (NOTIFY..ISR, 2) => self.process(pci, ram, v as usize, sink)?,
                _ => {
                    if let Some(q) = self.queues.get_mut(usize::from(self.selected))
                        && !q.enabled
                    {
                        match (off, width) {
                            (24, 2) => q.size = v as u16,
                            (28, 2) if v == 1 => {
                                let idx = usize::from(self.selected);
                                q.enable(ram)?;
                                if idx == TXQ {
                                    self.tx_avail_cursor = q.last;
                                }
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
            4 => u32::from(self.feature_select == 1),
            8 => self.driver_select,
            12 if self.driver_select < 2 => (self.features >> (32 * self.driver_select)) as u32,
            16 => u32::from(pci.config_vector),
            18 => NUM_QUEUES as u32,
            20 => self.status.into(),
            22 => self.selected.into(),
            24 => q.map_or(0, |q| q.size.into()),
            26 => pci
                .queue_vectors
                .get(usize::from(self.selected))
                .copied()
                .map_or(u32::from(NO_VECTOR), u32::from),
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

pub struct Sound {
    pci: PciCore,
    state: Transport,
    /// The VM was saved, so the audio stream has to start again.
    silent: bool,
}

impl Sound {
    pub(crate) fn new(backend: Box<dyn AudioBackend>, recorder: Option<Recorder>) -> Self {
        let pci = PciCore::new(DeviceSpec {
            slot: SLOT,
            device_id: 0x1059,
            subsystem_id: 0x0019,
            class: 4,
            subclass: 1,
            notify_off: NOTIFY,
            notify_len: 8,
            isr_off: ISR,
            device_off: DEVICE,
            device_len: DEVICE_LEN as u8,
            num_queues: NUM_QUEUES,
            num_vectors: 1 + NUM_QUEUES,
        });
        Self {
            pci,
            state: Transport::new(backend, recorder),
            silent: false,
        }
    }

    /// Stop playing and recording until the next `poll`. The device keeps the buffers that
    /// still play, and then starts with them again. If the guest got a full
    /// buffer back at once, its position would be the same as before, and Linux
    /// gives up on a device that makes no progress.
    pub fn quiesce(&mut self, ram: &Ram, sink: &dyn InterruptSink) {
        if !self.state.enabled() {
            return;
        }
        let result = match self.state.can_replay(ram) {
            Ok(true) => Ok(0),
            Ok(false) => self.state.flush_tx(&mut self.pci, ram, sink).map(|_| 0),
            Err(error) => Err(error),
        };
        let _ = self.finish(result, sink);
        let state = &mut self.state;
        state.generation = state.generation.wrapping_add(1);
        state.backend.send(AudioCmd::Release {
            generation: state.generation,
        });
        state.pending_tx.clear();
        state.tx_avail_cursor = state.queues[TXQ].last;
        if let Some(recorder) = &mut state.recorder {
            recorder.set(None);
        }
        state.clock = None;
        self.silent = true;
    }

    /// Continue after `quiesce` or `restore`, before anything else happens.
    fn wake(&mut self, ram: &Ram, sink: &dyn InterruptSink) {
        if std::mem::take(&mut self.silent) && self.state.enabled() {
            let result = self.state.restart(&mut self.pci, ram, sink).map(|_| 0);
            let _ = self.finish(result, sink);
        }
    }

    pub fn save(&self) -> SavedSound {
        SavedSound {
            pci: self.pci.clone(),
            fields: self.state.save_fields(),
        }
    }

    pub fn restore(&mut self, mut saved: SavedSound, ram: &Ram) -> Result<()> {
        for q in saved.fields.queues.iter_mut().filter(|q| q.enabled) {
            q.enable(ram)?;
        }
        self.pci.restore(saved.pci)?;
        self.state.load_fields(saved.fields);
        self.state.tx_avail_cursor = self.state.queues[TXQ].last;
        self.silent = true;
        Ok(())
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

    fn finish(&mut self, result: Result<u32>, sink: &dyn InterruptSink) -> u32 {
        result.unwrap_or_else(|error| {
            tracing::warn!(%error, "disabling invalid sound queue");
            self.state.status |= NEEDS_RESET;
            self.state.pending_tx.clear();
            self.pci.signal_config(&mut self.state.isr, sink);
            0
        })
    }

    pub fn poll(&mut self, ram: &Ram, sink: &dyn InterruptSink) {
        self.wake(ram, sink);
        let result = self
            .state
            .poll_completions(&mut self.pci, ram, sink)
            .map(|_| 0);
        let _ = self.finish(result, sink);
        self.record(ram, sink, Instant::now());
    }

    fn record(&mut self, ram: &Ram, sink: &dyn InterruptSink, now: Instant) {
        let result = self.state.record(&mut self.pci, ram, sink, now).map(|_| 0);
        let _ = self.finish(result, sink);
    }

    pub fn io(
        &mut self,
        ram: &Ram,
        off: usize,
        width: u8,
        write: Option<u32>,
        sink: &dyn InterruptSink,
    ) -> u32 {
        self.wake(ram, sink);
        let result = self
            .state
            .access(&mut self.pci, ram, off, width, write, sink);
        self.finish(result, sink)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::tests::Source;
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    struct MockState {
        cmds: Vec<AudioCmd>,
        done: VecDeque<AudioDone>,
    }

    struct MockBackend(Arc<Mutex<MockState>>);

    impl AudioBackend for MockBackend {
        fn send(&mut self, cmd: AudioCmd) {
            self.0.lock().unwrap().cmds.push(cmd);
        }

        fn try_recv(&mut self) -> Option<AudioDone> {
            self.0.lock().unwrap().done.pop_front()
        }
    }

    const Q_SIZE: u16 = 8;

    fn queue_base(index: usize) -> u64 {
        0x10000 + index as u64 * 0x4000
    }

    fn setup(ram: &Ram) -> (Sound, Arc<Mutex<MockState>>) {
        setup_with(ram, None)
    }

    fn setup_with(ram: &Ram, recorder: Option<Recorder>) -> (Sound, Arc<Mutex<MockState>>) {
        let sink = crate::ioapic::TestSink::new();
        let state = Arc::new(Mutex::new(MockState::default()));
        let mut dev = Sound::new(Box::new(MockBackend(state.clone())), recorder);
        for (off, width, v) in [(20, 1, 3), (8, 4, 1), (12, 4, 1), (20, 1, 11)] {
            dev.io(ram, off, width, Some(v), &sink);
        }
        for index in 0..NUM_QUEUES {
            let base = queue_base(index);
            for (off, width, v) in [
                (22, 2, index as u32),
                (24, 2, u32::from(Q_SIZE)),
                (32, 4, base as u32),
                (40, 4, (base + 0x1000) as u32),
                (48, 4, (base + 0x2000) as u32),
                (28, 2, 1),
            ] {
                dev.io(ram, off, width, Some(v), &sink);
            }
        }
        dev.io(ram, 20, 1, Some(15), &sink);
        (dev, state)
    }

    fn put_desc(ram: &Ram, queue: usize, id: u16, addr: u64, len: u32, flags: u16, next: u16) {
        let d = queue_base(queue) + 16 * u64::from(id);
        ram.put(d, &addr.to_le_bytes()).unwrap();
        ram.put(d + 8, &len.to_le_bytes()).unwrap();
        ram.put(d + 12, &flags.to_le_bytes()).unwrap();
        ram.put(d + 14, &next.to_le_bytes()).unwrap();
    }

    fn post_avail(ram: &Ram, queue: usize, avail_idx: u16, head: u16) {
        let avail = queue_base(queue) + 0x1000;
        let slot = u64::from(avail_idx % Q_SIZE);
        ram.put(avail + 4 + 2 * slot, &head.to_le_bytes()).unwrap();
        ram.store_index(avail + 2, avail_idx.wrapping_add(1))
            .unwrap();
    }

    fn control_cmd(ram: &Ram, dev: &mut Sound, idx: u16, req: &[u8], resp_len: u32) -> Vec<u8> {
        let sink = crate::ioapic::TestSink::new();
        let req_addr = 0x50000;
        let resp_addr = 0x51000;
        ram.put(req_addr, req).unwrap();
        ram.put(resp_addr, &vec![0u8; resp_len as usize]).unwrap();
        put_desc(ram, CONTROLQ, 0, req_addr, req.len() as u32, 1, 1);
        put_desc(ram, CONTROLQ, 1, resp_addr, resp_len, 2, 0);
        post_avail(ram, CONTROLQ, idx, 0);
        dev.io(ram, NOTIFY, 2, Some(CONTROLQ as u32), &sink);
        let mut resp = vec![0u8; resp_len as usize];
        ram.get(resp_addr, &mut resp).unwrap();
        resp
    }

    #[test]
    fn pci_capabilities_and_info_queries() -> Result<()> {
        let ram = Ram::new(8 << 20)?;
        let sink = crate::ioapic::TestSink::new();
        let (mut dev, _) = setup(&ram);
        assert_eq!(dev.pci(&ram, 0, 4, None, &sink), 0x1059_1af4);
        assert_eq!(dev.pci(&ram, 10, 2, None, &sink), 0x0401);
        dev.pci(&ram, 16, 4, Some(u32::MAX), &sink);
        assert_eq!(dev.pci(&ram, 16, 4, None, &sink), 0xffff_ff01);
        dev.pci(&ram, 16, 4, Some(0x1501), &sink);
        assert_eq!(dev.offset(0x1400), None);
        assert_eq!(dev.offset(0x15ff), Some(255));
        let mut cap = dev.pci(&ram, 52, 1, None, &sink) as usize;
        for kind in 1..=5 {
            assert_eq!(dev.pci(&ram, cap, 1, None, &sink), 9);
            assert_eq!(dev.pci(&ram, cap + 3, 1, None, &sink), kind);
            cap = dev.pci(&ram, cap + 1, 1, None, &sink) as usize;
        }
        assert_eq!(dev.pci(&ram, cap, 1, None, &sink), 0x11);
        assert_eq!(dev.pci(&ram, cap + 1, 1, None, &sink), 0);
        // Indirect PCI_CFG read of device config (jacks=0, streams=1, chmaps=2, controls=0).
        dev.pci(&ram, PCI_CFG + 12, 4, Some(4), &sink);
        for (off, expected) in [
            (DEVICE, 0),
            (DEVICE + 4, 1),
            (DEVICE + 8, 2),
            (DEVICE + 12, 0),
        ] {
            dev.pci(&ram, PCI_CFG + 8, 4, Some(off as u32), &sink);
            assert_eq!(dev.pci(&ram, PCI_CFG + 16, 4, None, &sink), expected);
        }

        // PCM_INFO query
        let mut req = Vec::new();
        for v in [R_PCM_INFO, 0, 1, PCM_INFO_SIZE as u32] {
            req.extend_from_slice(&v.to_le_bytes());
        }
        let resp = control_cmd(&ram, &mut dev, 0, &req, 4 + PCM_INFO_SIZE as u32);
        assert_eq!(Transport::u32_at(&resp, 0), S_OK);
        assert_eq!(resp[4 + 24], D_OUTPUT);
        assert_eq!(resp[4 + 25], 1);
        assert_eq!(resp[4 + 26], 2);

        // CHMAP_INFO query
        let mut req = Vec::new();
        for v in [R_CHMAP_INFO, 0, 2, CHMAP_INFO_SIZE as u32] {
            req.extend_from_slice(&v.to_le_bytes());
        }
        let resp = control_cmd(&ram, &mut dev, 1, &req, 4 + 2 * CHMAP_INFO_SIZE as u32);
        assert_eq!(Transport::u32_at(&resp, 0), S_OK);
        assert_eq!(resp[4 + 5], 1);
        assert_eq!(resp[4 + 6], CHMAP_MONO);
        assert_eq!(resp[4 + CHMAP_INFO_SIZE + 5], 2);
        assert_eq!(resp[4 + CHMAP_INFO_SIZE + 6], CHMAP_FL);
        assert_eq!(resp[4 + CHMAP_INFO_SIZE + 7], CHMAP_FR);

        // Out-of-range query fails with S_BAD_MSG
        let mut bad = Vec::new();
        for v in [R_PCM_INFO, 1, 1, PCM_INFO_SIZE as u32] {
            bad.extend_from_slice(&v.to_le_bytes());
        }
        let resp = control_cmd(&ram, &mut dev, 2, &bad, 4);
        assert_eq!(Transport::u32_at(&resp, 0), S_BAD_MSG);
        // Unknown command fails with S_NOT_SUPP
        let resp = control_cmd(&ram, &mut dev, 3, &0x0999u32.to_le_bytes(), 4);
        assert_eq!(Transport::u32_at(&resp, 0), S_NOT_SUPP);
        Ok(())
    }

    #[test]
    fn lifecycle_scatter_gather_and_release_flushes_tx_first() -> Result<()> {
        let ram = Ram::new(8 << 20)?;
        let (mut dev, mock) = setup(&ram);

        // SET_PARAMS: 48 kHz, stereo, S16 (frame = 4 bytes)
        let mut set = Vec::new();
        for v in [R_PCM_SET_PARAMS, 0, 16384, 4096, 0] {
            set.extend_from_slice(&v.to_le_bytes());
        }
        set.extend_from_slice(&[2, FMT_S16, 7, 0]);
        let resp = control_cmd(&ram, &mut dev, 0, &set, 4);
        assert_eq!(Transport::u32_at(&resp, 0), S_OK);

        // Invalid alignment rejected
        let mut unaligned = Vec::new();
        for v in [R_PCM_SET_PARAMS, 0, 16384, 4098, 0] {
            unaligned.extend_from_slice(&v.to_le_bytes());
        }
        unaligned.extend_from_slice(&[2, FMT_S16, 7, 0]);
        let resp = control_cmd(&ram, &mut dev, 1, &unaligned, 4);
        assert_eq!(Transport::u32_at(&resp, 0), S_BAD_MSG);

        // PREPARE
        let mut prep = Vec::new();
        for v in [R_PCM_PREPARE, 0] {
            prep.extend_from_slice(&v.to_le_bytes());
        }
        assert_eq!(
            Transport::u32_at(&control_cmd(&ram, &mut dev, 2, &prep, 4), 0),
            S_OK
        );

        // Pre-buffer two txq scatter-gather messages (hdr + pcm split across 2 readable descs, status split across 2 writable descs)
        for i in 0..2u16 {
            let base = 0x60000 + u64::from(i) * 0x1000;
            ram.put(base, &0u32.to_le_bytes())?; // stream_id = 0
            ram.put(base + 16, &[1, 2, 3, 4, 5, 6, 7, 8])?; // 2 stereo S16 frames
            ram.put(base + 32, &[0xaa; 8])?;
            let d0 = i * 4;
            put_desc(&ram, TXQ, d0, base, 4, 1, d0 + 1);
            put_desc(&ram, TXQ, d0 + 1, base + 16, 8, 1, d0 + 2);
            put_desc(&ram, TXQ, d0 + 2, base + 32, 4, 3, d0 + 3);
            put_desc(&ram, TXQ, d0 + 3, base + 36, 4, 2, 0);
            post_avail(&ram, TXQ, i, d0);
        }
        let sink = crate::ioapic::TestSink::new();
        dev.io(&ram, NOTIFY + TXQ * 2, 2, Some(TXQ as u32), &sink);
        assert_eq!(ram.load_index(queue_base(TXQ) + 0x2002)?, 0);

        // START
        let mut start = Vec::new();
        for v in [R_PCM_START, 0] {
            start.extend_from_slice(&v.to_le_bytes());
        }
        assert_eq!(
            Transport::u32_at(&control_cmd(&ram, &mut dev, 3, &start, 4), 0),
            S_OK
        );
        // Clear pending ISR from control responses.
        let _ = dev.io(&ram, ISR, 1, None, &sink);

        // Complete first txq buffer via backend.
        mock.lock().unwrap().done.push_back(AudioDone {
            generation: 0,
            seq: 0,
            latency_bytes: 512,
        });
        dev.poll(&ram, &sink);
        assert!(dev.intx_asserted());
        assert_eq!(ram.load_index(queue_base(TXQ) + 0x2002)?, 1);
        let s0 = ram.read::<8>(0x60020)?;
        assert_eq!(Transport::u32_at(&s0, 0), S_OK);
        assert_eq!(Transport::u32_at(&s0, 4), 512);

        // STOP then RELEASE — RELEASE must flush the second pending txq buffer.
        let mut stop = Vec::new();
        for v in [R_PCM_STOP, 0] {
            stop.extend_from_slice(&v.to_le_bytes());
        }
        assert_eq!(
            Transport::u32_at(&control_cmd(&ram, &mut dev, 4, &stop, 4), 0),
            S_OK
        );
        let mut release = Vec::new();
        for v in [R_PCM_RELEASE, 0] {
            release.extend_from_slice(&v.to_le_bytes());
        }
        assert_eq!(
            Transport::u32_at(&control_cmd(&ram, &mut dev, 5, &release, 4), 0),
            S_OK
        );
        assert_eq!(ram.load_index(queue_base(TXQ) + 0x2002)?, 2);
        let s1 = ram.read::<8>(0x61020)?;
        assert_eq!(Transport::u32_at(&s1, 0), S_OK);
        assert_eq!(Transport::u32_at(&s1, 4), 0);

        // Stale completion from old generation is ignored.
        mock.lock().unwrap().done.push_back(AudioDone {
            generation: 0,
            seq: 1,
            latency_bytes: 999,
        });
        let _ = dev.io(&ram, ISR, 1, None, &sink);
        dev.poll(&ram, &sink);
        assert!(!dev.intx_asserted());
        Ok(())
    }

    #[test]
    fn malformed_descriptor_requests_reset() -> Result<()> {
        let ram = Ram::new(8 << 20)?;
        let sink = crate::ioapic::TestSink::new();
        let (mut dev, _) = setup(&ram);
        // Writable descriptor before readable descriptor triggers NEEDS_RESET.
        put_desc(&ram, CONTROLQ, 0, 0x50000, 4, 3, 1);
        put_desc(&ram, CONTROLQ, 1, 0x50010, 4, 0, 0);
        post_avail(&ram, CONTROLQ, 0, 0);
        dev.io(&ram, NOTIFY, 2, Some(CONTROLQ as u32), &sink);
        assert!(dev.intx_asserted());
        assert_eq!(dev.io(&ram, ISR, 1, None, &sink), 2);
        assert_ne!(dev.state.status & NEEDS_RESET, 0);
        // Reset clears status and rings.
        dev.io(&ram, 20, 1, Some(0), &sink);
        assert_eq!(dev.io(&ram, 20, 1, None, &sink), 0);
        assert_eq!(dev.io(&ram, 28, 2, None, &sink), 0);
        Ok(())
    }

    #[test]
    fn playback_continues_after_a_save() -> Result<()> {
        let ram = Ram::new(8 << 20)?;
        let sink = crate::ioapic::TestSink::new();
        let (mut dev, mock) = setup(&ram);
        let words =
            |values: &[u32]| -> Vec<u8> { values.iter().flat_map(|v| v.to_le_bytes()).collect() };
        let mut set = words(&[R_PCM_SET_PARAMS, 0, 16384, 4096, 0]);
        set.extend([2, FMT_S16, 7, 0]);
        let commands = [set, words(&[R_PCM_PREPARE, 0]), words(&[R_PCM_START, 0])];
        for (i, command) in commands.iter().enumerate() {
            let resp = control_cmd(&ram, &mut dev, i as u16, command, 4);
            assert_eq!(Transport::u32_at(&resp, 0), S_OK);
        }
        let play = |dev: &mut Sound, i: u16| -> Result<()> {
            ram.put(0x60000, &[0; 4])?;
            ram.put(0x60010, &[1, 2, 3, 4])?;
            let d = i * 3;
            put_desc(&ram, TXQ, d % Q_SIZE, 0x60000, 4, 1, (d + 1) % Q_SIZE);
            put_desc(&ram, TXQ, (d + 1) % Q_SIZE, 0x60010, 4, 1, (d + 2) % Q_SIZE);
            put_desc(&ram, TXQ, (d + 2) % Q_SIZE, 0x60020, 8, 2, 0);
            post_avail(&ram, TXQ, i, d % Q_SIZE);
            dev.io(&ram, NOTIFY + TXQ * 2, 2, Some(TXQ as u32), &sink);
            Ok(())
        };
        play(&mut dev, 0)?;
        play(&mut dev, 1)?;
        let used = || ram.load_index(queue_base(TXQ) + 0x2002);
        // The stream starts again with both buffers. Returns their numbers.
        let replayed = |mock: &Mutex<MockState>| {
            let cmds = std::mem::take(&mut mock.lock().unwrap().cmds);
            let [
                AudioCmd::Prepare { generation, params },
                AudioCmd::Start {
                    generation: started,
                },
                AudioCmd::Write {
                    generation: written,
                    seq: first,
                    pcm,
                },
                AudioCmd::Write { seq: second, .. },
            ] = cmds.as_slice()
            else {
                panic!("{cmds:?}")
            };
            assert_eq!((params.channels, pcm.as_slice()), (2, &[1, 2, 3, 4][..]));
            assert_eq!((generation, generation), (started, written));
            (*generation, [*first, *second])
        };
        let done = |mock: &Mutex<MockState>, generation, seq| {
            mock.lock().unwrap().done.push_back(AudioDone {
                generation,
                seq,
                latency_bytes: 0,
            });
        };

        // The guest continues after a snapshot, with its two buffers under way.
        mock.lock().unwrap().cmds.clear();
        dev.quiesce(&ram, &sink);
        let cmds = std::mem::take(&mut mock.lock().unwrap().cmds);
        assert_eq!(cmds, [AudioCmd::Release { generation: 1 }]);
        // This was played before the stream closed.
        done(&mock, 0, 0);
        dev.poll(&ram, &sink);
        assert_eq!(used()?, 0);
        assert_eq!(replayed(&mock), (1, [2, 3]));

        // It continues somewhere else, and another vCPU is faster than `poll`.
        dev.quiesce(&ram, &sink);
        assert_eq!(used()?, 0);
        let saved = dev.save();
        let mock = Arc::new(Mutex::new(MockState::default()));
        let mut dev = Sound::new(Box::new(MockBackend(mock.clone())), None);
        dev.restore(crate::state::reload(saved), &ram)?;
        dev.io(&ram, NOTIFY + TXQ * 2, 2, Some(TXQ as u32), &sink);
        let (generation, buffers) = replayed(&mock);
        for seq in buffers {
            done(&mock, generation, seq);
        }
        dev.poll(&ram, &sink);
        assert_eq!(used()?, 2);
        assert_eq!(Transport::u32_at(&ram.read::<8>(0x60020)?, 0), S_OK);
        play(&mut dev, 2)?;
        done(&mock, generation, 2);
        dev.poll(&ram, &sink);
        assert_eq!(used()?, 3);

        // A stopped stream does not start again, so the guest gets it all back.
        play(&mut dev, 3)?;
        let stop = words(&[R_PCM_STOP, 0]);
        control_cmd(&ram, &mut dev, 3, &stop, 4);
        dev.quiesce(&ram, &sink);
        assert_eq!(used()?, 4);
        Ok(())
    }

    fn words(values: &[u32]) -> Vec<u8> {
        values.iter().flat_map(|v| v.to_le_bytes()).collect()
    }

    /// A guest that records 48 kHz, 16 bits, stereo, in buffers of 1 ms.
    struct Recording {
        ram: Ram,
        dev: Sound,
        output: Arc<Mutex<MockState>>,
        source: Source,
        commands: u16,
        buffers: u16,
        now: Instant,
    }

    const PERIOD: u32 = 192;

    impl Recording {
        fn new() -> Self {
            let ram = Ram::new(8 << 20).unwrap();
            let source = Source::default();
            let (dev, output) = setup_with(&ram, Some(source.recorder()));
            Self {
                ram,
                dev,
                output,
                source,
                commands: 0,
                buffers: 0,
                now: Instant::now(),
            }
        }
        fn command(&mut self, request: &[u8]) -> u32 {
            let resp = control_cmd(&self.ram, &mut self.dev, self.commands, request, 4);
            self.commands += 1;
            Transport::u32_at(&resp, 0)
        }
        fn params(&mut self, stream: u32) -> u32 {
            let mut set = words(&[R_PCM_SET_PARAMS, stream, 4 * PERIOD, PERIOD, 0]);
            set.extend([2, FMT_S16, 7, 0]);
            self.command(&set)
        }
        fn start(&mut self) {
            assert_eq!(self.params(1), S_OK);
            assert_eq!(self.command(&words(&[R_PCM_PREPARE, 1])), S_OK);
            self.offer(4);
            assert_eq!(self.command(&words(&[R_PCM_START, 1])), S_OK);
        }
        fn at(buffer: u16) -> u64 {
            0x60000 + 0x1000 * u64::from(buffer % 4)
        }
        /// Give the device more buffers. Their sound is in two parts.
        fn offer(&mut self, count: u16) {
            for _ in 0..count {
                let (n, at) = (self.buffers, Self::at(self.buffers));
                self.ram.put(at, &1u32.to_le_bytes()).unwrap();
                self.ram.put(at + 16, &[0xee; 0x200]).unwrap();
                // The queue has 8 descriptors, so one of them has two jobs.
                let (first, second) = (2 * (n % 4), 2 * (n % 4) + 1);
                put_desc(&self.ram, RXQ, first, at, 4, 1, second);
                put_desc(&self.ram, RXQ, second, at + 16, PERIOD + 8, 2, 0);
                post_avail(&self.ram, RXQ, n, first);
                self.buffers += 1;
            }
            let sink = crate::ioapic::TestSink::new();
            let notify = NOTIFY + RXQ * 2;
            self.dev.io(&self.ram, notify, 2, Some(RXQ as u32), &sink);
        }
        fn wait(&mut self, time: Duration) {
            self.now += time;
            let sink = crate::ioapic::TestSink::new();
            self.dev.record(&self.ram, &sink, self.now);
        }
        /// Speak and wait until half of this buffer is full.
        fn half(&mut self) {
            self.wait(Duration::ZERO);
            self.wait(Duration::from_micros(501));
            assert!((90..102).contains(&self.dev.state.capture.filled));
        }
        fn used(&self) -> u16 {
            let used = queue_base(RXQ) + 0x2002;
            self.ram.load_index(used).unwrap()
        }
        /// The size that the device reports for a buffer, its sound and status.
        fn result(&self, buffer: u16) -> (u32, Vec<u8>, u32) {
            let at = queue_base(RXQ) + 0x2004 + 8 * u64::from(buffer % Q_SIZE) + 4;
            let size = u32::from_le_bytes(self.ram.read(at).unwrap());
            let mut data = vec![0; PERIOD as usize + 4];
            self.ram.get(Self::at(buffer) + 16, &mut data).unwrap();
            let status = Transport::u32_at(&data, PERIOD as usize);
            data.truncate(PERIOD as usize);
            (size, data, status)
        }
    }

    #[test]
    fn a_microphone_is_a_second_stream() {
        let mut guest = Recording::new();
        let (ram, dev) = (&guest.ram, &mut guest.dev);
        let sink = crate::ioapic::TestSink::new();
        let mut config = |at| dev.io(ram, DEVICE + at, 4, None, &sink);
        assert_eq!((config(4), config(8)), (2, 4));
        let info = |dev: &mut Sound, index, code, count, size: usize| {
            let request = words(&[code, 0, count, size as u32]);
            let len = 4 + count * size as u32;
            let resp = control_cmd(ram, dev, index, &request, len);
            assert_eq!(Transport::u32_at(&resp, 0), S_OK);
            let items = resp[4..].chunks(size).map(<[u8]>::to_vec);
            items.collect::<Vec<_>>()
        };
        let streams = info(dev, 0, R_PCM_INFO, 2, PCM_INFO_SIZE);
        assert_eq!([streams[0][24], streams[1][24]], [D_OUTPUT, D_INPUT]);
        // Mono and stereo for each direction.
        let maps = info(dev, 1, R_CHMAP_INFO, 4, CHMAP_INFO_SIZE);
        let maps: Vec<_> = maps.iter().map(|map| (map[4], map[5])).collect();
        assert_eq!(maps, [(0, 1), (0, 2), (1, 1), (1, 2)]);
        guest.commands = 2;
        assert_eq!(guest.params(2), S_BAD_MSG);

        // Without a microphone, there is nothing to record from.
        let (dev, output) = setup(&guest.ram);
        (guest.dev, guest.output, guest.commands) = (dev, output, 0);
        guest
            .ram
            .put(queue_base(CONTROLQ) + 0x1000, &[0; 4])
            .unwrap();
        assert_eq!(guest.params(1), S_BAD_MSG);
        guest.offer(1);
        assert_eq!((guest.used(), guest.result(0).2), (1, S_BAD_MSG));
    }

    #[test]
    fn the_guest_records_at_the_pace_of_the_clock() {
        let mut guest = Recording::new();
        guest.wait(Duration::from_millis(1));
        assert_eq!(guest.source.asked(), []);
        guest.start();
        guest.wait(Duration::ZERO);
        let params = StreamParams {
            format: SampleFormat::S16,
            rate_hz: 48_000,
            channels: 2,
            buffer_bytes: 4 * PERIOD,
            period_bytes: PERIOD,
        };
        assert_eq!(guest.source.asked(), [Some(params)]);
        assert_eq!(guest.used(), 0);

        // Silence until the microphone delivers.
        guest.wait(Duration::from_micros(1050));
        let silence = vec![0; PERIOD as usize];
        assert_eq!(guest.used(), 1);
        assert_eq!(guest.result(0), (PERIOD + 8, silence, S_OK));
        guest.source.speak(&[7; 30 * PERIOD as usize]);
        for n in 1..20 {
            guest.wait(Duration::from_millis(1));
            let used = guest.used();
            assert!(used.abs_diff(n + 1) <= 1);
            if n > 1 {
                assert_eq!(guest.result(used - 1), (PERIOD + 8, vec![7; 192], S_OK));
            }
            guest.offer(1);
        }

        // Playback does not disturb it.
        assert_eq!(guest.params(0), S_OK);
        assert_eq!(guest.command(&words(&[R_PCM_PREPARE, 0])), S_OK);
        assert_eq!(guest.command(&words(&[R_PCM_START, 0])), S_OK);
        assert_eq!(guest.command(&words(&[R_PCM_STOP, 0])), S_OK);
        assert_eq!(guest.command(&words(&[R_PCM_RELEASE, 0])), S_OK);
        assert_eq!(guest.output.lock().unwrap().cmds.len(), 4);
        assert_eq!(guest.dev.state.capture.state, StreamState::Started);
        assert_eq!(guest.source.asked(), []);

        // Without buffers, time passes but nothing breaks.
        guest.wait(Duration::from_secs(5));
        assert_eq!(guest.used(), guest.buffers);
        guest.offer(4);
        guest.source.speak(&[8; 30 * PERIOD as usize]);
        guest.half();

        // Nobody hears the microphone after a stop.
        let used = guest.used();
        assert_eq!(guest.command(&words(&[R_PCM_STOP, 1])), S_OK);
        guest.wait(Duration::from_millis(3));
        assert_eq!(guest.source.asked(), [None]);
        assert_eq!(guest.used(), used);
        assert_eq!(guest.command(&words(&[R_PCM_START, 1])), S_OK);
        guest.wait(Duration::ZERO);
        assert_eq!(guest.source.asked(), [Some(params)]);
        guest.wait(Duration::from_micros(600));
        assert_eq!(guest.used(), used + 1);

        // A release returns everything before its answer.
        assert_eq!(guest.command(&words(&[R_PCM_STOP, 1])), S_OK);
        assert_eq!(guest.command(&words(&[R_PCM_RELEASE, 1])), S_OK);
        assert_eq!(guest.used(), guest.buffers);
        let (size, _, status) = guest.result(guest.buffers - 1);
        assert_eq!((size, status), (8, S_IO_ERR));
        guest.wait(Duration::ZERO);
        assert_eq!(guest.source.asked(), [None]);
        // It can start again.
        guest.start();
        guest.wait(Duration::ZERO);
        guest.wait(Duration::from_micros(1050));
        assert_eq!(guest.used(), guest.buffers - 3);
    }

    #[test]
    fn a_recording_continues_after_a_save() -> Result<()> {
        let sink = crate::ioapic::TestSink::new();
        let mut guest = Recording::new();
        guest.start();
        guest.wait(Duration::ZERO);
        guest.source.speak(&[5; 40 * PERIOD as usize]);
        guest.half();
        let filled = guest.dev.state.capture.filled;
        guest.source.asked();
        guest.dev.quiesce(&guest.ram, &sink);
        assert_eq!(guest.source.asked(), [None]);
        assert_eq!((guest.used(), guest.dev.state.capture.filled), (0, filled));

        // The same VM goes on after a snapshot, and another one from its state.
        let saved = guest.dev.save();
        for saved in [None, Some(saved)] {
            if let Some(saved) = saved {
                guest.source = Source::default();
                let recorder = Some(guest.source.recorder());
                guest.dev = Sound::new(Box::new(MockBackend(guest.output.clone())), recorder);
                guest.dev.restore(crate::state::reload(saved), &guest.ram)?;
            }
            // The time in between does not count.
            guest.now += Duration::from_secs(9);
            guest.wait(Duration::ZERO);
            assert!(matches!(guest.source.asked()[..], [Some(_)]));
            assert_eq!(guest.dev.state.capture.filled, filled);
        }
        guest.source.speak(&[6; 40 * PERIOD as usize]);
        guest.wait(Duration::from_millis(1));
        assert_eq!(guest.used(), 1);
        let (size, sound, status) = guest.result(0);
        assert_eq!((size, status), (PERIOD + 8, S_OK));
        let mut expected = vec![5; filled];
        expected.resize(PERIOD as usize, 6);
        assert_eq!(sound, expected);
        Ok(())
    }

    #[test]
    fn bad_buffers_for_a_recording_do_no_harm() {
        let mut guest = Recording::new();
        guest.start();
        guest.wait(Duration::ZERO);
        guest.half();
        // The guest changes the size of the buffer, then it is odd, and then it
        // has no room for a status.
        let mut resize = |len: u32, time| {
            put_desc(&guest.ram, RXQ, 1, 0x60010, len, 2, 0);
            guest.wait(Duration::from_micros(time));
        };
        resize(48 + 8, 21);
        resize(7 + 8, 0);
        assert!(guest.used() >= 1);
        guest.start_over();
        put_desc(&guest.ram, RXQ, 1, 0x60010, 7 + 8, 2, 0);
        guest.wait(Duration::from_millis(1));
        assert_eq!(guest.result(0).0, 8);
        guest.start_over();
        put_desc(&guest.ram, RXQ, 1, 0x60010, 7, 2, 0);
        guest.wait(Duration::from_millis(1));
        assert_ne!(guest.dev.state.status & NEEDS_RESET, 0);
        // Nobody records any more.
        guest.wait(Duration::from_millis(1));
        assert_eq!(guest.source.asked().last(), Some(&None));
    }

    impl Recording {
        fn start_over(&mut self) {
            *self = Self::new();
            self.start();
            self.wait(Duration::ZERO);
        }
    }
}
