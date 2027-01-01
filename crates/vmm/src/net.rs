//! Modern Virtio 1.0 network device (`1af4:1041`) with per-VM user-mode NAT
//! and split RX/TX MSI-X interrupts.
use crate::{
    ask,
    ioapic::InterruptSink,
    lock,
    machine::Ram,
    pci::extract,
    state::saved,
    switch::{self, Next, Output, Switch},
    udp::{Ends, Relay},
    virtio::{
        DRIVER_OK, DeviceSpec, FAILED, FEATURES_OK, NEEDS_RESET, NO_VECTOR, PciCore, PciStep, Ring,
        VIRTIO_F_VERSION_1, VIRTIO_RING_F_INDIRECT_DESC,
    },
};
use anyhow::{Context, Result};
use async_channel::{Receiver, Sender, bounded};
use bluevm_core::{
    ALONE, Forward, GATEWAY, Library, Network, NetworkMode, Protocol, SUBNET, Uuid, Vm,
    links::Links, mac,
};
use consomme::{ChecksumState, Client, Consomme, ConsommeParams, IpVersion, MIN_MTU};
use pal_async::{DefaultDriver, DefaultPool, driver::Driver};
use serde::{Deserialize, Serialize};
use socket2::{Domain, Socket, Type};
use std::{
    future::poll_fn,
    net::{Ipv4Addr, SocketAddrV4},
    pin::pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering::SeqCst},
        mpsc::SyncSender,
    },
    thread::{self, JoinHandle},
};

#[cfg(test)]
#[path = "net_tests.rs"]
mod tests;

pub const SLOT: u8 = 3;
// Modern virtio_net_hdr_v1 (10-byte base + 2-byte num_buffers).
pub const HEADER: usize = 12;
const MAX_QUEUE: u16 = 128;
/// How many packets from the guest can wait for the NAT.
const MAX_EVENTS: usize = 256;
const NOTIFY: usize = 56;
const ISR: usize = 60;
const DEVICE: usize = 64;
const VIRTIO_NET_F_MAC: u64 = 1 << 5;
const OFFERED: u64 = VIRTIO_F_VERSION_1 | VIRTIO_RING_F_INDIRECT_DESC | VIRTIO_NET_F_MAC;

pub const NO_OFFLOAD: ChecksumState = ChecksumState {
    ipv4: false,
    tcp: false,
    udp: false,
    partial: false,
    tso: None,
    gso: None,
};

/// Where a forward for other devices listens. Windows Firewall would ask about
/// every new test program, so these stay on this PC.
const EVERYWHERE: Ipv4Addr = match cfg!(test) {
    true => Ipv4Addr::new(127, 0, 0, 2),
    false => Ipv4Addr::UNSPECIFIED,
};

/// A forward and the socket that is bound to its host port.
pub(crate) type Port = (Forward, Socket);

/// Holds the original bound sockets across guest reboots. Each boot gets a
/// fresh stack and duplicate socket handles, so old TCP flows cannot leak in.
pub struct NetworkSession {
    /// The addresses of the guest, if it has an adapter.
    own: Option<([u8; 6], Ipv4Addr)>,
    /// Lets the NAT pass on answers to forwards only.
    private: bool,
    /// Serve the BSD clipboard installer at `http://10.0.2.1/bsd`.
    bsd: bool,
    links: Option<Arc<Links>>,
    live: Mutex<Live>,
}

struct Live {
    ports: Vec<Port>,
    /// The NAT thread of the current boot.
    worker: Option<Sender<Event>>,
}

fn same_host(a: &Forward, b: &Forward) -> bool {
    (a.protocol, a.host) == (b.protocol, b.host)
}

/// The sockets for new forwards, until `commit` takes them.
pub(crate) struct Prepared<'a> {
    session: &'a NetworkSession,
    ports: Vec<Port>,
    /// Forwards that had to close, because Windows does not let the same port
    /// be open for this PC and for all devices.
    closed: Vec<Forward>,
}

impl Drop for Prepared<'_> {
    /// Open the forwards again if nothing came of the change.
    fn drop(&mut self) {
        if self.closed.is_empty() {
            return;
        }
        self.ports.clear();
        let mut live = lock(&self.session.live);
        let opened = bind(&self.closed, &[]).and_then(|ports| {
            let open = ports.iter().map(duplicate).collect::<Result<_>>()?;
            live.ports.extend(ports);
            live.change(Vec::new(), open)
        });
        if let Err(error) = opened {
            tracing::error!("a forward is closed until the VM starts again: {error:#}");
        }
    }
}

impl Live {
    /// Tell the NAT of the present boot, if there is one.
    fn change(&self, close: Vec<Forward>, open: Vec<Port>) -> Result<()> {
        let Some(worker) = &self.worker else {
            return Ok(());
        };
        if close.is_empty() && open.is_empty() {
            return Ok(());
        }
        ask(worker, |reply| Event::Forwards { close, open, reply })
            .context("the network is busy")?
            .unwrap_or(Ok(()))
    }
}

/// Bind the host ports. Sockets that are already held are used again, because
/// Windows can refuse to bind a port while old connections to it are open.
fn bind(rules: &[Forward], held: &[Port]) -> Result<Vec<Port>> {
    let open = |rule: Forward| -> std::io::Result<Socket> {
        let same = |f: &Forward| same_host(f, &rule) && f.lan == rule.lan;
        if let Some((_, socket)) = held.iter().find(|(f, _)| same(f)) {
            return socket.try_clone();
        }
        let (kind, protocol) = match rule.protocol {
            Protocol::Tcp => (Type::STREAM, socket2::Protocol::TCP),
            Protocol::Udp => (Type::DGRAM, socket2::Protocol::UDP),
        };
        let socket = Socket::new(Domain::IPV4, kind, Some(protocol))?;
        socket.set_exclusive_address(true)?;
        let address = if rule.lan {
            EVERYWHERE
        } else {
            Ipv4Addr::LOCALHOST
        };
        socket.bind(&SocketAddrV4::new(address, rule.host.get()).into())?;
        Ok(socket)
    };
    rules
        .iter()
        .map(|&rule| {
            let socket = open(rule).with_context(|| {
                format!("cannot bind {rule}. Free the host port or change the forward")
            })?;
            Ok((rule, socket))
        })
        .collect()
}

fn duplicate((rule, socket): &Port) -> Result<Port> {
    let copy = socket
        .try_clone()
        .with_context(|| format!("duplicate socket for {rule}"))?;
    Ok((*rule, copy))
}

impl NetworkSession {
    pub fn new(lib: &Library, vm: &Vm) -> Result<Self> {
        let mut session = Self::bind(vm.id, &vm.network, Links::open(lib, vm)?)?;
        session.bsd = vm.bsd;
        Ok(session)
    }

    fn bind(id: Uuid, network: &Network, links: Option<Links>) -> Result<Self> {
        network.validate()?;
        let (own, ports) = if network.mode == NetworkMode::Off {
            (None, Vec::new())
        } else {
            let address = match network.active() {
                Some(joined) => joined.address.context("the VM has no address")?,
                None => ALONE,
            };
            (Some((mac(id), address)), bind(&network.forwards, &[])?)
        };
        Ok(Self {
            own,
            private: network.mode == NetworkMode::Private,
            bsd: false,
            links: links.map(Arc::new),
            live: Mutex::new(Live {
                ports,
                worker: None,
            }),
        })
    }

    /// Bind the host ports for new forwards. Nothing changes before `commit`,
    /// except that a forward is closed if other devices can use it from now on,
    /// or not any more.
    pub(crate) fn prepare(&self, forwards: &[Forward]) -> Result<Prepared<'_>> {
        let mut prepared = Prepared {
            session: self,
            ports: Vec::new(),
            closed: Vec::new(),
        };
        if self.own.is_none() {
            return Ok(prepared);
        }
        // `prepared` locks it too if this fails.
        let result = {
            let mut live = lock(&self.live);
            let moves = |old: &Forward| {
                let mut new = forwards.iter();
                new.any(|new| same_host(old, new) && old.lan != new.lan)
            };
            let close: Vec<_> = live.ports.iter().map(|(rule, _)| *rule).collect();
            let close: Vec<_> = close.into_iter().filter(moves).collect();
            live.ports.retain(|(rule, _)| !close.contains(rule));
            prepared.closed.clone_from(&close);
            live.change(close, Vec::new())
                .and_then(|()| bind(forwards, &live.ports))
        };
        prepared.ports = result?;
        Ok(prepared)
    }

    /// Switch to other forwards. Open TCP connections continue. After an error
    /// the next boot of the guest still gets the new ones.
    pub(crate) fn commit(&self, mut prepared: Prepared) -> Result<()> {
        prepared.closed.clear();
        let ports = std::mem::take(&mut prepared.ports);
        let mut live = lock(&self.live);
        // Keeps the old host ports until the NAT has let go of them.
        let old = std::mem::replace(&mut live.ports, ports);
        let has = |ports: &[Port], rule| ports.iter().any(|(f, _)| *f == rule);
        let close: Vec<_> = old
            .iter()
            .map(|(rule, _)| *rule)
            .filter(|&rule| !has(&live.ports, rule))
            .collect();
        let open = live
            .ports
            .iter()
            .filter(|(rule, _)| !has(&old, *rule))
            .map(duplicate)
            .collect::<Result<Vec<_>>>()?;
        live.change(close, open)
    }

    pub(crate) fn adapter(&self, wake: Arc<dyn Fn() + Send + Sync>) -> Result<Option<Net>> {
        let Some(own @ (mac, address)) = self.own else {
            return Ok(None);
        };
        let mut params = ConsommeParams::new().context("initialize IPv4 NAT")?;
        params.set_cidr("10.0.2.0/24")?;
        params.client_mac.0 = mac;
        params.client_ip = address;
        params.advertise_routable_ipv6 = false;
        params.allow_host_local_access = false;
        let ends = Ends {
            gateway: (params.gateway_mac.0, params.gateway_ip),
            guest: own,
        };

        let mut pool = DefaultPool::new();
        let (tx, events) = bounded(MAX_EVENTS);
        let (frames, rx) = bounded(256);
        let blocked = Arc::new(AtomicBool::new(false));
        let guest = Output { frames, wake };
        let links = self.links.clone();
        let mut nat = Nat {
            switch: links.map(|links| Switch::new(links, own, self.private, guest.clone())),
            client: Host {
                driver: pool.driver(),
                guest,
                private: self.links.as_ref().map(|_| self.private),
            },
            stack: Consomme::new(params),
            udp: Relay::new(ends),
            bsd_http: self.bsd.then(|| crate::bsd_http::BsdHttp::new(ends)),
            blocked: blocked.clone(),
        };
        let mut live = lock(&self.live);
        for port in &live.ports {
            nat.open(duplicate(port)?)?;
        }
        let worker = thread::Builder::new()
            .name("bluevm-nat".into())
            .spawn(move || {
                pool.run_until(nat.serve(events));
            })?;
        live.worker = Some(tx.clone());
        tracing::info!(?mac, %address, private = self.private, "IPv4 NAT ready");
        Ok(Some(Net::new(Nic {
            mac,
            tx,
            rx,
            blocked,
            worker: Some(worker),
        })))
    }
}

struct Host {
    driver: DefaultDriver,
    guest: Output,
    /// Whether a VM that is in a network is private.
    private: Option<bool>,
}

enum Event {
    Packet(Vec<u8>),
    RxSpace,
    Forwards {
        close: Vec<Forward>,
        open: Vec<Port>,
        reply: SyncSender<Result<()>>,
    },
}

// Consomme can autodetect host IPv6 support. Limit both directions explicitly.
fn supported(frame: &[u8]) -> bool {
    match frame.get(12..14) {
        Some([8, 0]) => frame.len() >= 34 && frame[14] >> 4 == 4 && frame[14] & 15 >= 5,
        Some([8, 6]) => frame.len() >= 42,
        _ => false,
    }
}

/// A frame with the header that the guest expects.
pub fn packet(frame: &[u8]) -> Vec<u8> {
    let mut packet = Vec::with_capacity(HEADER + frame.len());
    packet.resize(HEADER, 0);
    packet[10..12].copy_from_slice(&1u16.to_le_bytes()); // num_buffers = 1
    packet.extend_from_slice(frame);
    packet
}

/// Whether the NAT may see a frame from the guest.
///
/// The NAT gives programs on Windows an address of the virtual network when
/// they use a forward, and takes packets to this address back to 127.0.0.1,
/// whatever their port. So the guest may answer there, but not ask.
fn permitted(frame: &[u8]) -> bool {
    const TCP: u8 = 6;
    const SYN: u8 = 2;
    const ACK: u8 = 16;
    if frame.get(12..14) != Some(&[8, 0]) {
        return true;
    }
    let Some(ip) = frame.get(14..).filter(|ip| ip.len() >= 20) else {
        return false;
    };
    if ip[16..19] != SUBNET || ip[16..20] == GATEWAY.octets() {
        return true;
    }
    let header = usize::from(ip[0] & 15) * 4;
    ip[9] == TCP
        && ip
            .get(header + 13)
            .is_some_and(|flags| flags & (SYN | ACK) != SYN)
}

impl Client for Host {
    fn driver(&self) -> &dyn Driver {
        &self.driver
    }
    fn recv(&mut self, frame: &[u8], _: &ChecksumState) {
        if frame.len() <= MIN_MTU && supported(frame) {
            let lease = self.private.and_then(|p| switch::lease(frame, p));
            self.guest.send(lease.as_deref().unwrap_or(frame));
        }
    }
    fn rx_mtu(&mut self) -> usize {
        if self.guest.frames.is_full() {
            0
        } else {
            MIN_MTU
        }
    }
}

struct Nat {
    /// Has the other VMs, if this one is in a network.
    switch: Option<Switch>,
    client: Host,
    stack: Consomme,
    udp: Relay,
    bsd_http: Option<crate::bsd_http::BsdHttp>,
    /// See `Nic`.
    blocked: Arc<AtomicBool>,
}

impl Nat {
    fn open(&mut self, (rule, socket): Port) -> Result<()> {
        let context = || format!("cannot listen on {rule}");
        match rule.protocol {
            Protocol::Tcp => self
                .stack
                .access(&mut self.client)
                .bind_tcp_port(socket, rule.guest.get())
                .with_context(context)?,
            Protocol::Udp => self
                .udp
                .open(&self.client.driver, rule, socket.into())
                .with_context(context)?,
        }
        tracing::info!(%rule, "forwarding");
        Ok(())
    }

    fn close(&mut self, rule: Forward) {
        match rule.protocol {
            // Only fails for a forward that could not be opened.
            Protocol::Tcp => {
                let mut stack = self.stack.access(&mut self.client);
                let _ = stack.unbind_tcp_port(IpVersion::Ipv4, rule.guest.get());
            }
            Protocol::Udp => self.udp.close(rule),
        }
        tracing::info!(%rule, "stopped forwarding");
    }

    async fn serve(mut self, events: Receiver<Event>) {
        while !events.is_closed() {
            let mut next = pin!(events.recv());
            let event = poll_fn(|cx| {
                self.stack.access(&mut self.client).poll(cx);
                self.udp.poll(cx, &mut self.client);
                next.as_mut().poll(cx)
            })
            .await;
            if events.len() <= MAX_EVENTS / 2 && self.blocked.swap(false, SeqCst) {
                (self.client.guest.wake)();
            }
            match event {
                Ok(Event::Packet(frame)) => {
                    if let Some(http) = &mut self.bsd_http
                        && http.handle(&frame, &mut self.client)
                    {
                        continue;
                    }
                    if self.udp.send(&frame) {
                        continue;
                    }
                    let next = self.switch.as_ref().map(|switch| switch.send(&frame));
                    if next == Some(Next::Done) {
                        continue;
                    }
                    if !permitted(&frame) {
                        tracing::debug!("dropped a packet to an address of the virtual network");
                        continue;
                    }
                    let mut stack = self.stack.access(&mut self.client);
                    if let Err(e) = stack.send(&frame, &NO_OFFLOAD) {
                        tracing::debug!(error=%e, "dropped outbound Ethernet packet");
                    }
                }
                Ok(Event::RxSpace) => (),
                Ok(Event::Forwards { close, open, reply }) => {
                    // The stack has one forward for each guest port, so the old
                    // ones have to go first.
                    for rule in close {
                        self.close(rule);
                    }
                    let mut result = Ok(());
                    for port in open {
                        result = result.and(self.open(port));
                    }
                    let _ = reply.send(result);
                }
                Err(_) => break,
            }
        }
    }
}

pub struct Nic {
    pub mac: [u8; 6],
    tx: Sender<Event>,
    rx: Receiver<Vec<u8>>,
    /// Packets wait in the guest's queue, because the NAT has no room.
    blocked: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl Nic {
    pub fn has_rx(&self) -> bool {
        !self.rx.is_empty()
    }

    /// Whether the guest's packets have to wait. The NAT then wakes the device
    /// as soon as it has room.
    ///
    /// A lost packet is worse than a late one: `consomme` remembers four gaps
    /// in a TCP stream. After that it also refuses the packet that would close
    /// the first gap, and the connection hangs until the guest gives up.
    fn is_blocked(&self) -> bool {
        if !self.tx.is_full() {
            return false;
        }
        self.blocked.store(true, SeqCst);
        // The NAT could have caught up before it was able to see this.
        self.tx.is_full()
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
            if receiving && !self.has_rx() || !receiving && self.is_blocked() {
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

    pub fn poll(&mut self, ram: &Ram, sink: &dyn InterruptSink) {
        for (index, ready) in [(0, self.state.nic.has_rx()), (1, true)] {
            if ready && let Err(error) = self.state.process(&mut self.pci, ram, index, sink) {
                tracing::warn!(%error, index, "disabling invalid virtio-net queue");
                self.state.queues[index].enabled = false;
                self.state.status |= NEEDS_RESET;
                self.pci.signal_config(&mut self.state.isr, sink);
            }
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
