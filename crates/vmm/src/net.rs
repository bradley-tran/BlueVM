//! Per-VM user-mode NAT. Only the boot CPU thread touches descriptors or guest
//! memory. The worker exchanges owned Ethernet packets over bounded queues.
use super::{
    machine::Ram,
    queue::{Q, Queue},
};
use anyhow::{Context, Result};
use async_channel::{Receiver, Sender, bounded};
use bluevm_core::{Forward, Network, NetworkMode, Uuid, Vm};
use consomme::{ChecksumState, Client, Consomme, ConsommeParams, MIN_MTU};
use pal_async::{DefaultDriver, DefaultPool, driver::Driver};
use socket2::{Domain, Protocol, Socket, Type};
use std::{
    future::poll_fn,
    net::{Ipv4Addr, SocketAddrV4},
    pin::pin,
    thread::{self, JoinHandle},
};

#[cfg(test)]
#[path = "net_tests.rs"]
mod tests;

// Legacy virtio_net_hdr without mergeable buffers or checksum offload.
const HEADER: usize = 10;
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

    pub(crate) fn adapter(&self) -> Result<Option<Nic>> {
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
        Ok(Some(Nic {
            mac,
            tx,
            rx,
            worker: Some(worker),
        }))
    }
}

struct Host {
    driver: DefaultDriver,
    frames: Sender<Vec<u8>>,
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
            packet.extend_from_slice(frame);
            let _ = self.frames.try_send(packet);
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

    pub fn process(&mut self, ram: &Ram, queue: &mut Queue, index: usize) -> Result<()> {
        let receiving = index == 0;
        let start = queue.last;
        for _ in 0..Q {
            if receiving && !self.has_rx() {
                break;
            }
            let Some(head) = queue.head(ram)? else { break };
            // RX descriptors may provide much more space than an Ethernet MTU.
            let chain = queue.chain(ram, head, 65536)?;
            let len: usize = chain.iter().map(|d| d.len).sum();
            let mut written = 0;
            if chain.iter().all(|d| d.write == receiving) {
                if receiving {
                    let Ok(packet) = self.rx.try_recv() else {
                        break;
                    };
                    if packet.len() <= len {
                        for d in chain {
                            let n = d.len.min(packet.len() - written);
                            ram.put(d.addr, &packet[written..written + n])?;
                            written += n;
                            if written == packet.len() {
                                break;
                            }
                        }
                    }
                } else if (HEADER + 14..=HEADER + MIN_MTU).contains(&len) {
                    let mut packet = vec![0; len];
                    let mut offset = 0;
                    for d in chain {
                        ram.get(d.addr, &mut packet[offset..offset + d.len])?;
                        offset += d.len;
                    }
                    if packet[0] == 0 && packet[1] == 0 && supported(&packet[HEADER..]) {
                        packet.drain(..HEADER);
                        // Never stall the vCPU on a saturated network.
                        let _ = self.tx.try_send(Event::Packet(packet));
                    }
                }
            }
            queue.complete(ram, head, written as u32)?;
        }
        if receiving && queue.last != start {
            // Wake the stack if it stopped polling sockets due to a full RX
            // channel. A pending TX packet also guarantees another poll.
            let _ = self.tx.try_send(Event::RxSpace);
        }
        Ok(())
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
