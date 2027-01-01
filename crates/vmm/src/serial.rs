//! Modern virtio-console (`virtio-serial`) PCI device (`1af4:1043`) with
//! `VIRTIO_CONSOLE_F_MULTIPORT`, MSI-X, and level INTx fallback. Port 0,
//! `com.redhat.spice.0`, carries the SPICE VDAgent protocol for the clipboard and files, and is only
//! announced with a clipboard. Port 1 connects the QEMU guest agent.
use crate::{
    agent::{self, Agent, AgentSession, Reclaim, Wake},
    ioapic::InterruptSink,
    machine::Ram,
    pci::extract,
    state::saved,
    vdagent::SavedEngine,
    virtio::{DeviceSpec, NO_VECTOR, PciCore, PciStep},
};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::VecDeque,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{SyncSender, sync_channel},
    },
    time::Duration,
};

pub const SLOT: u8 = 8;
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
/// Enough for the longest chain in single pages.
const MAX_INDIRECT: usize = MAX_AGENT_CHAIN >> 12;
const NUM_QUEUES: usize = 6;
const CTRL_RX: usize = 2;
const CTRL_TX: usize = 3;

const NUM_PORTS: usize = 2;
const CLIPBOARD: usize = 0;
const AGENT: usize = 1;
// The control queues sit between those of the first and the second port.
const PORT_RX: [usize; NUM_PORTS] = [0, 4];
const PORT_TX: [usize; NUM_PORTS] = [1, 5];

const MAX_TX_CHAIN: usize = 1 << 20;
/// Windows sends each reply of the agent at once, and the output of a command
/// can take 43 MiB.
const MAX_AGENT_CHAIN: usize = 64 << 20;
const MAX_RX_CHAIN: usize = 1 << 20;
const MAX_RX_BUFFER: usize = 20 << 20;
/// More of a file follows once less than this is waiting for the guest.
const LOW_RX_BUFFER: usize = 128 << 10;

const NOTIFY: usize = 56;
const NOTIFY_LEN: usize = 2 * NUM_QUEUES;
const ISR: usize = NOTIFY + NOTIFY_LEN;
const DEVICE: usize = ISR + 4;
const DEVICE_LEN: usize = 12;

const SAVE_TIMEOUT: Duration = Duration::from_secs(10);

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
    /// The guest has taken most of the last `FileBytes`.
    FilesTaken,
    /// Answered after every earlier command.
    Save(SyncSender<SavedEngine>),
    Restore(Box<SavedEngine>),
}

pub(crate) enum ClipboardDone {
    HostBytes(Vec<u8>),
    /// Parts of files. These are never dropped, because the next ones only come
    /// after `FilesTaken`.
    FileBytes(Vec<u8>),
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
        crate::virtio::publish(ram, self.used, self.avail, self.last)
    }
}

#[derive(Clone, Default, Serialize, Deserialize)]
struct Port {
    open: bool,
    to_guest: VecDeque<u8>,
}

struct Transport {
    feature_select: u32,
    driver_select: u32,
    features: u64,
    status: u8,
    isr: u8,
    selected: u16,
    queues: [Ring; NUM_QUEUES],
    ports: [Port; NUM_PORTS],
    ready: bool,
    ctrl_to_guest: VecDeque<Vec<u8>>,
    paused: Arc<AtomicBool>,
    last_sync_active: Option<bool>,
    file_bytes: bool,
    backend: Option<Box<dyn ClipboardBackend>>,
    agent: Agent,
    clock_is_local: bool,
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
        ports: [Port; NUM_PORTS],
        ready: bool,
        ctrl_to_guest: VecDeque<Vec<u8>>,
    }
}

#[derive(Serialize, Deserialize)]
pub struct SavedSerial {
    pci: PciCore,
    fields: Fields,
    /// Missing if the clipboard did not respond in time.
    clipboard: Option<SavedEngine>,
}

impl Transport {
    fn new(backend: Option<Box<dyn ClipboardBackend>>, paused: Arc<AtomicBool>) -> Self {
        Self {
            feature_select: 0,
            driver_select: 0,
            features: 0,
            status: 0,
            isr: 0,
            selected: 0,
            queues: [Ring::default(); NUM_QUEUES],
            ports: Default::default(),
            ready: false,
            ctrl_to_guest: VecDeque::new(),
            paused,
            last_sync_active: None,
            file_bytes: false,
            backend,
            agent: Agent::default(),
            clock_is_local: false,
        }
    }

    fn send(&mut self, cmd: ClipboardCmd) {
        if let Some(backend) = &mut self.backend {
            backend.send(cmd);
        }
    }

    fn port_name(&self, port: usize) -> Option<&'static [u8]> {
        match port {
            CLIPBOARD if self.backend.is_some() => Some(PORT_NAME_BYTES),
            AGENT => Some(agent::PORT_NAME),
            _ => None,
        }
    }

    fn set_open(&mut self, port: usize, open: bool) {
        if self.ports[port].open == open {
            return;
        }
        self.ports[port].open = open;
        self.ports[port].to_guest.clear();
        match port {
            AGENT => {
                self.agent.reconnect();
                if open && self.clock_is_local && !self.agent.answered {
                    self.agent.correct_clock();
                }
            }
            _ if open => self.send(ClipboardCmd::GuestConnected),
            _ => {
                self.ready = false;
                self.send(ClipboardCmd::GuestDisconnected);
            }
        }
    }

    fn reset(&mut self) {
        self.send(ClipboardCmd::Reset);
        self.feature_select = 0;
        self.driver_select = 0;
        self.features = 0;
        self.status = 0;
        self.isr = 0;
        self.selected = 0;
        self.queues = [Ring::default(); NUM_QUEUES];
        self.ports = Default::default();
        self.ready = false;
        self.ctrl_to_guest.clear();
        self.last_sync_active = None;
        self.agent.reset();
    }

    fn features_ok(&self) -> bool {
        self.status & (FEATURES_OK | NEEDS_RESET | FAILED) == FEATURES_OK
    }

    fn driver_ok(&self) -> bool {
        self.status & (DRIVER_OK | FEATURES_OK | NEEDS_RESET | FAILED) == DRIVER_OK | FEATURES_OK
    }

    fn device_config(&self) -> [u8; DEVICE_LEN] {
        let mut cfg = [0u8; DEVICE_LEN];
        cfg[4..8].copy_from_slice(&(NUM_PORTS as u32).to_le_bytes()); // max_nr_ports
        cfg
    }

    fn sync_active(&mut self, console_visible: bool) {
        let active = console_visible && !self.paused.load(Ordering::Acquire);
        if self.last_sync_active != Some(active) {
            self.last_sync_active = Some(active);
            self.send(ClipboardCmd::SyncActive(active));
        }
    }

    fn handle_ctrl_tx(
        &mut self,
        pci: &mut PciCore,
        ram: &Ram,
        sink: &dyn InterruptSink,
    ) -> Result<()> {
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
                        for port in 0..NUM_PORTS {
                            if self.port_name(port).is_some() {
                                let msg = encode_ctrl(port as u32, CTRL_PORT_ADD, 0, &[]);
                                self.ctrl_to_guest.push_back(msg);
                            }
                        }
                    }
                    CTRL_PORT_READY if value != 0 => {
                        if let Some(name) = self.port_name(id as usize) {
                            self.ctrl_to_guest
                                .push_back(encode_ctrl(id, CTRL_PORT_NAME, 1, name));
                            // An agent would poll a port without a host side.
                            self.ctrl_to_guest
                                .push_back(encode_ctrl(id, CTRL_PORT_OPEN, 1, &[]));
                        }
                    }
                    CTRL_PORT_OPEN if self.port_name(id as usize).is_some() => {
                        self.set_open(id as usize, value != 0);
                    }
                    _ => (),
                }
            }
            q.complete(ram, head, 0)?;
            changed = true;
        }
        self.queues[CTRL_TX] = q;
        if changed && self.queues[CTRL_TX].publish(ram)? {
            pci.signal_queue(CTRL_TX, &mut self.isr, sink);
        }
        self.flush_ctrl_rx(pci, ram, sink)
    }

    fn flush_ctrl_rx(
        &mut self,
        pci: &mut PciCore,
        ram: &Ram,
        sink: &dyn InterruptSink,
    ) -> Result<()> {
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
            pci.signal_queue(CTRL_RX, &mut self.isr, sink);
        }
        Ok(())
    }

    fn handle_port_tx(
        &mut self,
        pci: &mut PciCore,
        ram: &Ram,
        port: usize,
        sink: &dyn InterruptSink,
    ) -> Result<()> {
        let queue = PORT_TX[port];
        let mut q = self.queues[queue];
        if !q.enabled {
            return Ok(());
        }
        let allow_indirect = self.features & INDIRECT_DESC != 0;
        // The agent takes all data at once, but the clipboard has a queue.
        let largest = match port {
            AGENT => MAX_AGENT_CHAIN,
            _ => MAX_TX_CHAIN,
        };
        let avail_idx = ram.load_index(q.avail + 2)?;
        let pending = avail_idx.wrapping_sub(q.last);
        ensure!(pending <= q.size, "virtio-console port_tx overflow");
        let mut changed = false;
        for _ in 0..pending {
            let slot = u64::from(q.last) % u64::from(q.size);
            let head = u16::from_le_bytes(ram.read(q.avail + 4 + 2 * slot)?);
            let chain = q.chain(ram, head, allow_indirect, largest, 0)?;
            if self.ports[port].open && !chain.read.is_empty() {
                if port == AGENT {
                    let next = self.agent.receive(&chain.read);
                    self.ports[port].to_guest.extend(next.unwrap_or_default());
                } else {
                    self.send(ClipboardCmd::GuestBytes(chain.read));
                }
            }
            q.complete(ram, head, 0)?;
            changed = true;
        }
        self.queues[queue] = q;
        if changed && self.queues[queue].publish(ram)? {
            pci.signal_queue(queue, &mut self.isr, sink);
        }
        Ok(())
    }

    fn flush_port_rx(
        &mut self,
        pci: &mut PciCore,
        ram: &Ram,
        port: usize,
        sink: &dyn InterruptSink,
    ) -> Result<()> {
        let queue = PORT_RX[port];
        let mut q = self.queues[queue];
        if !q.enabled || self.ports[port].to_guest.is_empty() {
            return Ok(());
        }
        let allow_indirect = self.features & INDIRECT_DESC != 0;
        let avail_idx = ram.load_index(q.avail + 2)?;
        let pending = avail_idx.wrapping_sub(q.last);
        ensure!(pending <= q.size, "virtio-console port_rx overflow");
        let mut changed = false;
        for _ in 0..pending {
            if self.ports[port].to_guest.is_empty() {
                break;
            }
            let slot = u64::from(q.last) % u64::from(q.size);
            let head = u16::from_le_bytes(ram.read(q.avail + 4 + 2 * slot)?);
            let chain = q.chain(ram, head, allow_indirect, 0, MAX_RX_CHAIN)?;
            let mut written = 0usize;
            for &(addr, len) in &chain.write {
                if self.ports[port].to_guest.is_empty() {
                    break;
                }
                let take = len.min(self.ports[port].to_guest.len());
                let buf: Vec<u8> = self.ports[port].to_guest.drain(..take).collect();
                ram.put(addr, &buf)?;
                written += take;
            }
            q.complete(ram, head, written as u32)?;
            changed = true;
        }
        self.queues[queue] = q;
        if changed && self.queues[queue].publish(ram)? {
            pci.signal_queue(queue, &mut self.isr, sink);
        }
        Ok(())
    }

    fn receive(&mut self) {
        while let Some(done) = self.backend.as_mut().and_then(|b| b.try_recv()) {
            let port = &mut self.ports[CLIPBOARD];
            match done {
                ClipboardDone::Ready(r) => self.ready = r && port.open,
                ClipboardDone::HostBytes(bytes) => {
                    if port.open && port.to_guest.len().saturating_add(bytes.len()) <= MAX_RX_BUFFER
                    {
                        port.to_guest.extend(bytes);
                    }
                }
                ClipboardDone::FileBytes(bytes) => {
                    if port.open {
                        port.to_guest.extend(bytes);
                        self.file_bytes = true;
                    }
                }
            }
        }
    }

    fn poll_backend(
        &mut self,
        pci: &mut PciCore,
        ram: &Ram,
        sink: &dyn InterruptSink,
    ) -> Result<()> {
        self.receive();
        if !self.driver_ok() || !self.ports[AGENT].open {
            self.agent.refuse_calls(agent::NOT_RUNNING);
        }
        if !self.driver_ok() {
            return Ok(());
        }
        if self.ports[AGENT].open
            && let Some(command) = self.agent.poll()
        {
            self.ports[AGENT].to_guest.extend(command);
        }
        self.flush_ctrl_rx(pci, ram, sink)?;
        for port in 0..NUM_PORTS {
            self.flush_port_rx(pci, ram, port, sink)?;
        }
        if self.file_bytes && self.ports[CLIPBOARD].to_guest.len() < LOW_RX_BUFFER {
            self.file_bytes = false;
            self.send(ClipboardCmd::FilesTaken);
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
        if index >= NUM_QUEUES {
            return Ok(());
        }
        match index {
            CTRL_RX if self.features_ok() => self.flush_ctrl_rx(pci, ram, sink),
            CTRL_TX if self.features_ok() => self.handle_ctrl_tx(pci, ram, sink),
            CTRL_RX | CTRL_TX => Ok(()),
            _ if !self.driver_ok() => Ok(()),
            _ => {
                let port = index / PORT_RX[AGENT];
                if index == PORT_RX[port] {
                    self.flush_port_rx(pci, ram, port, sink)
                } else {
                    self.handle_port_tx(pci, ram, port, sink)?;
                    // The guest agent may need its next command now.
                    self.flush_port_rx(pci, ram, port, sink)
                }
            }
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
                    if self.features & !OFFERED != 0 || self.features & VERSION_1 == 0 {
                        self.status &= !(FEATURES_OK | DRIVER_OK);
                    }
                    if self.driver_ok() {
                        self.handle_ctrl_tx(pci, ram, sink)?;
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

pub struct Serial {
    pci: PciCore,
    state: Transport,
}

impl Serial {
    pub(crate) fn new(backend: Option<Box<dyn ClipboardBackend>>, paused: Arc<AtomicBool>) -> Self {
        let pci = PciCore::new(DeviceSpec {
            slot: SLOT,
            device_id: 0x1043,
            subsystem_id: 0x0003,
            class: 0x07,
            subclass: 0x80,
            notify_off: NOTIFY,
            notify_len: NOTIFY_LEN as u8,
            isr_off: ISR,
            device_off: DEVICE,
            device_len: DEVICE_LEN as u8,
            num_queues: NUM_QUEUES,
            num_vectors: 1 + NUM_QUEUES,
        });
        Self {
            pci,
            state: Transport::new(backend, paused),
        }
    }

    /// Let other threads call the guest agent. `wake` has to lead to `poll`.
    pub(crate) fn connect_agent(&mut self, session: AgentSession, wake: Wake) {
        self.state.agent.connect(session, wake);
    }

    /// The guest stood still for a while and goes on now.
    pub fn continued(&mut self) {
        self.state.agent.restart_clock();
        self.state.agent.correct_clock();
    }

    /// Ask the guest agent to discard unused blocks of the disk.
    pub fn trim(&mut self) {
        let connected = self.state.ports[AGENT].open;
        self.state.agent.trim(connected);
    }

    /// News about the last `trim`.
    pub fn take_reclaim(&mut self) -> Option<Reclaim> {
        self.state.agent.take_report()
    }

    /// Whether the guest agent has answered since the guest started.
    pub fn agent_answered(&self) -> bool {
        self.state.agent.answered
    }

    /// The guest got local time at its start, and may be set to another time
    /// zone than Windows on the host. So its agent sets the clock once.
    pub fn clock_is_local(&mut self) {
        self.state.clock_is_local = true;
    }

    /// Ask the guest agent to set the clock, now or once it connects.
    pub fn correct_clock(&mut self) {
        self.state.agent.correct_clock();
    }

    pub fn save(&mut self) -> SavedSerial {
        let clipboard = self.state.backend.as_mut().and_then(|backend| {
            let (tx, rx) = sync_channel(1);
            backend.send(ClipboardCmd::Save(tx));
            rx.recv_timeout(SAVE_TIMEOUT)
                .inspect_err(|error| tracing::warn!(%error, "could not save the clipboard state"))
                .ok()
        });
        // Collect what the engine sent before it was saved.
        self.state.receive();
        SavedSerial {
            pci: self.pci.clone(),
            fields: self.state.save_fields(),
            clipboard,
        }
    }

    pub fn restore(&mut self, mut saved: SavedSerial, ram: &Ram) -> Result<()> {
        for q in saved.fields.queues.iter_mut().filter(|q| q.enabled) {
            q.enable(ram)?;
        }
        self.pci.restore(saved.pci)?;
        self.state.load_fields(saved.fields);
        if let Some(engine) = saved.clipboard {
            self.state.send(ClipboardCmd::Restore(Box::new(engine)));
        } else if self.state.ports[CLIPBOARD].open {
            self.state.ready = false;
            self.state.send(ClipboardCmd::GuestConnected);
        }
        Ok(())
    }

    pub fn ready(&self) -> bool {
        self.state.ready
    }

    pub fn sync_active(&mut self, console_visible: bool) {
        self.state.sync_active(console_visible);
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
            tracing::warn!(%error, "disabling invalid virtio-console queue");
            self.state.status |= NEEDS_RESET;
            self.state.ctrl_to_guest.clear();
            for port in &mut self.state.ports {
                port.to_guest.clear();
            }
            self.pci.signal_config(&mut self.state.isr, sink);
            0
        })
    }

    pub fn poll(&mut self, ram: &Ram, sink: &dyn InterruptSink) {
        let result = self.state.poll_backend(&mut self.pci, ram, sink).map(|_| 0);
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
        let result = self
            .state
            .access(&mut self.pci, ram, off, width, write, sink);
        self.finish(result, sink)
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
        let sink = crate::ioapic::TestSink::new();
        let features = OFFERED;
        dev.io(ram, 20, 1, Some(0), &sink);
        dev.io(ram, 8, 4, Some(0), &sink);
        dev.io(ram, 12, 4, Some(features as u32), &sink);
        dev.io(ram, 8, 4, Some(1), &sink);
        dev.io(ram, 12, 4, Some((features >> 32) as u32), &sink);
        dev.io(ram, 20, 1, Some(u32::from(FEATURES_OK)), &sink);
        assert_ne!(dev.io(ram, 20, 1, None, &sink) as u8 & FEATURES_OK, 0);
        for idx in 0..NUM_QUEUES {
            let base = q_base(idx);
            dev.io(ram, 22, 2, Some(idx as u32), &sink);
            dev.io(ram, 24, 2, Some(u32::from(Q_SIZE)), &sink);
            dev.io(ram, 32, 4, Some(base as u32), &sink);
            dev.io(ram, 36, 4, Some(0), &sink);
            dev.io(ram, 40, 4, Some((base + 0x1000) as u32), &sink);
            dev.io(ram, 44, 4, Some(0), &sink);
            dev.io(ram, 48, 4, Some((base + 0x2000) as u32), &sink);
            dev.io(ram, 52, 4, Some(0), &sink);
            dev.io(ram, 28, 2, Some(1), &sink);
        }
        dev.io(ram, 20, 1, Some(u32::from(FEATURES_OK | DRIVER_OK)), &sink);
    }

    #[derive(Default)]
    struct MockState {
        cmds: Vec<ClipboardCmd>,
        done: VecDeque<ClipboardDone>,
    }

    struct MockBackend(Arc<Mutex<MockState>>);

    impl ClipboardBackend for MockBackend {
        fn send(&mut self, cmd: ClipboardCmd) {
            if let ClipboardCmd::Save(reply) = &cmd {
                let engine = crate::vdagent::VdaEngine::new(Default::default());
                reply.send(engine.save()).unwrap();
            }
            self.0.lock().unwrap().cmds.push(cmd);
        }
        fn try_recv(&mut self) -> Option<ClipboardDone> {
            self.0.lock().unwrap().done.pop_front()
        }
    }

    #[test]
    fn pci_config_and_multiport_handshake() {
        let ram = Ram::new(4 << 20).unwrap();
        let sink = crate::ioapic::TestSink::new();
        let state = Arc::new(Mutex::new(MockState::default()));
        let paused = Arc::new(AtomicBool::new(false));
        let mut dev = Serial::new(Some(Box::new(MockBackend(state.clone()))), paused.clone());

        assert_eq!(dev.pci(&ram, 0, 4, None, &sink), 0x1043_1af4);
        assert_eq!(dev.pci(&ram, 10, 2, None, &sink), 0x0780);
        assert_eq!(dev.pci(&ram, 44, 4, None, &sink), 0x0003_1af4);
        assert_eq!(dev.pci(&ram, 16, 4, None, &sink), 0x1701);
        assert_eq!(dev.pci(&ram, 60, 1, None, &sink), 23); // GSI 16 + (8-1)
        assert_eq!(dev.pci(&ram, 0x5c, 4, None, &sink), 12); // notify cap len = 12
        assert_eq!(dev.io(&ram, DEVICE + 4, 4, None, &sink), 2); // max_nr_ports

        configure(&mut dev, &ram);

        // Post 6 CTRL_RX buffers.
        for i in 0..6u16 {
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
        dev.io(&ram, NOTIFY, 2, Some(CTRL_TX as u32), &sink);
        assert!(dev.intx_asserted());
        dev.io(&ram, ISR, 1, None, &sink);

        // Verify PORT_ADD(0) and PORT_ADD(1).
        assert_eq!(pop_used(&ram, CTRL_RX, 0), (0, 8));
        assert_eq!(
            ram.read::<8>(0x30000).unwrap(),
            encode_ctrl(0, CTRL_PORT_ADD, 0, &[])[..]
        );
        assert_eq!(
            ram.read::<8>(0x30100).unwrap(),
            encode_ctrl(1, CTRL_PORT_ADD, 0, &[])[..]
        );

        // Send PORT_READY(0, 1).
        let msg = encode_ctrl(0, CTRL_PORT_READY, 1, &[]);
        ram.put(0x40010, &msg).unwrap();
        put_desc(&ram, q_base(CTRL_TX), 1, 0x40010, msg.len() as u32, 0);
        post_avail(&ram, CTRL_TX, 1);
        dev.io(&ram, NOTIFY, 2, Some(CTRL_TX as u32), &sink);

        // Verify PORT_NAME("com.redhat.spice.0") then PORT_OPEN(1).
        let (_, name_len) = pop_used(&ram, CTRL_RX, 2);
        let mut name_buf = vec![0u8; name_len as usize];
        ram.get(0x30200, &mut name_buf).unwrap();
        assert_eq!(&name_buf[8..], PORT_NAME_BYTES);
        assert_eq!(pop_used(&ram, CTRL_RX, 3), (3, 8));
        assert_eq!(
            ram.read::<8>(0x30300).unwrap(),
            encode_ctrl(0, CTRL_PORT_OPEN, 1, &[])[..]
        );

        // Guest opens port 0 -> backend receives GuestConnected.
        let msg = encode_ctrl(0, CTRL_PORT_OPEN, 1, &[]);
        ram.put(0x40020, &msg).unwrap();
        put_desc(&ram, q_base(CTRL_TX), 2, 0x40020, msg.len() as u32, 0);
        post_avail(&ram, CTRL_TX, 2);
        dev.io(&ram, NOTIFY, 2, Some(CTRL_TX as u32), &sink);
        assert!(matches!(
            state.lock().unwrap().cmds.last(),
            Some(ClipboardCmd::GuestConnected)
        ));

        // Stream 10 bytes across two 6-byte PORT_RX[0] buffers (testing refill).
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
        put_desc(&ram, q_base(PORT_RX[0]), 0, 0x50000, 6, 2);
        post_avail(&ram, PORT_RX[0], 0);
        dev.io(&ram, ISR, 1, None, &sink);
        dev.poll(&ram, &sink);
        assert!(dev.intx_asserted());
        assert!(dev.ready());
        assert_eq!(pop_used(&ram, PORT_RX[0], 0), (0, 6));
        assert_eq!(&ram.read::<6>(0x50000).unwrap(), b"012345");

        put_desc(&ram, q_base(PORT_RX[0]), 1, 0x50100, 6, 2);
        post_avail(&ram, PORT_RX[0], 1);
        dev.io(&ram, ISR, 1, None, &sink);
        dev.io(&ram, NOTIFY, 2, Some(PORT_RX[0] as u32), &sink);
        assert!(dev.intx_asserted());
        assert_eq!(pop_used(&ram, PORT_RX[0], 1), (1, 4));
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

        // Guest sends PORT_TX[0] bytes.
        ram.put(0x60000, b"hello").unwrap();
        put_desc(&ram, q_base(PORT_TX[0]), 0, 0x60000, 5, 0);
        post_avail(&ram, PORT_TX[0], 0);
        dev.io(&ram, NOTIFY, 2, Some(PORT_TX[0] as u32), &sink);
        assert!(matches!(
            state.lock().unwrap().cmds.last(),
            Some(ClipboardCmd::GuestBytes(b)) if b == b"hello"
        ));
    }

    fn send_ctrl(dev: &mut Serial, ram: &Ram, i: u16, msg: &[u8]) {
        let addr = 0x40000 + u64::from(i) * 256;
        ram.put(addr, msg).unwrap();
        put_desc(ram, q_base(CTRL_TX), i, addr, msg.len() as u32, 0);
        post_avail(ram, CTRL_TX, i);
        let sink = crate::ioapic::TestSink::new();
        dev.io(ram, NOTIFY, 2, Some(CTRL_TX as u32), &sink);
    }

    fn text(ram: &Ram, queue: usize, i: u16, addr: u64) -> Vec<u8> {
        let mut buf = vec![0; pop_used(ram, queue, i).1 as usize];
        ram.get(addr, &mut buf).unwrap();
        buf
    }

    #[test]
    fn a_guest_with_local_time_gets_its_clock_corrected_once() {
        let mut dev = Serial::new(None, Default::default());
        dev.state.set_open(AGENT, true);
        assert!(dev.state.agent.poll().is_none());

        // The firmware also opens the port, but does not answer. The driver of
        // the guest then resets the device.
        let mut dev = Serial::new(None, Default::default());
        dev.clock_is_local();
        for _ in 0..2 {
            assert!(!dev.agent_answered());
            dev.state.reset();
            dev.state.set_open(AGENT, true);
            assert!(dev.state.agent.poll().is_some());
        }
        let command = dev.state.agent.receive(b"\xff{\"return\": 2}\n").unwrap();
        assert!(command.starts_with(b"{\"execute\":\"guest-set-time\""));
        assert!(dev.agent_answered());
        dev.state.reset();
        dev.state.set_open(AGENT, true);
        assert!(dev.state.agent.poll().is_none());
    }

    #[test]
    fn guest_agent_corrects_the_clock_after_a_restore() {
        let ram = Ram::new(4 << 20).unwrap();
        let sink = crate::ioapic::TestSink::new();
        let mut dev = Serial::new(None, Default::default());
        configure(&mut dev, &ram);
        for i in 0..6u16 {
            let addr = 0x30000 + u64::from(i) * 256;
            put_desc(&ram, q_base(CTRL_RX), i, addr, 256, 2);
            post_avail(&ram, CTRL_RX, i);
        }
        // Without a clipboard only the agent's port exists.
        send_ctrl(
            &mut dev,
            &ram,
            0,
            &encode_ctrl(0, CTRL_DEVICE_READY, 1, &[]),
        );
        assert_eq!(
            text(&ram, CTRL_RX, 0, 0x30000),
            encode_ctrl(1, CTRL_PORT_ADD, 0, &[])
        );
        send_ctrl(&mut dev, &ram, 1, &encode_ctrl(0, CTRL_PORT_READY, 1, &[]));
        send_ctrl(&mut dev, &ram, 2, &encode_ctrl(1, CTRL_PORT_READY, 1, &[]));
        assert_eq!(
            text(&ram, CTRL_RX, 1, 0x30100),
            encode_ctrl(1, CTRL_PORT_NAME, 1, agent::PORT_NAME)
        );
        assert_eq!(
            text(&ram, CTRL_RX, 2, 0x30200),
            encode_ctrl(1, CTRL_PORT_OPEN, 1, &[])
        );
        send_ctrl(&mut dev, &ram, 3, &encode_ctrl(1, CTRL_PORT_OPEN, 1, &[]));
        for i in 0..2u16 {
            let addr = 0x50000 + u64::from(i) * 256;
            put_desc(&ram, q_base(PORT_RX[AGENT]), i, addr, 256, 2);
            post_avail(&ram, PORT_RX[AGENT], i);
        }
        // Nothing is sent unless the clock needs it.
        dev.poll(&ram, &sink);
        assert_eq!(ram.load_index(q_base(PORT_RX[AGENT]) + 0x2002).unwrap(), 0);

        let saved = serde_json::to_vec(&dev.save()).unwrap();
        let mut dev = Serial::new(None, Default::default());
        dev.restore(serde_json::from_slice(&saved).unwrap(), &ram)
            .unwrap();
        dev.correct_clock();
        dev.poll(&ram, &sink);
        let sync = text(&ram, PORT_RX[AGENT], 0, 0x50000);
        assert!(sync.starts_with(b"\xff{\"execute\":\"guest-sync-delimited\""));
        let reply = b"\xff{\"return\": 1}\n";
        ram.put(0x60000, reply).unwrap();
        put_desc(
            &ram,
            q_base(PORT_TX[AGENT]),
            0,
            0x60000,
            reply.len() as u32,
            0,
        );
        post_avail(&ram, PORT_TX[AGENT], 0);
        dev.io(&ram, NOTIFY, 2, Some(PORT_TX[AGENT] as u32), &sink);
        let set = text(&ram, PORT_RX[AGENT], 1, 0x50100);
        assert!(set.starts_with(b"{\"execute\":\"guest-set-time\""));
    }

    #[test]
    fn the_agent_can_send_a_large_reply_at_once() {
        for (port, valid) in [(AGENT, true), (CLIPBOARD, false)] {
            let ram = Ram::new(4 << 20).unwrap();
            let sink = crate::ioapic::TestSink::new();
            let mut dev = Serial::new(None, Default::default());
            configure(&mut dev, &ram);
            dev.state.set_open(port, true);
            // 43 MiB in single pages, which are all the same one here.
            let (table, pages) = (0x100000, 11_000u16);
            for i in 0..pages {
                let last = i + 1 == pages;
                put_desc(&ram, table, i, 0x60000, 4096, u16::from(!last));
                ram.put(table + 16 * u64::from(i) + 14, &(i + 1).to_le_bytes())
                    .unwrap();
            }
            let queue = PORT_TX[port];
            put_desc(&ram, q_base(queue), 0, table, 16 * u32::from(pages), 4);
            post_avail(&ram, queue, 0);
            dev.io(&ram, NOTIFY, 2, Some(queue as u32), &sink);
            let used = ram.load_index(q_base(queue) + 0x2002).unwrap();
            assert_eq!(used, u16::from(valid));
        }
    }

    #[test]
    fn clipboard_survives_a_restore() {
        let ram = Ram::new(4 << 20).unwrap();
        let sink = crate::ioapic::TestSink::new();
        let state = Arc::new(Mutex::new(MockState::default()));
        let backend = || Some(Box::new(MockBackend(state.clone())) as Box<dyn ClipboardBackend>);
        let mut dev = Serial::new(backend(), Default::default());
        configure(&mut dev, &ram);
        send_ctrl(&mut dev, &ram, 0, &encode_ctrl(0, CTRL_PORT_OPEN, 1, &[]));
        // One byte reaches the guest, the rest waits for buffers.
        put_desc(&ram, q_base(PORT_RX[0]), 0, 0x50000, 1, 2);
        post_avail(&ram, PORT_RX[0], 0);
        state.lock().unwrap().done.extend([
            ClipboardDone::Ready(true),
            ClipboardDone::HostBytes(b"abc".to_vec()),
        ]);
        dev.poll(&ram, &sink);
        // Output that is still in the channel must not get lost either.
        let late = ClipboardDone::HostBytes(b"def".to_vec());
        state.lock().unwrap().done.push_back(late);
        let saved = serde_json::to_vec(&dev.save()).unwrap();
        state.lock().unwrap().cmds.clear();

        let mut dev = Serial::new(backend(), Default::default());
        dev.restore(serde_json::from_slice(&saved).unwrap(), &ram)
            .unwrap();
        assert!(dev.ready());
        assert!(matches!(
            state.lock().unwrap().cmds[..],
            [ClipboardCmd::Restore(_)]
        ));
        put_desc(&ram, q_base(PORT_RX[0]), 1, 0x50100, 16, 2);
        post_avail(&ram, PORT_RX[0], 1);
        dev.io(&ram, NOTIFY, 2, Some(PORT_RX[0] as u32), &sink);
        assert_eq!(text(&ram, PORT_RX[0], 1, 0x50100), b"bcdef");
        dev.sync_active(true);
        assert!(matches!(
            state.lock().unwrap().cmds.last(),
            Some(ClipboardCmd::SyncActive(true))
        ));
    }

    #[test]
    fn malformed_ring_sets_needs_reset() {
        let ram = Ram::new(2 << 20).unwrap();
        let sink = crate::ioapic::TestSink::new();
        let state = Arc::new(Mutex::new(MockState::default()));
        let mut dev = Serial::new(
            Some(Box::new(MockBackend(state))),
            Arc::new(AtomicBool::new(false)),
        );
        dev.io(&ram, 22, 2, Some(0), &sink);
        dev.io(&ram, 24, 2, Some(3), &sink); // not power of two
        dev.io(&ram, 28, 2, Some(1), &sink);
        assert!(dev.intx_asserted());
        assert_ne!(dev.io(&ram, 20, 1, None, &sink) as u8 & NEEDS_RESET, 0);
    }

    #[test]
    fn ctrl_tx_completes_before_driver_ok() {
        let ram = Ram::new(4 << 20).unwrap();
        let sink = crate::ioapic::TestSink::new();
        let state = Arc::new(Mutex::new(MockState::default()));
        let mut dev = Serial::new(
            Some(Box::new(MockBackend(state))),
            Arc::new(AtomicBool::new(false)),
        );
        // Negotiate features and enable all queues without setting DRIVER_OK.
        dev.io(&ram, 20, 1, Some(0), &sink);
        dev.io(&ram, 8, 4, Some(0), &sink);
        dev.io(&ram, 12, 4, Some(OFFERED as u32), &sink);
        dev.io(&ram, 8, 4, Some(1), &sink);
        dev.io(&ram, 12, 4, Some((OFFERED >> 32) as u32), &sink);
        dev.io(&ram, 20, 1, Some(u32::from(FEATURES_OK)), &sink);
        assert_ne!(dev.io(&ram, 20, 1, None, &sink) as u8 & FEATURES_OK, 0);
        assert_eq!(dev.io(&ram, 20, 1, None, &sink) as u8 & DRIVER_OK, 0);
        for idx in 0..NUM_QUEUES {
            let base = q_base(idx);
            dev.io(&ram, 22, 2, Some(idx as u32), &sink);
            dev.io(&ram, 24, 2, Some(u32::from(Q_SIZE)), &sink);
            dev.io(&ram, 32, 4, Some(base as u32), &sink);
            dev.io(&ram, 36, 4, Some(0), &sink);
            dev.io(&ram, 40, 4, Some((base + 0x1000) as u32), &sink);
            dev.io(&ram, 44, 4, Some(0), &sink);
            dev.io(&ram, 48, 4, Some((base + 0x2000) as u32), &sink);
            dev.io(&ram, 52, 4, Some(0), &sink);
            dev.io(&ram, 28, 2, Some(1), &sink);
        }
        // Post CTRL_RX buffers.
        for i in 0..4u16 {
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
        // Send CTRL_DEVICE_READY(1) on CTRL_TX before DRIVER_OK.
        let msg = encode_ctrl(0, CTRL_DEVICE_READY, 1, &[]);
        ram.put(0x40000, &msg).unwrap();
        put_desc(&ram, q_base(CTRL_TX), 0, 0x40000, msg.len() as u32, 0);
        post_avail(&ram, CTRL_TX, 0);
        dev.io(&ram, NOTIFY, 2, Some(CTRL_TX as u32), &sink);
        assert_eq!(ram.load_index(q_base(CTRL_TX) + 0x2002).unwrap(), 1);
        assert_eq!(pop_used(&ram, CTRL_RX, 0), (0, 8));
        assert_eq!(
            ram.read::<8>(0x30000).unwrap(),
            encode_ctrl(0, CTRL_PORT_ADD, 0, &[])[..]
        );
    }
}
