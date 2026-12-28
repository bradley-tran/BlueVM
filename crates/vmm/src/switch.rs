//! Passes frames between the VMs of a network, and answers their questions
//! about each other. Everything else is up to the NAT.
use crate::{
    net::packet,
    udp::{Datagram, ETHERNET, IP, PROTOCOL as UDP, word},
};
use async_channel::Sender;
use bluevm_core::{
    DOMAIN, GATEWAY, MEMBERS, Member, SUBNET,
    links::{Inbox, Links},
    mac,
};
use std::{net::Ipv4Addr, sync::Arc};

type Mac = [u8; 6];

const IPV4: [u8; 2] = [8, 0];
const ARP: [u8; 2] = [8, 6];
const DNS: u16 = 53;
const DHCP_SERVER: u16 = 67;
const DHCP_CLIENT: u16 = 68;
/// Seconds for which guests remember an address.
const TTL: u32 = 5;

/// Hands frames to the guest.
#[derive(Clone)]
pub struct Output {
    pub frames: Sender<Vec<u8>>,
    pub wake: Arc<dyn Fn() + Send + Sync>,
}

impl Output {
    /// The frame is lost if the guest has no room.
    pub fn send(&self, frame: &[u8]) {
        if self.frames.try_send(packet(frame)).is_ok() {
            (self.wake)();
        }
    }
}

pub struct Switch {
    links: Arc<Links>,
    own: (Mac, Ipv4Addr),
    private: bool,
    output: Output,
}

/// Whether the NAT gets to see a frame too.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum Next {
    Nat,
    Done,
}

impl Switch {
    pub fn new(links: Arc<Links>, own: (Mac, Ipv4Addr), private: bool, output: Output) -> Self {
        links.attach(Inbox {
            accept: Arc::new(move |from, frame| {
                let from = (mac(from.id), from.address);
                accepted(frame, from, own).then(|| packet(frame))
            }),
            frames: output.frames.clone(),
            wake: output.wake.clone(),
        });
        Self {
            links,
            own,
            private,
            output,
        }
    }

    /// Take a frame from the guest.
    pub fn send(&self, frame: &[u8]) -> Next {
        match frame.get(12..14) {
            Some(kind) if kind == ARP => self.arp(frame),
            Some(kind) if kind == IPV4 => self.ip(frame),
            _ => Next::Done,
        }
    }

    /// The NAT would answer for all addresses, so this has to come first.
    fn arp(&self, frame: &[u8]) -> Next {
        let Some((target, reply)) = arp_reply(frame) else {
            return Next::Done;
        };
        let [net @ .., last] = target.octets();
        if net != SUBNET || !MEMBERS.contains(&last) {
            return Next::Nat;
        }
        // Nobody answers for a VM that does not run.
        let members = self.links.members();
        if let Some(member) = members.iter().find(|m| m.address == target)
            && target != self.own.1
            && self.links.reaches(member.id)
        {
            self.output.send(&reply(mac(member.id)));
        }
        Next::Done
    }

    fn ip(&self, frame: &[u8]) -> Next {
        let nat = match self.private {
            true => Next::Done,
            false => Next::Nat,
        };
        // Only the NAT gives out addresses.
        let Some(ip) = frame.get(ETHERNET..).filter(|ip| ip.len() >= IP) else {
            return Next::Done;
        };
        if ports(frame).is_some_and(|(_, to)| to == DHCP_SERVER)
            && [GATEWAY, Ipv4Addr::BROADCAST].contains(&address(&ip[16..]))
        {
            return Next::Nat;
        }
        if is_group(frame) {
            self.links.send(None, frame);
            return nat;
        }
        let members = self.links.members();
        if let Some(member) = members.iter().find(|m| mac(m.id) == frame[..6]) {
            self.links.send(Some(member.id), frame);
            return Next::Done;
        }
        if let Some(question) = Question::parse(frame)
            && (self.private || question.is_ours())
        {
            let output = self.output.clone();
            let source: Mac = frame[..6].try_into().unwrap_or_default();
            let own = self.own.0;
            self.links.ask(move |members| {
                output.send(&question.answer(members).frame(source, own));
            });
            return Next::Done;
        }
        match self.private && answers_forward(ip) {
            true => Next::Nat,
            false => nat,
        }
    }
}

/// Whether a frame goes to several stations.
fn is_group(frame: &[u8]) -> bool {
    frame[0] & 1 != 0
}

fn address(bytes: &[u8]) -> Ipv4Addr {
    Ipv4Addr::new(bytes[0], bytes[1], bytes[2], bytes[3])
}

/// The ports of a UDP packet, or of its first fragment.
fn ports(frame: &[u8]) -> Option<(u16, u16)> {
    let ip = frame.get(ETHERNET..).filter(|ip| ip.len() >= IP)?;
    if ip[9] != UDP || word(ip, 6) & 0x1fff != 0 {
        return None;
    }
    let udp = ip.get(usize::from(ip[0] & 15) * 4..)?;
    (udp.len() >= 4).then(|| (word(udp, 0), word(udp, 2)))
}

/// Whether a frame from another VM is what it seems to be, and is for this one.
fn accepted(frame: &[u8], from: (Mac, Ipv4Addr), own: (Mac, Ipv4Addr)) -> bool {
    let Some(ip) = frame.get(ETHERNET..).filter(|ip| ip.len() >= IP) else {
        return false;
    };
    let target = address(&ip[16..]);
    let [a, b, c] = SUBNET;
    let everyone = [Ipv4Addr::BROADCAST, Ipv4Addr::new(a, b, c, 255)];
    let dhcp = match ports(frame) {
        Some((_, to)) => matches!(to, DHCP_SERVER | DHCP_CLIENT),
        None => false,
    };
    frame[12..14] == IPV4
        && ip[0] >> 4 == 4
        && frame[6..12] == from.0
        && address(&ip[12..]) == from.1
        && (is_group(frame) || frame[..6] == own.0)
        && (target == own.1 || target.is_multicast() || everyone.contains(&target))
        && !dhcp
}

/// The address that an ARP request asks for, and the answer with a MAC.
fn arp_reply(frame: &[u8]) -> Option<(Ipv4Addr, impl Fn(Mac) -> Vec<u8>)> {
    let arp = frame.get(ETHERNET..ETHERNET + 28)?;
    // Ethernet, IPv4, their lengths, and a request.
    if arp[..8] != [0, 1, 8, 0, 6, 4, 0, 1] {
        return None;
    }
    let (sender, target) = (&arp[8..18], &arp[24..28]);
    let reply = |mac: Mac| {
        [
            &sender[..6],
            &mac,
            &ARP,
            &[0, 1, 8, 0, 6, 4, 0, 2],
            &mac,
            target,
            sender,
        ]
        .concat()
    };
    Some((address(target), reply))
}

/// Whether an IP packet can belong to a connection that a program on Windows opened
/// through a forward. `permitted` has a look at it too.
fn answers_forward(ip: &[u8]) -> bool {
    const TCP: u8 = 6;
    ip[9] == TCP && ip[16..19] == SUBNET && ip[19] > *MEMBERS.end()
}

/// A question to the name server of the network.
struct Question {
    source: (Ipv4Addr, u16),
    target: (Ipv4Addr, u16),
    id: [u8; 2],
    /// The flag that asks for recursion, which the answer repeats.
    recursion: u8,
    /// In lower case, without the dot at the end.
    name: String,
    /// The name, type and class as the guest wrote them.
    bytes: Vec<u8>,
}

struct Answer {
    source: (Ipv4Addr, u16),
    target: (Ipv4Addr, u16),
    payload: Vec<u8>,
}

impl Answer {
    fn frame(&self, source: Mac, target: Mac) -> Vec<u8> {
        let datagram = Datagram {
            source: self.source,
            target: self.target,
            payload: &self.payload,
        };
        datagram.frame(source, target)
    }
}

impl Question {
    fn parse(frame: &[u8]) -> Option<Self> {
        let datagram = Datagram::parse(frame)?;
        if datagram.target != (GATEWAY, DNS) {
            return None;
        }
        let (header, rest) = datagram.payload.split_at_checked(12)?;
        // A standard question, and only one.
        if header[2] & 0xf8 != 0 || header[4..6] != [0, 1] {
            return None;
        }
        let mut labels = Vec::new();
        let mut at = 0;
        loop {
            let len = usize::from(*rest.get(at)?);
            at += 1;
            if len == 0 {
                break;
            }
            // Longer ones are pointers, which a question does not need.
            let label = rest.get(at..at + len).filter(|_| len < 64)?;
            labels.push(String::from_utf8_lossy(label).to_ascii_lowercase());
            at += len;
        }
        Some(Self {
            source: datagram.source,
            target: datagram.target,
            id: [header[0], header[1]],
            recursion: header[2] & 1,
            name: labels.join("."),
            bytes: rest.get(..at + 4)?.to_vec(),
        })
    }

    /// The part of a name before our domain, which is empty for the domain.
    fn host(&self) -> Option<&str> {
        let host = self.name.strip_suffix(DOMAIN)?;
        match host.is_empty() {
            true => Some(host),
            false => host.strip_suffix('.'),
        }
    }

    fn is_ours(&self) -> bool {
        self.host().is_some()
    }

    fn answer(&self, members: &[Member]) -> Answer {
        const NOT_FOUND: u8 = 3;
        let host = self.host();
        let member = members.iter().find(|m| Some(m.host.as_str()) == host);
        let exists = member.is_some() || host == Some("");
        // The type A in the class for the Internet.
        let member = member.filter(|_| self.bytes.ends_with(&[0, 1, 0, 1]));
        let code = if exists { 0 } else { NOT_FOUND };
        let mut payload = self.id.to_vec();
        // An answer with authority, from a server that offers recursion.
        payload.extend([0x84 | self.recursion, 0x80 | code]);
        payload.extend([0, 1, 0, u8::from(member.is_some()), 0, 0, 0, 0]);
        payload.extend(&self.bytes);
        if let Some(member) = member {
            // The name is the one of the question.
            payload.extend([0xc0, 12, 0, 1, 0, 1]);
            payload.extend(TTL.to_be_bytes());
            payload.extend([0, 4]);
            payload.extend(member.address.octets());
        }
        Answer {
            source: self.target,
            target: self.source,
            payload,
        }
    }
}

/// Tell the guest about our domain when the NAT gives it an address. A private
/// VM gets no router, so that connections to other places fail at once.
pub fn lease(frame: &[u8], private: bool) -> Option<Vec<u8>> {
    const OPTIONS: usize = 240;
    const PAD: u8 = 0;
    const ROUTER: u8 = 3;
    const DOMAIN_NAME: u8 = 15;
    const END: u8 = 255;
    let datagram = Datagram::parse(frame)?;
    if (datagram.source.1, datagram.target.1) != (DHCP_SERVER, DHCP_CLIENT) {
        return None;
    }
    let (fixed, mut options) = datagram.payload.split_at_checked(OPTIONS)?;
    // A refusal has no address.
    if fixed[16..20] == [0; 4] {
        return None;
    }
    let mut payload = fixed.to_vec();
    while let Some(&code) = options.first().filter(|&&code| code != END) {
        let len = match code {
            PAD => 1,
            _ => 2 + usize::from(*options.get(1)?),
        };
        let (option, rest) = options.split_at_checked(len)?;
        if code != PAD && !(private && code == ROUTER) {
            payload.extend(option);
        }
        options = rest;
    }
    payload.extend([DOMAIN_NAME, DOMAIN.len() as u8]);
    payload.extend(DOMAIN.as_bytes());
    payload.push(END);
    payload.resize(payload.len().max(datagram.payload.len()), PAD);
    let datagram = Datagram {
        payload: &payload,
        ..datagram
    };
    let mac = |at: usize| Mac::try_from(&frame[at..at + 6]).ok();
    Some(datagram.frame(mac(6)?, mac(0)?))
}

#[cfg(test)]
#[path = "switch_tests.rs"]
mod tests;
