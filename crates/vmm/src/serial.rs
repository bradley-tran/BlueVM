//! Modern virtio-console (`virtio-serial`) PCI device (`1af4:1043`) with
//! `VIRTIO_CONSOLE_F_MULTIPORT`. Exposes a single named port
//! `com.redhat.spice.0` for the SPICE VDAgent clipboard protocol.
use crate::{machine::Ram, pci::extract};
use anyhow::{Result, ensure};
use std::{
    collections::VecDeque,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

pub const IRQ: u8 = 3;
pub const PORT_NAME_BYTES: &[u8] = b"com.redhat.spice.0";

const VERSION_1: u64 = 1 << 32;
const INDIRECT_DESC: u64 = 1 << 28;
const MULTIPORT: u64 = 1 << 1;
const OFFERED: u64 = VERSION_1 | INDIRECT_DESC | MULTIPORT;

const FEATURES_OK: u8 = 8;
const DRIVER_OK: u8 = 4;
const NEEDS_RESET: u8 = 64;
const FAILED: u8 = 128;

const MAX_QUEUE: u16 = 128;
const MAX_INDIRECT: usize = 512;
const NUM_QUEUES: usize = 4;
const PORT0_RX: usize = 0;
const PORT0_TX: usize = 1;
const CTRL_RX: usize = 2;
const CTRL_TX: usize = 3;

const MAX_TX_CHAIN: usize = 1 << 20;
const MAX_RX_CHAIN: usize = 1 << 20;
const MAX_RX_BUFFER: usize = 20 << 20;

const NOTIFY: usize = 56;
const ISR: usize = 64;
const DEVICE: usize = 68;
const DEVICE_LEN: usize = 12;
const PCI_CFG: usize = 0x84;

const CTRL_DEVICE_READY: u16 = 0;
const CTRL_PORT_ADD: u16 = 1;
const CTRL_PORT_READY: u16 = 3;
const CTRL_PORT_OPEN: u16 = 6;
const CTRL_PORT_NAME: u16 = 7;

pub(crate) enum ClipboardCmd {
    GuestConnected,
    GuestDisconnected,
    GuestBytes(Vec<u8>),
    SyncActive(bool),
    Reset,
}

pub(crate) enum ClipboardDone {
    HostBytes(Vec<u8>),
    Ready(bool),
}

pub(crate) trait ClipboardBackend: Send {
    fn send(&mut self, cmd: ClipboardCmd);
    fn try_recv(&mut self) -> Option<ClipboardDone>;
}

struct Chain {
    read: Vec<u8>,
    write: Vec<(u64, usize)>,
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

fn encode_ctrl(id: u32, event: u16, value: u16, extra: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + extra.len());
    out.extend_from_slice(&id.to_le_bytes());
    out.extend_from_slice(&event.to_le_bytes());
    out.extend_from_slice(&value.to_le_bytes());
    out.extend_from_slice(extra);
    out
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
            "invalid virtio-console queue size"
        );
        let n = usize::from(self.size);
        for (base, align, len) in [
            (self.desc, 16, 16 * n),
            (self.avail, 2, 6 + 2 * n),
            (self.used, 4, 6 + 8 * n),
        ] {
            ensure!(base.is_multiple_of(align), "misaligned virtio-console ring");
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
                "invalid virtio-console descriptor chain"
            );
            count += 1;
            let d = table_base + 16 * u64::from(index);
            let addr = u64::from_le_bytes(ram.read(d)?);
            let len = u32::from_le_bytes(ram.read(d + 8)?) as usize;
            let flags = u16::from_le_bytes(ram.read(d + 12)?);
            ensure!(
                flags & !3 == 0,
                "unsupported virtio-console descriptor flags"
            );
            ram.check_range(addr, len)?;
            if flags & 2 != 0 {
                seen_write = true;
                write_total = write_total
                    .checked_add(len)
                    .filter(|&n| n <= max_write)
                    .ok_or_else(|| anyhow::anyhow!("oversized virtio-console write chain"))?;
                write.push((addr, len));
            } else {
                ensure!(!seen_write, "readable descriptor after writable");
                let start = read.len();
                let end = start
                    .checked_add(len)
                    .filter(|&n| n <= max_read)
                    .ok_or_else(|| anyhow::anyhow!("oversized virtio-console read chain"))?;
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
        ensure!(head < self.size, "bad virtio-console descriptor head");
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

struct Transport {
    feature_select: u32,
    driver_select: u32,
    features: u64,
    status: u8,
    isr: u8,
    selected: u16,
    queues: [Ring; NUM_QUEUES],
    guest_open: bool,
    ready: bool,
    ctrl_to_guest: VecDeque<Vec<u8>>,
    rx_to_guest: VecDeque<u8>,
    paused: Arc<AtomicBool>,
    last_sync_active: Option<bool>,
    backend: Box<dyn ClipboardBackend>,
}

impl Transport {
    fn new(backend: Box<dyn ClipboardBackend>, paused: Arc<AtomicBool>) -> Self {
        Self {
            feature_select: 0,
            driver_select: 0,
            features: 0,
            status: 0,
            isr: 0,
            selected: 0,
            queues: [Ring::default(); NUM_QUEUES],
            guest_open: false,
            ready: false,
            ctrl_to_guest: VecDeque::new(),
            rx_to_guest: VecDeque::new(),
            paused,
            last_sync_active: None,
            backend,
        }
    }

    fn reset(&mut self) {
        self.backend.send(ClipboardCmd::Reset);
        self.feature_select = 0;
        self.driver_select = 0;
        self.features = 0;
        self.status = 0;
        self.isr = 0;
        self.selected = 0;
        self.queues = [Ring::default(); NUM_QUEUES];
        self.guest_open = false;
        self.ready = false;
        self.ctrl_to_guest.clear();
        self.rx_to_guest.clear();
        self.last_sync_active = None;
    }

    fn driver_ok(&self) -> bool {
        self.status & (DRIVER_OK | FEATURES_OK | NEEDS_RESET | FAILED) == DRIVER_OK | FEATURES_OK
    }

    fn device_config(&self) -> [u8; DEVICE_LEN] {
        let mut cfg = [0u8; DEVICE_LEN];
        cfg[4..8].copy_from_slice(&1u32.to_le_bytes()); // max_nr_ports = 1
        cfg
    }

    fn sync_active(&mut self, console_visible: bool) {
        let active = console_visible && !self.paused.load(Ordering::Acquire);
        if self.last_sync_active != Some(active) {
            self.last_sync_active = Some(active);
            self.backend.send(ClipboardCmd::SyncActive(active));
        }
    }

    fn handle_ctrl_tx(&mut self, ram: &Ram) -> Result<()> {
        let mut q = self.queues[CTRL_TX];
        if !q.enabled {
            return Ok(());
        }
        let allow_indirect = self.features & INDIRECT_DESC != 0;
        let avail_idx = ram.load_index(q.avail + 2)?;
        let pending = avail_idx.wrapping_sub(q.last);
        ensure!(pending <= q.size, "virtio-console ctrl_tx overflow");
        let mut changed = false;
        for _ in 0..pending {
            let slot = u64::from(q.last) % u64::from(q.size);
            let head = u16::from_le_bytes(ram.read(q.avail + 4 + 2 * slot)?);
            let chain = q.chain(ram, head, allow_indirect, 4096, 4096)?;
            if chain.read.len() >= 8 {
                let id = u32::from_le_bytes(chain.read[0..4].try_into().unwrap());
                let event = u16::from_le_bytes(chain.read[4..6].try_into().unwrap());
                let value = u16::from_le_bytes(chain.read[6..8].try_into().unwrap());
                match event {
                    CTRL_DEVICE_READY if value != 0 => {
                        self.ctrl_to_guest
                            .push_back(encode_ctrl(0, CTRL_PORT_ADD, 0, &[]));
                    }
                    CTRL_PORT_READY if id == 0 && value != 0 => {
                        self.ctrl_to_guest.push_back(encode_ctrl(
                            0,
                            CTRL_PORT_NAME,
                            1,
                            PORT_NAME_BYTES,
                        ));
                        self.ctrl_to_guest
                            .push_back(encode_ctrl(0, CTRL_PORT_OPEN, 1, &[]));
                    }
                    CTRL_PORT_OPEN if id == 0 => {
                        if value != 0 {
                            if !self.guest_open {
                                self.guest_open = true;
                                self.rx_to_guest.clear();
                                self.backend.send(ClipboardCmd::GuestConnected);
                            }
                        } else if self.guest_open {
                            self.guest_open = false;
                            self.ready = false;
                            self.rx_to_guest.clear();
                            self.backend.send(ClipboardCmd::GuestDisconnected);
                        }
                    }
                    _ => (),
                }
            }
            q.complete(ram, head, 0)?;
            changed = true;
        }
        self.queues[CTRL_TX] = q;
        if changed && self.queues[CTRL_TX].publish(ram)? {
            self.isr |= 1;
        }
        self.flush_ctrl_rx(ram)
    }

    fn flush_ctrl_rx(&mut self, ram: &Ram) -> Result<()> {
        let mut q = self.queues[CTRL_RX];
        if !q.enabled || self.ctrl_to_guest.is_empty() {
            return Ok(());
        }
        let allow_indirect = self.features & INDIRECT_DESC != 0;
        let avail_idx = ram.load_index(q.avail + 2)?;
        let pending = avail_idx.wrapping_sub(q.last);
        ensure!(pending <= q.size, "virtio-console ctrl_rx overflow");
        let mut changed = false;
        for _ in 0..pending {
            let Some(msg) = self.ctrl_to_guest.front() else {
                break;
            };
            let slot = u64::from(q.last) % u64::from(q.size);
            let head = u16::from_le_bytes(ram.read(q.avail + 4 + 2 * slot)?);
            let chain = q.chain(ram, head, allow_indirect, 0, 4096)?;
            let cap: usize = chain.write.iter().map(|(_, n)| *n).sum();
            ensure!(cap >= msg.len(), "virtio-console ctrl_rx buffer too small");
            let msg = self.ctrl_to_guest.pop_front().unwrap();
            let written = write_out(ram, &chain.write, &msg)? as u32;
            q.complete(ram, head, written)?;
            changed = true;
        }
        self.queues[CTRL_RX] = q;
        if changed && self.queues[CTRL_RX].publish(ram)? {
            self.isr |= 1;
        }
        Ok(())
    }

    fn handle_port0_tx(&mut self, ram: &Ram) -> Result<()> {
        let mut q = self.queues[PORT0_TX];
        if !q.enabled {
            return Ok(());
        }
        let allow_indirect = self.features & INDIRECT_DESC != 0;
        let avail_idx = ram.load_index(q.avail + 2)?;
        let pending = avail_idx.wrapping_sub(q.last);
        ensure!(pending <= q.size, "virtio-console port0_tx overflow");
        let mut changed = false;
        for _ in 0..pending {
            let slot = u64::from(q.last) % u64::from(q.size);
            let head = u16::from_le_bytes(ram.read(q.avail + 4 + 2 * slot)?);
            let chain = q.chain(ram, head, allow_indirect, MAX_TX_CHAIN, 0)?;
            if self.guest_open && !chain.read.is_empty() {
                self.backend.send(ClipboardCmd::GuestBytes(chain.read));
            }
            q.complete(ram, head, 0)?;
            changed = true;
        }
        self.queues[PORT0_TX] = q;
        if changed && self.queues[PORT0_TX].publish(ram)? {
            self.isr |= 1;
        }
        Ok(())
    }

    fn flush_port0_rx(&mut self, ram: &Ram) -> Result<()> {
        let mut q = self.queues[PORT0_RX];
        if !q.enabled || self.rx_to_guest.is_empty() {
            return Ok(());
        }
        let allow_indirect = self.features & INDIRECT_DESC != 0;
        let avail_idx = ram.load_index(q.avail + 2)?;
        let pending = avail_idx.wrapping_sub(q.last);
        ensure!(pending <= q.size, "virtio-console port0_rx overflow");
        let mut changed = false;
        for _ in 0..pending {
            if self.rx_to_guest.is_empty() {
                break;
            }
            let slot = u64::from(q.last) % u64::from(q.size);
            let head = u16::from_le_bytes(ram.read(q.avail + 4 + 2 * slot)?);
            let chain = q.chain(ram, head, allow_indirect, 0, MAX_RX_CHAIN)?;
            let mut written = 0usize;
            for &(addr, len) in &chain.write {
                if self.rx_to_guest.is_empty() {
                    break;
                }
                let take = len.min(self.rx_to_guest.len());
                let buf: Vec<u8> = self.rx_to_guest.drain(..take).collect();
                ram.put(addr, &buf)?;
                written += take;
            }
            q.complete(ram, head, written as u32)?;
            changed = true;
        }
        self.queues[PORT0_RX] = q;
        if changed && self.queues[PORT0_RX].publish(ram)? {
            self.isr |= 1;
        }
        Ok(())
    }

    fn poll_backend(&mut self, ram: &Ram) -> Result<()> {
        while let Some(done) = self.backend.try_recv() {
            match done {
                ClipboardDone::Ready(r) => self.ready = r && self.guest_open,
                ClipboardDone::HostBytes(bytes) => {
                    if self.guest_open
                        && self.rx_to_guest.len().saturating_add(bytes.len()) <= MAX_RX_BUFFER
                    {
                        self.rx_to_guest.extend(bytes);
                    }
                }
            }
        }
        if !self.driver_ok() {
            return Ok(());
        }
        self.flush_ctrl_rx(ram)?;
        self.flush_port0_rx(ram)
    }

    fn process(&mut self, ram: &Ram, index: usize) -> Result<()> {
        if !self.driver_ok() || index >= NUM_QUEUES {
            return Ok(());
        }
        match index {
            PORT0_RX => self.flush_port0_rx(ram),
            PORT0_TX => self.handle_port0_tx(ram),
            CTRL_RX => self.flush_ctrl_rx(ram),
            CTRL_TX => self.handle_ctrl_tx(ram),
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
                            (28, 2) if v == 1 => q.enable(ram)?,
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
                0 => (INDIRECT_DESC | MULTIPORT) as u32,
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

pub struct Serial {
    config: [u8; 256],
    probing: bool,
    state: Transport,
}

impl Serial {
    pub(crate) fn new(backend: Box<dyn ClipboardBackend>, paused: Arc<AtomicBool>) -> Self {
        let mut c = [0u8; 256];
        c[..4].copy_from_slice(&0x1043_1af4u32.to_le_bytes());
        c[4] = 5; // I/O space + bus master
        c[6] = 0x10; // capabilities list
        c[8] = 1; // revision
        c[10] = 0x80; // communication controller, other
        c[11] = 0x07;
        c[16..20].copy_from_slice(&0x1701u32.to_le_bytes());
        c[44..48].copy_from_slice(&0x0003_1af4u32.to_le_bytes());
        c[52] = 0x40;
        c[60] = IRQ;
        c[61] = 1;
        for (pos, next, kind, offset, len) in [
            (0x40, 0x50, 1, 0, 56),
            (0x50, 0x64, 2, NOTIFY, 8),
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
            state: Transport::new(backend, paused),
        }
    }

    pub fn ready(&self) -> bool {
        self.state.ready
    }

    pub fn sync_active(&mut self, console_visible: bool) {
        self.state.sync_active(console_visible);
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
            tracing::warn!(%error, "disabling invalid virtio-console queue");
            self.state.status |= NEEDS_RESET;
            self.state.isr |= 2;
            self.state.ctrl_to_guest.clear();
            self.state.rx_to_guest.clear();
            0
        });
        (value, (old == 0 && self.state.isr != 0).then_some(IRQ))
    }

    pub fn poll(&mut self, ram: &Ram) -> Option<u8> {
        let old = self.state.isr;
        let result = self.state.poll_backend(ram).map(|_| 0);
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
    use std::sync::Mutex;

    const Q_SIZE: u16 = 8;

    fn q_base(idx: usize) -> u64 {
        0x10000 + idx as u64 * 0x4000
    }

    fn put_desc(ram: &Ram, base: u64, slot: u16, addr: u64, len: u32, flags: u16) {
        let d = base + 16 * u64::from(slot);
        ram.put(d, &addr.to_le_bytes()).unwrap();
        ram.put(d + 8, &len.to_le_bytes()).unwrap();
        ram.put(d + 12, &flags.to_le_bytes()).unwrap();
        ram.put(d + 14, &0u16.to_le_bytes()).unwrap();
    }

    fn post_avail(ram: &Ram, queue: usize, head: u16) {
        let base = q_base(queue);
        let avail_idx = ram.load_index(base + 0x1002).unwrap();
        let slot = u64::from(avail_idx % Q_SIZE);
        ram.put(base + 0x1004 + 2 * slot, &head.to_le_bytes())
            .unwrap();
        ram.store_index(base + 0x1002, avail_idx.wrapping_add(1))
            .unwrap();
    }

    fn pop_used(ram: &Ram, queue: usize, idx: u16) -> (u32, u32) {
        let base = q_base(queue);
        let slot = base + 0x2004 + 8 * u64::from(idx % Q_SIZE);
        (
            u32::from_le_bytes(ram.read(slot).unwrap()),
            u32::from_le_bytes(ram.read(slot + 4).unwrap()),
        )
    }

    fn configure(dev: &mut Serial, ram: &Ram) {
        let features = OFFERED;
        dev.io(ram, 20, 1, Some(0));
        dev.io(ram, 8, 4, Some(0));
        dev.io(ram, 12, 4, Some(features as u32));
        dev.io(ram, 8, 4, Some(1));
        dev.io(ram, 12, 4, Some((features >> 32) as u32));
        dev.io(ram, 20, 1, Some(u32::from(FEATURES_OK)));
        assert_ne!(dev.io(ram, 20, 1, None).0 as u8 & FEATURES_OK, 0);
        for idx in 0..NUM_QUEUES {
            let base = q_base(idx);
            dev.io(ram, 22, 2, Some(idx as u32));
            dev.io(ram, 24, 2, Some(u32::from(Q_SIZE)));
            dev.io(ram, 32, 4, Some(base as u32));
            dev.io(ram, 36, 4, Some(0));
            dev.io(ram, 40, 4, Some((base + 0x1000) as u32));
            dev.io(ram, 44, 4, Some(0));
            dev.io(ram, 48, 4, Some((base + 0x2000) as u32));
            dev.io(ram, 52, 4, Some(0));
            dev.io(ram, 28, 2, Some(1));
        }
        dev.io(ram, 20, 1, Some(u32::from(FEATURES_OK | DRIVER_OK)));
    }

    #[derive(Default)]
    struct MockState {
        cmds: Vec<ClipboardCmd>,
        done: VecDeque<ClipboardDone>,
    }

    struct MockBackend(Arc<Mutex<MockState>>);

    impl ClipboardBackend for MockBackend {
        fn send(&mut self, cmd: ClipboardCmd) {
            self.0.lock().unwrap().cmds.push(cmd);
        }
        fn try_recv(&mut self) -> Option<ClipboardDone> {
            self.0.lock().unwrap().done.pop_front()
        }
    }

    #[test]
    fn pci_config_and_multiport_handshake() {
        let ram = Ram::new(4 << 20).unwrap();
        let state = Arc::new(Mutex::new(MockState::default()));
        let paused = Arc::new(AtomicBool::new(false));
        let mut dev = Serial::new(Box::new(MockBackend(state.clone())), paused.clone());

        assert_eq!(dev.pci(&ram, 0, 4, None).0, 0x1043_1af4);
        assert_eq!(dev.pci(&ram, 10, 2, None).0, 0x0780);
        assert_eq!(dev.pci(&ram, 44, 4, None).0, 0x0003_1af4);
        assert_eq!(dev.pci(&ram, 16, 4, None).0, 0x1701);
        assert_eq!(dev.pci(&ram, 60, 1, None).0, u32::from(IRQ));
        assert_eq!(dev.pci(&ram, 0x5c, 4, None).0, 8); // notify cap len = 8
        assert_eq!(dev.io(&ram, DEVICE + 4, 4, None).0, 1); // max_nr_ports

        configure(&mut dev, &ram);

        // Post 3 CTRL_RX buffers.
        for i in 0..3u16 {
            put_desc(
                &ram,
                q_base(CTRL_RX),
                i,
                0x30000 + u64::from(i) * 256,
                256,
                2,
            );
            post_avail(&ram, CTRL_RX, i);
        }

        // Send DEVICE_READY(1).
        let msg = encode_ctrl(0, CTRL_DEVICE_READY, 1, &[]);
        ram.put(0x40000, &msg).unwrap();
        put_desc(&ram, q_base(CTRL_TX), 0, 0x40000, msg.len() as u32, 0);
        post_avail(&ram, CTRL_TX, 0);
        let (_, irq) = dev.io(&ram, NOTIFY, 2, Some(CTRL_TX as u32));
        assert_eq!(irq, Some(IRQ));
        dev.io(&ram, ISR, 1, None);

        // Verify PORT_ADD(0).
        assert_eq!(pop_used(&ram, CTRL_RX, 0), (0, 8));
        assert_eq!(
            ram.read::<8>(0x30000).unwrap(),
            encode_ctrl(0, CTRL_PORT_ADD, 0, &[])[..]
        );

        // Send PORT_READY(0, 1).
        let msg = encode_ctrl(0, CTRL_PORT_READY, 1, &[]);
        ram.put(0x40010, &msg).unwrap();
        put_desc(&ram, q_base(CTRL_TX), 1, 0x40010, msg.len() as u32, 0);
        post_avail(&ram, CTRL_TX, 1);
        dev.io(&ram, NOTIFY, 2, Some(CTRL_TX as u32));

        // Verify PORT_NAME("com.redhat.spice.0") then PORT_OPEN(1).
        let (_, name_len) = pop_used(&ram, CTRL_RX, 1);
        let mut name_buf = vec![0u8; name_len as usize];
        ram.get(0x30100, &mut name_buf).unwrap();
        assert_eq!(&name_buf[8..], PORT_NAME_BYTES);
        assert_eq!(pop_used(&ram, CTRL_RX, 2), (2, 8));
        assert_eq!(
            ram.read::<8>(0x30200).unwrap(),
            encode_ctrl(0, CTRL_PORT_OPEN, 1, &[])[..]
        );

        // Guest opens port 0 -> backend receives GuestConnected.
        let msg = encode_ctrl(0, CTRL_PORT_OPEN, 1, &[]);
        ram.put(0x40020, &msg).unwrap();
        put_desc(&ram, q_base(CTRL_TX), 2, 0x40020, msg.len() as u32, 0);
        post_avail(&ram, CTRL_TX, 2);
        dev.io(&ram, NOTIFY, 2, Some(CTRL_TX as u32));
        assert!(matches!(
            state.lock().unwrap().cmds.last(),
            Some(ClipboardCmd::GuestConnected)
        ));

        // Stream 10 bytes across two 6-byte PORT0_RX buffers (testing refill).
        state
            .lock()
            .unwrap()
            .done
            .push_back(ClipboardDone::Ready(true));
        state
            .lock()
            .unwrap()
            .done
            .push_back(ClipboardDone::HostBytes(b"0123456789".to_vec()));
        put_desc(&ram, q_base(PORT0_RX), 0, 0x50000, 6, 2);
        post_avail(&ram, PORT0_RX, 0);
        dev.io(&ram, ISR, 1, None);
        assert_eq!(dev.poll(&ram), Some(IRQ));
        assert!(dev.ready());
        assert_eq!(pop_used(&ram, PORT0_RX, 0), (0, 6));
        assert_eq!(&ram.read::<6>(0x50000).unwrap(), b"012345");

        put_desc(&ram, q_base(PORT0_RX), 1, 0x50100, 6, 2);
        post_avail(&ram, PORT0_RX, 1);
        dev.io(&ram, ISR, 1, None);
        let (_, irq) = dev.io(&ram, NOTIFY, 2, Some(PORT0_RX as u32));
        assert_eq!(irq, Some(IRQ));
        assert_eq!(pop_used(&ram, PORT0_RX, 1), (1, 4));
        assert_eq!(&ram.read::<4>(0x50100).unwrap(), b"6789");

        // sync_active transitions respect both console visibility and paused.
        dev.sync_active(true);
        assert!(matches!(
            state.lock().unwrap().cmds.last(),
            Some(ClipboardCmd::SyncActive(true))
        ));
        paused.store(true, Ordering::Release);
        dev.sync_active(true);
        assert!(matches!(
            state.lock().unwrap().cmds.last(),
            Some(ClipboardCmd::SyncActive(false))
        ));
        paused.store(false, Ordering::Release);
        dev.sync_active(false);
        assert_eq!(
            state
                .lock()
                .unwrap()
                .cmds
                .iter()
                .filter(|c| matches!(c, ClipboardCmd::SyncActive(_)))
                .count(),
            2
        );

        // Guest sends PORT0_TX bytes.
        ram.put(0x60000, b"hello").unwrap();
        put_desc(&ram, q_base(PORT0_TX), 0, 0x60000, 5, 0);
        post_avail(&ram, PORT0_TX, 0);
        dev.io(&ram, NOTIFY, 2, Some(PORT0_TX as u32));
        assert!(matches!(
            state.lock().unwrap().cmds.last(),
            Some(ClipboardCmd::GuestBytes(b)) if b == b"hello"
        ));
    }

    #[test]
    fn malformed_ring_sets_needs_reset() {
        let ram = Ram::new(2 << 20).unwrap();
        let state = Arc::new(Mutex::new(MockState::default()));
        let mut dev = Serial::new(
            Box::new(MockBackend(state)),
            Arc::new(AtomicBool::new(false)),
        );
        dev.io(&ram, 22, 2, Some(0));
        dev.io(&ram, 24, 2, Some(3)); // not power of two
        let (_, irq) = dev.io(&ram, 28, 2, Some(1));
        assert_eq!(irq, Some(IRQ));
        assert_ne!(dev.io(&ram, 20, 1, None).0 as u8 & NEEDS_RESET, 0);
    }
}
