//! UDP port forwards.
//!
//! Consomme can receive for the guest, but the guest's answer would leave from
//! another port than the client wrote to, and most clients ignore that. Here
//! the answer goes out through the socket that received the question.
use crate::net::NO_OFFLOAD;
use bluevm_core::{Forward, SUBNET};
use consomme::Client;
use pal_async::{
    driver::Driver,
    interest::{InterestSlot, PollEvents},
    socket::PolledSocket,
};
use std::{
    collections::HashMap,
    io::{self, ErrorKind},
    net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket},
    task::{Context, Poll},
    time::{Duration, Instant},
};

pub const ETHERNET: usize = 14;
pub const IP: usize = 20;
const UDP: usize = 8;
/// More would need IP fragments, which the NAT does not support.
const MAX_PAYLOAD: usize = 1500 - IP - UDP;
pub const PROTOCOL: u8 = 17;
/// The guest can answer a client for this long after its last packet. Without
/// a limit it could write to any UDP port on Windows' loopback address.
const ANSWER_TIME: Duration = Duration::from_secs(5 * 60);

/// Anyone in the LAN can send packets, also with invented addresses.
const MAX_CLIENTS: usize = 1024;

/// Both ends of the virtual network, as in the NAT's own packets.
#[derive(Clone, Copy)]
pub struct Ends {
    pub gateway: ([u8; 6], Ipv4Addr),
    pub guest: ([u8; 6], Ipv4Addr),
}

struct Rule {
    forward: Forward,
    socket: PolledSocket<UdpSocket>,
    /// Until when each client gets answers, by its address and port.
    clients: HashMap<(Ipv4Addr, u16), Instant>,
}

impl Rule {
    /// The address of a client in the packets for the guest. Nothing if the
    /// guest does not get this packet.
    fn shown(&self, from: Ipv4Addr, gateway: Ipv4Addr) -> Option<Ipv4Addr> {
        if from == Ipv4Addr::LOCALHOST {
            return Some(gateway);
        }
        // The address of another VM, or of the gateway.
        let is_virtual = from.octets()[..3] == SUBNET;
        (self.forward.lan && !is_virtual && !from.is_multicast()).then_some(from)
    }

    fn remember(&mut self, client: (Ipv4Addr, u16)) {
        let clients = &mut self.clients;
        if clients.len() >= MAX_CLIENTS && !clients.contains_key(&client) {
            let oldest = clients.iter().min_by_key(|(_, end)| **end);
            if let Some(oldest) = oldest.map(|(client, _)| *client) {
                clients.remove(&oldest);
            }
        }
        clients.insert(client, Instant::now() + ANSWER_TIME);
    }
}

pub struct Relay {
    ends: Ends,
    rules: Vec<Rule>,
}

/// The Internet checksum over 16-bit words.
pub fn checksum(parts: &[&[u8]]) -> u16 {
    // Only the last part can have an odd length.
    let words = parts.iter().flat_map(|part| part.chunks(2));
    let mut sum: u32 = words
        .map(|w| u32::from(w[0]) << 8 | u32::from(w.get(1).copied().unwrap_or(0)))
        .sum();
    while sum > 0xffff {
        sum = (sum >> 16) + (sum & 0xffff);
    }
    !sum as u16
}

pub fn word(bytes: &[u8], at: usize) -> u16 {
    u16::from_be_bytes([bytes[at], bytes[at + 1]])
}

/// A complete UDP packet in an Ethernet frame.
pub struct Datagram<'a> {
    pub source: (Ipv4Addr, u16),
    pub target: (Ipv4Addr, u16),
    pub payload: &'a [u8],
}

impl<'a> Datagram<'a> {
    pub fn parse(frame: &'a [u8]) -> Option<Self> {
        let ip = frame.get(ETHERNET..)?;
        if ip.len() < IP || frame[12..14] != [8, 0] || ip[0] >> 4 != 4 || ip[9] != PROTOCOL {
            return None;
        }
        // Fragments have an offset or the flag for more of them.
        if word(ip, 6) & 0x3fff != 0 {
            return None;
        }
        let header = usize::from(ip[0] & 15) * 4;
        let udp = ip.get(header..usize::from(word(ip, 2)))?;
        if header < IP || udp.len() < UDP {
            return None;
        }
        let address = |at: usize| Ipv4Addr::new(ip[at], ip[at + 1], ip[at + 2], ip[at + 3]);
        Some(Self {
            source: (address(12), word(udp, 0)),
            target: (address(16), word(udp, 2)),
            payload: udp.get(UDP..usize::from(word(udp, 4)))?,
        })
    }

    pub fn frame(&self, source: [u8; 6], target: [u8; 6]) -> Vec<u8> {
        let udp_len = (UDP + self.payload.len()) as u16;
        let mut ip = [0; IP];
        ip[0] = 0x45;
        ip[2..4].copy_from_slice(&(IP as u16 + udp_len).to_be_bytes());
        ip[6] = 0x40; // Don't fragment.
        ip[8] = 64;
        ip[9] = PROTOCOL;
        ip[12..16].copy_from_slice(&self.source.0.octets());
        ip[16..20].copy_from_slice(&self.target.0.octets());
        let sum = checksum(&[&ip]);
        ip[10..12].copy_from_slice(&sum.to_be_bytes());

        let mut udp = [0; UDP];
        udp[..2].copy_from_slice(&self.source.1.to_be_bytes());
        udp[2..4].copy_from_slice(&self.target.1.to_be_bytes());
        udp[4..6].copy_from_slice(&udp_len.to_be_bytes());
        let pseudo = [0, PROTOCOL, udp[4], udp[5]];
        // Zero means that there is no checksum.
        let sum = match checksum(&[&ip[12..], &pseudo, &udp, self.payload]) {
            0 => 0xffff,
            sum => sum,
        };
        udp[6..].copy_from_slice(&sum.to_be_bytes());
        [&target[..], &source, &[8, 0], &ip, &udp, self.payload].concat()
    }
}

impl Relay {
    pub fn new(ends: Ends) -> Self {
        Self {
            ends,
            rules: Vec::new(),
        }
    }

    pub fn open(
        &mut self,
        driver: &dyn Driver,
        forward: Forward,
        socket: UdpSocket,
    ) -> io::Result<()> {
        self.rules.push(Rule {
            forward,
            socket: PolledSocket::new(driver, socket)?,
            clients: HashMap::new(),
        });
        Ok(())
    }

    pub fn close(&mut self, forward: Forward) {
        self.rules.retain(|rule| rule.forward != forward);
    }

    /// Pass on what clients sent, for as long as the guest has room.
    pub fn poll(&mut self, cx: &mut Context<'_>, client: &mut impl Client) {
        let mut buffer = [0; MAX_PAYLOAD];
        for rule in &mut self.rules {
            while client.rx_mtu() != 0 {
                let received =
                    rule.socket
                        .poll_io(cx, InterestSlot::Read, PollEvents::IN, |socket| {
                            socket.get().recv_from(&mut buffer)
                        });
                let (len, from) = match received {
                    Poll::Pending => break,
                    Poll::Ready(Ok(received)) => received,
                    Poll::Ready(Err(error)) if is_about_one_packet(&error) => continue,
                    Poll::Ready(Err(error)) => {
                        tracing::warn!(%error, rule = %rule.forward, "cannot receive UDP packets");
                        break;
                    }
                };
                let IpAddr::V4(address) = from.ip() else {
                    continue;
                };
                let Some(shown) = rule.shown(address, self.ends.gateway.1) else {
                    continue;
                };
                rule.remember((address, from.port()));
                let datagram = Datagram {
                    source: (shown, from.port()),
                    target: (self.ends.guest.1, rule.forward.guest.get()),
                    payload: &buffer[..len],
                };
                let frame = datagram.frame(self.ends.gateway.0, self.ends.guest.0);
                client.recv(&frame, &NO_OFFLOAD);
            }
        }
    }

    /// Take a frame from the guest if it answers a client.
    pub fn send(&mut self, frame: &[u8]) -> bool {
        if self.rules.is_empty() {
            return false;
        }
        let Some(datagram) = Datagram::parse(frame) else {
            return false;
        };
        let ((from, guest), (to, port)) = (datagram.source, datagram.target);
        if from != self.ends.guest.1 {
            return false;
        }
        let client = match to == self.ends.gateway.1 {
            true => (Ipv4Addr::LOCALHOST, port),
            false => (to, port),
        };
        let Some(rule) = self
            .rules
            .iter()
            .find(|rule| rule.forward.guest.get() == guest)
        else {
            return false;
        };
        if rule
            .clients
            .get(&client)
            .is_none_or(|&end| end < Instant::now())
        {
            return false;
        }
        let client = SocketAddr::from(client);
        // As on any network, a packet can get lost.
        if let Err(error) = rule.socket.get().send_to(datagram.payload, client) {
            tracing::debug!(%error, rule = %rule.forward, "dropped UDP answer");
        }
        true
    }
}

/// Windows reports here that an earlier answer found no listener, or that a
/// packet was too large for the buffer. The next packet can still be good.
fn is_about_one_packet(error: &io::Error) -> bool {
    const WSAEMSGSIZE: i32 = 10040;
    error.kind() == ErrorKind::ConnectionReset || error.raw_os_error() == Some(WSAEMSGSIZE)
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use anyhow::Result;
    use consomme::ChecksumState;
    use pal_async::{DefaultDriver, DefaultPool, timer::PolledTimer};
    use std::future::poll_fn;

    const GATEWAY: ([u8; 6], Ipv4Addr) = ([1; 6], Ipv4Addr::new(10, 0, 2, 1));
    const GUEST: ([u8; 6], Ipv4Addr) = ([2; 6], Ipv4Addr::new(10, 0, 2, 2));

    /// What a guest finds in a packet: the client's port, its own port and the
    /// payload.
    pub fn received(frame: &[u8]) -> (u16, u16, Vec<u8>) {
        let datagram = Datagram::parse(frame).expect("a UDP packet");
        let (ip, udp) = frame[ETHERNET..].split_at(IP);
        assert_eq!(checksum(&[ip]), 0);
        let len = (udp.len() as u16).to_be_bytes();
        assert_eq!(
            checksum(&[&ip[12..], &[0, PROTOCOL, len[0], len[1]], udp]),
            0
        );
        assert_eq!((datagram.source.0, datagram.target.0), (GATEWAY.1, GUEST.1));
        let (client, guest) = (datagram.source.1, datagram.target.1);
        (client, guest, datagram.payload.to_vec())
    }

    /// A packet from the guest to a port of the gateway.
    pub fn answer(from: u16, to: u16, payload: &[u8]) -> Vec<u8> {
        let datagram = Datagram {
            source: (GUEST.1, from),
            target: (GATEWAY.1, to),
            payload,
        };
        datagram.frame(GUEST.0, GATEWAY.0)
    }

    /// A packet from the guest through the gateway to any address.
    pub fn to_address(target: (Ipv4Addr, u16), payload: &[u8]) -> Vec<u8> {
        let datagram = Datagram {
            source: (GUEST.1, 1000),
            target,
            payload,
        };
        datagram.frame(GUEST.0, GATEWAY.0)
    }

    struct Guest {
        driver: DefaultDriver,
        frames: Vec<Vec<u8>>,
        room: usize,
    }

    impl Client for Guest {
        fn driver(&self) -> &dyn Driver {
            &self.driver
        }
        fn recv(&mut self, frame: &[u8], _: &ChecksumState) {
            self.room -= 1;
            self.frames.push(frame.to_vec());
        }
        fn rx_mtu(&mut self) -> usize {
            self.room
        }
    }

    impl Guest {
        /// Poll until `count` packets are there, or for a short while.
        async fn frames(&mut self, relay: &mut Relay, count: usize) -> Vec<Vec<u8>> {
            let mut timer = PolledTimer::new(&self.driver);
            let end = Instant::now() + Duration::from_secs(if count == 0 { 0 } else { 5 });
            while self.frames.len() < count && Instant::now() < end {
                let mut tick = std::pin::pin!(timer.sleep(Duration::from_millis(50)));
                poll_fn(|cx| {
                    let before = self.frames.len();
                    relay.poll(cx, self);
                    if self.frames.len() > before {
                        return Poll::Ready(());
                    }
                    std::future::Future::poll(tick.as_mut(), cx).map(|_| ())
                })
                .await;
            }
            std::mem::take(&mut self.frames)
        }

        async fn wait(&mut self, relay: &mut Relay, count: usize) -> Vec<(u16, u16, Vec<u8>)> {
            let frames = self.frames(relay, count).await;
            frames.iter().map(|frame| received(frame)).collect()
        }
    }

    fn client() -> Result<UdpSocket> {
        let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))?;
        socket.set_read_timeout(Some(Duration::from_millis(500)))?;
        Ok(socket)
    }

    fn port(socket: &UdpSocket) -> u16 {
        socket.local_addr().unwrap().port()
    }

    fn read(socket: &UdpSocket) -> io::Result<Vec<u8>> {
        let mut buffer = [0; 2048];
        let len = socket.recv(&mut buffer)?;
        Ok(buffer[..len].to_vec())
    }

    #[test]
    fn answers_only_reach_recent_clients() -> Result<()> {
        DefaultPool::run_with(async |driver: DefaultDriver| {
            let mut guest = Guest {
                driver: driver.clone(),
                frames: Vec::new(),
                room: 100,
            };
            let mut relay = Relay::new(Ends {
                gateway: GATEWAY,
                guest: GUEST,
            });
            assert!(!relay.send(&answer(53, 1, b"")));
            let forward: Forward = "5353:53/udp".parse()?;
            let host = client()?;
            let address = host.local_addr()?;
            relay.open(&driver, forward, host)?;

            // Both are connected, so they only accept answers from the port
            // that they write to.
            let (one, two) = (client()?, client()?);
            one.connect(address)?;
            two.connect(address)?;
            one.send(b"one")?;
            assert_eq!(
                guest.wait(&mut relay, 1).await,
                [(port(&one), 53, b"one".to_vec())]
            );
            two.send(b"two")?;
            assert_eq!(
                guest.wait(&mut relay, 1).await,
                [(port(&two), 53, b"two".to_vec())]
            );
            assert!(relay.send(&answer(53, port(&one), b"1")));
            assert!(relay.send(&answer(53, port(&two), b"")));
            assert_eq!(read(&one)?, b"1");
            assert_eq!(read(&two)?, b"");

            // Everything else on this address stays out of reach.
            let other = client()?;
            assert!(!relay.send(&answer(53, port(&other), b"x")));
            assert!(!relay.send(&answer(54, port(&one), b"x")));
            let mut wrong = answer(53, port(&one), b"x");
            wrong[ETHERNET + 19] = 3;
            assert!(!relay.send(&wrong));
            let mut fragment = answer(53, port(&one), b"x");
            fragment[ETHERNET + 6] = 0x20;
            assert!(!relay.send(&fragment));
            for client in relay.rules[0].clients.values_mut() {
                *client = Instant::now();
            }
            assert!(!relay.send(&answer(53, port(&one), b"x")));
            for silent in [&one, &other] {
                assert!(read(silent).is_err());
            }

            // The answer to a client that has gone causes an error here.
            two.send(b"two")?;
            assert_eq!(guest.wait(&mut relay, 1).await.len(), 1);
            let gone = port(&two);
            drop(two);
            assert!(relay.send(&answer(53, gone, b"x")));
            one.send(&[1; MAX_PAYLOAD + 1])?;
            one.send(&[2; MAX_PAYLOAD])?;
            let packets = guest.wait(&mut relay, 1).await;
            assert_eq!(packets, [(port(&one), 53, vec![2; MAX_PAYLOAD])]);
            assert!(relay.send(&answer(53, port(&one), &[3; MAX_PAYLOAD])));
            assert_eq!(read(&one)?, [3; MAX_PAYLOAD]);

            // Packets wait until the guest has room.
            guest.room = 1;
            one.send(b"a")?;
            one.send(b"b")?;
            assert_eq!(guest.wait(&mut relay, 1).await.len(), 1);
            guest.room = 1;
            assert_eq!(guest.wait(&mut relay, 1).await[0].2, b"b");

            relay.close(forward);
            assert!(!relay.send(&answer(53, port(&one), b"x")));
            drop(client()?);
            UdpSocket::bind(address)?;
            Ok(())
        })
    }

    #[test]
    fn devices_in_the_lan_have_their_own_address() -> Result<()> {
        DefaultPool::run_with(async |driver: DefaultDriver| {
            let mut guest = Guest {
                driver: driver.clone(),
                frames: Vec::new(),
                room: 100,
            };
            let mut relay = Relay::new(Ends {
                gateway: GATEWAY,
                guest: GUEST,
            });
            let host = client()?;
            let address = host.local_addr()?;
            relay.open(&driver, "lan:5353:53/udp".parse()?, host)?;

            // Two devices with the same port.
            let two = Ipv4Addr::new(127, 0, 0, 2);
            let three = Ipv4Addr::new(127, 0, 0, 3);
            let first = UdpSocket::bind((two, 0))?;
            let second = UdpSocket::bind((three, port(&first)))?;
            let here = client()?;
            let mut shown = Vec::new();
            for socket in [&first, &second, &here] {
                socket.set_read_timeout(Some(Duration::from_millis(500)))?;
                socket.connect(address)?;
                socket.send(b"question")?;
                let frames = guest.frames(&mut relay, 1).await;
                shown.push(Datagram::parse(&frames[0]).unwrap().source);
            }
            let expected = [
                (two, port(&first)),
                (three, port(&first)),
                (GATEWAY.1, port(&here)),
            ];
            assert_eq!(shown, expected);
            let reply = |to: (Ipv4Addr, u16), payload: &[u8]| {
                let datagram = Datagram {
                    source: (GUEST.1, 53),
                    target: to,
                    payload,
                };
                datagram.frame(GUEST.0, GATEWAY.0)
            };
            for (socket, (to, text)) in [&first, &second, &here]
                .into_iter()
                .zip(shown.into_iter().zip([b"1", b"2", b"3"]))
            {
                assert!(relay.send(&reply(to, text)));
                assert_eq!(read(socket)?, text);
            }
            // Nobody has asked from there.
            assert!(!relay.send(&reply((two, port(&here)), b"x")));
            assert!(!relay.send(&reply((GATEWAY.1, port(&first)), b"x")));

            let rule = &mut relay.rules[0];
            let device = Ipv4Addr::new(192, 168, 1, 7);
            assert_eq!(rule.shown(device, GATEWAY.1), Some(device));
            for bad in [GATEWAY.1, GUEST.1, Ipv4Addr::new(224, 0, 0, 1)] {
                assert_eq!(rule.shown(bad, GATEWAY.1), None);
            }
            // Many clients only push out the one that was silent for longest.
            for port in 0..2 * MAX_CLIENTS as u16 {
                rule.remember((device, port));
                rule.remember((two, 1));
            }
            assert_eq!(rule.clients.len(), MAX_CLIENTS);
            assert!(rule.clients.contains_key(&(two, 1)));
            assert!(!rule.clients.contains_key(&(device, 0)));
            rule.forward.lan = false;
            assert_eq!(rule.shown(device, GATEWAY.1), None);
            Ok(())
        })
    }

    #[test]
    fn damaged_packets_are_ignored() {
        let packet = answer(53, 1000, b"data");
        assert!(Datagram::parse(&packet).is_some());
        for len in 0..packet.len() {
            assert!(Datagram::parse(&packet[..len]).is_none(), "{len}");
        }
        for (at, value) in [(12, 0x86), (14, 0x65), (14, 0x44), (14, 0x4f), (23, 6)] {
            let mut bad = packet.clone();
            bad[at] = value;
            assert!(Datagram::parse(&bad).is_none(), "{at}");
        }
        for len in [0u16, 7, 13, 0xffff] {
            let mut bad = packet.clone();
            bad[ETHERNET + IP + 4..][..2].copy_from_slice(&len.to_be_bytes());
            assert!(Datagram::parse(&bad).is_none(), "{len}");
        }
    }
}
