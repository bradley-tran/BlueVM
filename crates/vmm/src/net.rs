//! Modern Virtio 1.0 network device (`1af4:1041`) with per-VM user-mode NAT
//! and split RX/TX MSI-X interrupts.
use crate::{
    ioapic::InterruptSink,
    machine::Ram,
    pci::extract,
    state::saved,
    virtio::{
        DRIVER_OK, DeviceSpec, FAILED, FEATURES_OK, NEEDS_RESET, NO_VECTOR, PciCore, PciStep, Ring,
        VIRTIO_F_VERSION_1, VIRTIO_RING_F_INDIRECT_DESC,
    },
};
use anyhow::{Context, Result};
use async_channel::{Receiver, Sender, bounded};
use bluevm_core::{Forward, Network, NetworkMode, Uuid, Vm};
use consomme::{ChecksumState, Client, Consomme, ConsommeParams, MIN_MTU};
use pal_async::{DefaultDriver, DefaultPool, driver::Driver};
use serde::{Deserialize, Serialize};
use socket2::{Domain, Protocol, Socket, Type};
use std::{
    future::poll_fn,
    net::{Ipv4Addr, SocketAddrV4},
    pin::pin,
    sync::Arc,
    thread::{self, JoinHandle},
};

#[cfg(test)]
#[path = "net_tests.rs"]
mod tests;

pub const SLOT: u8 = 3;
// Modern virtio_net_hdr_v1 (10-byte base + 2-byte num_buffers).
pub const HEADER: usize = 12;
const MAX_QUEUE: u16 = 128;
const NOTIFY: usize = 56;
const ISR: usize = 60;
const DEVICE: usize = 64;
const VIRTIO_NET_F_MAC: u64 = 1 << 5;
const OFFERED: u64 = VIRTIO_F_VERSION_1 | VIRTIO_RING_F_INDIRECT_DESC | VIRTIO_NET_F_MAC;

const NO_OFFLOAD: ChecksumState = ChecksumState {
    ipv4: false,
    tcp: false,
    udp: false,
    partial: false,
    tso: None,
    gso: None,
};

/// Holds the original bound sockets across guest reboots. Each boot gets a
/// fresh stack and duplicate socket handles, so old TCP flows cannot leak in.
pub struct NetworkSession {
    mac: Option<[u8; 6]>,
    ports: Vec<(Forward, Socket)>,
}

impl NetworkSession {
    pub fn new(vm: &Vm) -> Result<Self> {
        Self::bind(vm.id, &vm.network)
    }

    fn bind(id: Uuid, network: &Network) -> Result<Self> {
        network.validate()?;
        if network.mode == NetworkMode::Off {
            return Ok(Self {
                mac: None,
                ports: Vec::new(),
            });
        }
        let mut mac = [0x02; 6];
        mac[1..].copy_from_slice(&id.as_bytes()[..5]);
        let mut ports = Vec::new();
        for &rule in &network.forwards {
            let socket = (|| -> std::io::Result<_> {
                let socket = Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP))?;
                socket.set_exclusive_address(true)?;
                socket.bind(&SocketAddrV4::new(Ipv4Addr::LOCALHOST, rule.host.get()).into())?;
                Ok(socket)
            })()
            .with_context(|| {
                format!("cannot bind {rule}. Free the host port or change the forward")
            })?;
            ports.push((rule, socket));
        }
        Ok(Self {
            mac: Some(mac),
            ports,
        })
    }

    pub(crate) fn adapter(&self, wake: Arc<dyn Fn() + Send + Sync>) -> Result<Option<Net>> {
        let Some(mac) = self.mac else { return Ok(None) };
        let mut params = ConsommeParams::new().context("initialize IPv4 NAT")?;
        params.set_cidr("10.0.2.0/24")?;
        params.client_mac.0 = mac;
        params.advertise_routable_ipv6 = false;
        params.allow_host_local_access = false;

        let mut pool = DefaultPool::new();
        let (tx, events) = bounded(256);
        let (frames, rx) = bounded(256);
        let mut client = Host {
            driver: pool.driver(),
            frames,
            wake,
        };
        let mut stack = Consomme::new(params);
        for (rule, socket) in &self.ports {
            let handle = socket
                .try_clone()
                .with_context(|| format!("duplicate socket for {rule}"))?;
            stack
                .access(&mut client)
                .bind_tcp_port(handle, rule.guest.get())
                .with_context(|| format!("cannot listen on {rule}"))?;
            tracing::info!(%rule, "forwarding TCP");
        }
        let worker = thread::Builder::new()
            .name("bluevm-nat".into())
            .spawn(move || {
                pool.run_until(client.serve(stack, events));
            })?;
        tracing::info!(?mac, "IPv4 NAT ready");
        Ok(Some(Net::new(Nic {
            mac,
            tx,
            rx,
            worker: Some(worker),
        })))
    }
}

struct Host {
    driver: DefaultDriver,
    frames: Sender<Vec<u8>>,
    wake: Arc<dyn Fn() + Send + Sync>,
}

enum Event {
    Packet(Vec<u8>),
    RxSpace,
}

// Consomme can autodetect host IPv6 support. Limit both directions explicitly.
fn supported(frame: &[u8]) -> bool {
    match frame.get(12..14) {
        Some([8, 0]) => frame.len() >= 34 && frame[14] >> 4 == 4 && frame[14] & 15 >= 5,
        Some([8, 6]) => frame.len() >= 42,
        _ => false,
    }
}

impl Client for Host {
    fn driver(&self) -> &dyn Driver {
        &self.driver
    }
    fn recv(&mut self, frame: &[u8], _: &ChecksumState) {
        if frame.len() <= MIN_MTU && supported(frame) {
            let mut packet = Vec::with_capacity(HEADER + frame.len());
            packet.resize(HEADER, 0);
            packet[10..12].copy_from_slice(&1u16.to_le_bytes()); // num_buffers = 1
            packet.extend_from_slice(frame);
            if self.frames.try_send(packet).is_ok() {
                (self.wake)();
            }
        }
    }
    fn rx_mtu(&mut self) -> usize {
        if self.frames.is_full() { 0 } else { MIN_MTU }
    }
}

impl Host {
    async fn serve(mut self, mut stack: Consomme, events: Receiver<Event>) {
        while !events.is_closed() {
            let mut next = pin!(events.recv());
            let event = poll_fn(|cx| {
                stack.access(&mut self).poll(cx);
                next.as_mut().poll(cx)
            })
            .await;
            match event {
                Ok(Event::Packet(frame)) => {
                    if let Err(e) = stack.access(&mut self).send(&frame, &NO_OFFLOAD) {
                        tracing::debug!(error=%e, "dropped outbound Ethernet packet");
                    }
                }
                Ok(Event::RxSpace) => (),
                Err(_) => break,
            }
        }
    }
}

pub struct Nic {
    pub mac: [u8; 6],
    tx: Sender<Event>,
    rx: Receiver<Vec<u8>>,
    worker: Option<JoinHandle<()>>,
}

impl Nic {
    pub fn has_rx(&self) -> bool {
        !self.rx.is_empty()
    }

    pub fn reset(&mut self) {
        for _ in 0..self.rx.len() {
            let _ = self.rx.try_recv();
        }
        let _ = self.tx.try_send(Event::RxSpace);
    }

    fn process(&mut self, ram: &Ram, ring: &mut Ring, index: usize) -> Result<bool> {
        let receiving = index == 0;
        let start = ring.last;
        let mut notify = false;
        for _ in 0..MAX_QUEUE {
            if receiving && !self.has_rx() {
                break;
            }
            let Some(head) = ring.next_head(ram)? else {
                break;
            };
            let chain = ring.chain(ram, head, 65536)?;
            let mut written = 0usize;
            if receiving {
                let len = chain.writable_len();
                if chain.readable_len() == 0 {
                    let Ok(packet) = self.rx.try_recv() else {
                        break;
                    };
                    if packet.len() <= len {
                        written = chain.write_all(ram, &packet)?;
                    }
                }
            } else if chain.writable_len() == 0 {
                let mut packet = chain.read_all(ram)?;
                if (HEADER + 14..=HEADER + MIN_MTU).contains(&packet.len())
                    && packet[0] == 0
                    && packet[1] == 0
                    && supported(&packet[HEADER..])
                {
                    packet.drain(..HEADER);
                    // Never stall the vCPU on a saturated network.
                    let _ = self.tx.try_send(Event::Packet(packet));
                }
            }
            notify |= ring.complete_sync(ram, head, written as u32)?;
        }
        if receiving && ring.last != start {
            // Wake the stack if it stopped polling sockets due to a full RX
            // channel. A pending TX packet also guarantees another poll.
            let _ = self.tx.try_send(Event::RxSpace);
        }
        Ok(notify)
    }
}

impl Drop for Nic {
    fn drop(&mut self) {
        self.tx.close();
        if let Some(worker) = self.worker.take()
            && worker.join().is_err()
        {
            tracing::error!("NAT worker panicked");
        }
    }
}

struct Transport {
    nic: Nic,
    feature_select: u32,
    driver_select: u32,
    features: u64,
    status: u8,
    isr: u8,
    selected: u16,
    queues: [Ring; 2],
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
pub struct SavedNet {
    pci: PciCore,
    fields: Fields,
    queues: [Ring; 2],
}

impl Transport {
    fn new(nic: Nic) -> Self {
        Self {
            nic,
            feature_select: 0,
            driver_select: 0,
            features: 0,
            status: 0,
            isr: 0,
            selected: 0,
            queues: [Ring::new(MAX_QUEUE), Ring::new(MAX_QUEUE)],
        }
    }

    fn reset(&mut self) {
        self.feature_select = 0;
        self.driver_select = 0;
        self.features = 0;
        self.status = 0;
        self.isr = 0;
        self.selected = 0;
        self.queues[0].reset();
        self.queues[1].reset();
        self.nic.reset();
    }

    fn enabled(&self) -> bool {
        self.status & (DRIVER_OK | FEATURES_OK | NEEDS_RESET | FAILED) == DRIVER_OK | FEATURES_OK
    }

    fn process(
        &mut self,
        pci: &mut PciCore,
        ram: &Ram,
        index: usize,
        sink: &dyn InterruptSink,
    ) -> Result<()> {
        if !self.enabled() || index >= 2 || !self.queues[index].enabled {
            return Ok(());
        }
        if self.nic.process(ram, &mut self.queues[index], index)? {
            pci.signal_queue(index, &mut self.isr, sink);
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
        if off >= DEVICE {
            return Ok(extract(&self.nic.mac, off - DEVICE, width));
        }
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
                }
                (22, 2) => self.selected = v as u16,
                (26, 2) if usize::from(self.selected) < 2 => {
                    pci.set_queue_vector(usize::from(self.selected), v as u16);
                }
                (NOTIFY | 58, 2) => self.process(pci, ram, v as usize, sink)?,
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
            4 if self.feature_select < 2 => (OFFERED >> (32 * self.feature_select)) as u32,
            8 => self.driver_select,
            12 if self.driver_select < 2 => (self.features >> (32 * self.driver_select)) as u32,
            16 => u32::from(pci.config_vector),
            18 => 2,
            20 => u32::from(self.status),
            22 => u32::from(self.selected),
            24 => q.map_or(0, |q| u32::from(q.size)),
            26 => pci
                .queue_vectors
                .get(usize::from(self.selected))
                .copied()
                .map_or(u32::from(NO_VECTOR), u32::from),
            28 => q.map_or(0, |q| u32::from(q.enabled)),
            30 => u32::from(self.selected),
            32 | 36 | 40 | 44 | 48 | 52 => q.map_or(0, |q| {
                let addr = match off {
                    32 | 36 => q.desc,
                    40 | 44 => q.avail,
                    _ => q.used,
                };
                (addr >> (8 * (off % 8))) as u32
            }),
            ISR => u32::from(std::mem::take(&mut self.isr)),
            _ => 0,
        })
    }
}

pub struct Net {
    pci: PciCore,
    state: Transport,
}

impl Net {
    fn spec() -> DeviceSpec {
        DeviceSpec {
            slot: SLOT,
            device_id: 0x1041,
            subsystem_id: 0x0001,
            class: 2,
            subclass: 0,
            notify_off: NOTIFY,
            notify_len: 4,
            isr_off: ISR,
            device_off: DEVICE,
            device_len: 6,
            num_queues: 2,
            num_vectors: 3,
        }
    }

    pub fn new(nic: Nic) -> Self {
        Self {
            pci: PciCore::new(Self::spec()),
            state: Transport::new(nic),
        }
    }

    pub fn save(&self) -> SavedNet {
        SavedNet {
            pci: self.pci.clone(),
            fields: self.state.save_fields(),
            queues: self.state.queues,
        }
    }

    /// The guest continues with a new NAT, which resets its open connections.
    pub fn restore(&mut self, saved: SavedNet, ram: &Ram) -> Result<()> {
        self.pci.restore(saved.pci)?;
        self.state.load_fields(saved.fields);
        for (q, ring) in self.state.queues.iter_mut().zip(saved.queues) {
            q.restore(ring, ram)?;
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
        if self.state.nic.has_rx()
            && let Err(error) = self.state.process(&mut self.pci, ram, 0, sink)
        {
            tracing::warn!(%error, "disabling invalid virtio-net RX queue");
            self.state.queues[0].enabled = false;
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
                tracing::warn!(%error, "disabling invalid virtio-net queue");
                state.status |= NEEDS_RESET;
                pci.signal_config(&mut state.isr, sink);
                0
            })
    }
}
