//! Modern virtio-snd playback device (`1af4:1059`) with MSI-X and level INTx fallback.
//! Exposes one playback PCM stream and zero capture streams.
use crate::{
    ioapic::InterruptSink,
    machine::Ram,
    pci::extract,
    state::saved,
    virtio::{DeviceSpec, NO_VECTOR, PciCore, PciStep},
};
use anyhow::{Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;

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
        ram.store_index(self.used + 2, self.last)?;
        Ok(u16::from_le_bytes(ram.read(self.avail)?) & 1 == 0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum StreamState {
    Idle,
    Prepared,
    Started,
    Stopped,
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
    }
}

#[derive(Serialize, Deserialize)]
pub struct SavedSound {
    pci: PciCore,
    fields: Fields,
}

impl Transport {
    fn new(backend: Box<dyn AudioBackend>) -> Self {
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
    }

    fn enabled(&self) -> bool {
        self.status & (DRIVER_OK | FEATURES_OK | NEEDS_RESET | FAILED) == DRIVER_OK | FEATURES_OK
            && self.queues.iter().all(|q| q.enabled)
    }

    fn device_config(&self) -> [u8; DEVICE_LEN] {
        let mut cfg = [0u8; DEVICE_LEN];
        cfg[0..4].copy_from_slice(&0u32.to_le_bytes()); // jacks
        cfg[4..8].copy_from_slice(&1u32.to_le_bytes()); // streams
        cfg[8..12].copy_from_slice(&2u32.to_le_bytes()); // chmaps
        cfg[12..16].copy_from_slice(&0u32.to_le_bytes()); // controls
        cfg
    }

    fn u32_at(bytes: &[u8], off: usize) -> u32 {
        u32::from_le_bytes(bytes[off..off + 4].try_into().unwrap())
    }

    fn pcm_info(id: u32) -> [u8; PCM_INFO_SIZE] {
        debug_assert_eq!(id, 0);
        let mut out = [0u8; PCM_INFO_SIZE];
        out[0..4].copy_from_slice(&0u32.to_le_bytes()); // hda_fn_nid
        out[4..8].copy_from_slice(&0u32.to_le_bytes()); // features
        out[8..16].copy_from_slice(&SUPPORTED_FORMATS.to_le_bytes());
        out[16..24].copy_from_slice(&SUPPORTED_RATES.to_le_bytes());
        out[24] = D_OUTPUT;
        out[25] = 1; // channels_min
        out[26] = 2; // channels_max
        out
    }

    fn chmap_info(id: u32) -> [u8; CHMAP_INFO_SIZE] {
        let mut out = [0u8; CHMAP_INFO_SIZE];
        out[0..4].copy_from_slice(&0u32.to_le_bytes()); // hda_fn_nid
        out[4] = D_OUTPUT;
        if id == 0 {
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
        if stream_id != 0
            || features != 0
            || !(1..=2).contains(&channels)
            || !matches!(self.stream_state, StreamState::Idle | StreamState::Prepared)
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
        self.params = Some(params);
        self.stream_state = StreamState::Idle;
        S_OK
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
                    1,
                    PCM_INFO_SIZE,
                    |id, buf| buf.extend_from_slice(&Self::pcm_info(id)),
                    write_len,
                ),
                R_CHMAP_INFO => Self::query_info(
                    &chain.read,
                    2,
                    CHMAP_INFO_SIZE,
                    |id, buf| buf.extend_from_slice(&Self::chmap_info(id)),
                    write_len,
                ),
                R_PCM_SET_PARAMS => self.set_params(&chain.read).to_le_bytes().to_vec(),
                R_PCM_PREPARE => {
                    let status = if chain.read.len() != 8 || Self::u32_at(&chain.read, 4) != 0 {
                        S_BAD_MSG
                    } else if let Some(params) = self.params
                        && matches!(self.stream_state, StreamState::Idle | StreamState::Prepared)
                    {
                        self.stream_state = StreamState::Prepared;
                        self.backend.send(AudioCmd::Prepare {
                            generation: self.generation,
                            params,
                        });
                        S_OK
                    } else {
                        S_BAD_MSG
                    };
                    status.to_le_bytes().to_vec()
                }
                R_PCM_START => {
                    let status = if chain.read.len() != 8 || Self::u32_at(&chain.read, 4) != 0 {
                        S_BAD_MSG
                    } else if matches!(
                        self.stream_state,
                        StreamState::Prepared | StreamState::Stopped
                    ) {
                        self.stream_state = StreamState::Started;
                        self.backend.send(AudioCmd::Start {
                            generation: self.generation,
                        });
                        S_OK
                    } else {
                        S_BAD_MSG
                    };
                    status.to_le_bytes().to_vec()
                }
                R_PCM_STOP => {
                    let status = if chain.read.len() != 8 || Self::u32_at(&chain.read, 4) != 0 {
                        S_BAD_MSG
                    } else if self.stream_state == StreamState::Started {
                        self.stream_state = StreamState::Stopped;
                        self.backend.send(AudioCmd::Stop {
                            generation: self.generation,
                        });
                        S_OK
                    } else {
                        S_BAD_MSG
                    };
                    status.to_le_bytes().to_vec()
                }
                R_PCM_RELEASE => {
                    let status = if chain.read.len() != 8 || Self::u32_at(&chain.read, 4) != 0 {
                        S_BAD_MSG
                    } else {
                        // Complete all in-flight txq buffers before signaling RELEASE completion.
                        self.generation = self.generation.wrapping_add(1);
                        self.backend.send(AudioCmd::Release {
                            generation: self.generation,
                        });
                        self.flush_tx(pci, ram, sink)?;
                        self.stream_state = StreamState::Idle;
                        S_OK
                    };
                    status.to_le_bytes().to_vec()
                }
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

    fn handle_rx(&mut self, pci: &mut PciCore, ram: &Ram, sink: &dyn InterruptSink) -> Result<()> {
        let count = self.queues[RXQ].available(ram)?;
        if count == 0 {
            return Ok(());
        }
        let q = &mut self.queues[RXQ];
        let start = q.last;
        for _ in 0..count {
            let head = q.next_head(ram, 0)?;
            let chain = q.chain(ram, head, MAX_TX_READ, MAX_TX_WRITE)?;
            let written = if chain.write_len() >= 8 {
                let mut status = [0u8; 8];
                status[0..4].copy_from_slice(&S_BAD_MSG.to_le_bytes());
                write_out(ram, &chain.write, &status)? as u32
            } else {
                0
            };
            q.complete(ram, head, written)?;
        }
        if q.last != start && q.publish(ram)? {
            pci.signal_queue(RXQ, &mut self.isr, sink);
        }
        Ok(())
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
    pub(crate) fn new(backend: Box<dyn AudioBackend>) -> Self {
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
            state: Transport::new(backend),
            silent: false,
        }
    }

    /// Stop playing until the next `poll`. The device keeps the buffers that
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
        let sink = crate::ioapic::TestSink::new();
        let state = Arc::new(Mutex::new(MockState::default()));
        let mut dev = Sound::new(Box::new(MockBackend(state.clone())));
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
        let mut dev = Sound::new(Box::new(MockBackend(mock.clone())));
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
}
