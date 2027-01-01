//! Tiny built-in HTTP server on the NAT gateway (`10.0.2.1:80`) that serves
//! the self-contained FreeBSD/GhostBSD VDAgent clipboard installer at `/bsd`.
use crate::{
    net::NO_OFFLOAD,
    udp::{ETHERNET, Ends, IP, checksum, word},
};
use consomme::Client;
use std::{
    collections::HashMap,
    net::Ipv4Addr,
    sync::Arc,
    time::{Duration, Instant},
};

const INSTALL_SH: &str = include_str!("bsd/install.sh");
const VDAGENT_PY: &str = include_str!("bsd/bluevm-vdagent.py");

const TCP_PROTO: u8 = 6;
const TCP_HDR: usize = 20;
const HTTP_PORT: u16 = 80;
const MAX_SEG: usize = 1400;
const MAX_WINDOW_SEGS: usize = 8;
const MAX_CONNS: usize = 8;
const MAX_REQ: usize = 4096;
const IDLE_TIMEOUT: Duration = Duration::from_secs(30);

const FIN: u8 = 0x01;
const SYN: u8 = 0x02;
const RST: u8 = 0x04;
const PSH: u8 = 0x08;
const ACK: u8 = 0x10;

/// Assemble the single-file FreeBSD/GhostBSD installer script with the Python
/// VDAgent bridge embedded inline (strictly LF line endings).
pub fn script() -> Vec<u8> {
    let py = VDAGENT_PY
        .strip_prefix("#!/usr/bin/env python3\n")
        .unwrap_or(VDAGENT_PY)
        .trim_end_matches('\n');
    INSTALL_SH.replace("@VDAGENT_PY@", py).into_bytes()
}

fn http_response(status: &str, content_type: &str, body: &[u8]) -> Arc<[u8]> {
    let mut resp = format!(
        "HTTP/1.0 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )
    .into_bytes();
    resp.extend_from_slice(body);
    resp.into()
}

struct Conn {
    client_next: u32,
    body_start: u32,
    req: Vec<u8>,
    body: Option<Arc<[u8]>>,
    acked: usize,
    sent_end: usize,
    fin_sent: bool,
    peer_window: usize,
    last_active: Instant,
}

pub struct BsdHttp {
    ends: Ends,
    ok: Arc<[u8]>,
    not_found: Arc<[u8]>,
    conns: HashMap<(Ipv4Addr, u16), Conn>,
    next_isn: u32,
    ip_id: u16,
}

impl BsdHttp {
    pub fn new(ends: Ends) -> Self {
        Self {
            ends,
            ok: http_response("200 OK", "text/x-shellscript", &script()),
            not_found: http_response("404 Not Found", "text/plain", b"not found\n"),
            conns: HashMap::new(),
            next_isn: 0x4256_4d01,
            ip_id: 1,
        }
    }

    /// Inspect an outbound Ethernet frame from the guest. Returns `true` if the
    /// frame targeted `10.0.2.1:80` and was handled here.
    pub fn handle(&mut self, frame: &[u8], client: &mut impl Client) -> bool {
        if frame.len() < ETHERNET + IP + TCP_HDR || frame.get(12..14) != Some(&[8, 0]) {
            return false;
        }
        let ip = &frame[ETHERNET..];
        if ip[0] >> 4 != 4 || ip[9] != TCP_PROTO {
            return false;
        }
        let ihl = usize::from(ip[0] & 0x0f) * 4;
        if ihl < IP || ip.len() < ihl + TCP_HDR {
            return false;
        }
        let dst_ip = Ipv4Addr::new(ip[16], ip[17], ip[18], ip[19]);
        if dst_ip != self.ends.gateway.1 {
            return false;
        }
        let ip_total = usize::from(word(ip, 2));
        if ip_total < ihl + TCP_HDR || ip_total > ip.len() {
            return false;
        }
        let tcp = &ip[ihl..ip_total];
        let src_port = word(tcp, 0);
        let dst_port = word(tcp, 2);
        if dst_port != HTTP_PORT {
            return false;
        }
        let data_off = usize::from(tcp[12] >> 4) * 4;
        if data_off < TCP_HDR || data_off > tcp.len() {
            return true;
        }
        let src_ip = Ipv4Addr::new(ip[12], ip[13], ip[14], ip[15]);
        let key = (src_ip, src_port);
        let seq = u32::from_be_bytes([tcp[4], tcp[5], tcp[6], tcp[7]]);
        let ack = u32::from_be_bytes([tcp[8], tcp[9], tcp[10], tcp[11]]);
        let flags = tcp[13];
        let window = usize::from(word(tcp, 14)).max(MAX_SEG);
        let payload = &tcp[data_off..];
        let now = Instant::now();

        self.conns
            .retain(|_, c| now.duration_since(c.last_active) < IDLE_TIMEOUT);

        if flags & RST != 0 {
            self.conns.remove(&key);
            return true;
        }

        if flags & SYN != 0 && flags & ACK == 0 {
            if self.conns.len() >= MAX_CONNS
                && !self.conns.contains_key(&key)
                && let Some(oldest) = self
                    .conns
                    .iter()
                    .min_by_key(|(_, c)| c.last_active)
                    .map(|(&k, _)| k)
            {
                self.conns.remove(&oldest);
            }
            let isn = self.next_isn;
            self.next_isn = self.next_isn.wrapping_add(0x10_0000);
            let conn = Conn {
                client_next: seq.wrapping_add(1),
                body_start: isn.wrapping_add(1),
                req: Vec::new(),
                body: None,
                acked: 0,
                sent_end: 0,
                fin_sent: false,
                peer_window: window,
                last_active: now,
            };
            let client_next = conn.client_next;
            self.conns.insert(key, conn);
            // Advertise MSS = 1460 so the guest sends clean segments.
            let opts = [2u8, 4, 0x05, 0xb4];
            self.send_tcp(key, isn, client_next, SYN | ACK, &opts, &[], client);
            return true;
        }

        let Some(conn) = self.conns.get_mut(&key) else {
            return true;
        };
        conn.last_active = now;
        conn.peer_window = window;

        if conn.body.is_none() {
            if !payload.is_empty() && seq == conn.client_next {
                let take = payload.len().min(MAX_REQ.saturating_sub(conn.req.len()));
                conn.req.extend_from_slice(&payload[..take]);
                conn.client_next = conn.client_next.wrapping_add(take as u32);
            }
            let done_hdr = conn.req.windows(4).any(|w| w == b"\r\n\r\n")
                || conn.req.windows(2).any(|w| w == b"\n\n");
            let client_next = conn.client_next;
            if done_hdr || conn.req.len() >= MAX_REQ {
                let first_line = conn.req.split(|&b| b == b'\n').next().unwrap_or(&[]);
                let is_ok = first_line.starts_with(b"GET /bsd ")
                    || first_line.starts_with(b"GET /bsd\r")
                    || first_line.starts_with(b"GET / ")
                    || first_line.starts_with(b"GET /\r");
                let body = if is_ok {
                    self.ok.clone()
                } else {
                    self.not_found.clone()
                };
                conn.body = Some(body);
                self.send_window(key, client);
            } else if !payload.is_empty() {
                let seq_out = conn.body_start;
                self.send_tcp(key, seq_out, client_next, ACK, &[], &[], client);
            }
            return true;
        }

        let mut close = false;
        let mut need_ack = false;
        if flags & FIN != 0 && seq.wrapping_add(payload.len() as u32) == conn.client_next {
            conn.client_next = conn.client_next.wrapping_add(payload.len() as u32 + 1);
            need_ack = true;
        }

        let body_len = conn.body.as_ref().unwrap().len();
        let mut retransmit = false;
        if flags & ACK != 0 {
            let rel = ack.wrapping_sub(conn.body_start) as usize;
            let max_rel = conn.sent_end + usize::from(conn.fin_sent);
            if rel > conn.acked && rel <= max_rel {
                conn.acked = rel.min(body_len);
                if conn.fin_sent && rel == body_len + 1 {
                    close = true;
                }
            } else if rel == conn.acked && conn.acked < conn.sent_end {
                retransmit = true;
            }
        }

        if close {
            if need_ack {
                let seq_out = conn.body_start.wrapping_add(body_len as u32 + 1);
                let ack_out = conn.client_next;
                self.send_tcp(key, seq_out, ack_out, ACK, &[], &[], client);
            }
            self.conns.remove(&key);
            return true;
        }

        if retransmit {
            let conn = self.conns.get(&key).unwrap();
            let body = conn.body.as_ref().unwrap().clone();
            let start = conn.acked;
            let end = (start + MAX_SEG).min(body.len());
            let mut f = ACK;
            if end == body.len() {
                f |= PSH | FIN;
            }
            let seq_out = conn.body_start.wrapping_add(start as u32);
            let ack_out = conn.client_next;
            self.send_tcp(key, seq_out, ack_out, f, &[], &body[start..end], client);
            return true;
        }

        let before = conn.sent_end;
        let before_fin = conn.fin_sent;
        self.send_window(key, client);
        if let Some(conn) = self.conns.get(&key)
            && need_ack
            && conn.sent_end == before
            && conn.fin_sent == before_fin
        {
            let seq_out = conn
                .body_start
                .wrapping_add((conn.sent_end + usize::from(conn.fin_sent)) as u32);
            let ack_out = conn.client_next;
            self.send_tcp(key, seq_out, ack_out, ACK, &[], &[], client);
        }
        true
    }

    fn send_window(&mut self, key: (Ipv4Addr, u16), client: &mut impl Client) {
        let mut to_send = Vec::new();
        let (body_start, ack_out, body) = {
            let Some(conn) = self.conns.get_mut(&key) else {
                return;
            };
            let Some(body) = conn.body.as_ref().cloned() else {
                return;
            };
            let win = conn.peer_window.min(MAX_WINDOW_SEGS * MAX_SEG);
            let limit = conn.acked.saturating_add(win).min(body.len());
            while conn.sent_end < limit {
                let start = conn.sent_end;
                let end = (start + MAX_SEG).min(limit);
                let is_last = end == body.len();
                let mut f = ACK;
                if is_last {
                    f |= PSH | FIN;
                    conn.fin_sent = true;
                }
                to_send.push((start, end, f));
                conn.sent_end = end;
            }
            (conn.body_start, conn.client_next, body)
        };
        for (start, end, f) in to_send {
            let seq_out = body_start.wrapping_add(start as u32);
            self.send_tcp(key, seq_out, ack_out, f, &[], &body[start..end], client);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn send_tcp(
        &mut self,
        (dst_ip, dst_port): (Ipv4Addr, u16),
        seq: u32,
        ack: u32,
        flags: u8,
        options: &[u8],
        payload: &[u8],
        client: &mut impl Client,
    ) {
        let tcp_hdr_len = TCP_HDR + options.len();
        debug_assert!(tcp_hdr_len.is_multiple_of(4));
        let total = ETHERNET + IP + tcp_hdr_len + payload.len();
        let mut frame = vec![0u8; total];

        // Ethernet header
        frame[0..6].copy_from_slice(&self.ends.guest.0);
        frame[6..12].copy_from_slice(&self.ends.gateway.0);
        frame[12..14].copy_from_slice(&[0x08, 0x00]);

        // IPv4 header
        let ip_len = (IP + tcp_hdr_len + payload.len()) as u16;
        let ip_id = self.ip_id;
        self.ip_id = self.ip_id.wrapping_add(1);
        let ip = &mut frame[ETHERNET..ETHERNET + IP];
        ip[0] = 0x45;
        ip[2..4].copy_from_slice(&ip_len.to_be_bytes());
        ip[4..6].copy_from_slice(&ip_id.to_be_bytes());
        ip[8] = 64;
        ip[9] = TCP_PROTO;
        ip[12..16].copy_from_slice(&self.ends.gateway.1.octets());
        ip[16..20].copy_from_slice(&dst_ip.octets());
        let ip_sum = checksum(&[ip]);
        ip[10..12].copy_from_slice(&ip_sum.to_be_bytes());

        // TCP header + options + payload
        let tcp_len = (tcp_hdr_len + payload.len()) as u16;
        let tcp = &mut frame[ETHERNET + IP..];
        tcp[0..2].copy_from_slice(&HTTP_PORT.to_be_bytes());
        tcp[2..4].copy_from_slice(&dst_port.to_be_bytes());
        tcp[4..8].copy_from_slice(&seq.to_be_bytes());
        tcp[8..12].copy_from_slice(&ack.to_be_bytes());
        tcp[12] = ((tcp_hdr_len / 4) as u8) << 4;
        tcp[13] = flags;
        tcp[14..16].copy_from_slice(&65535u16.to_be_bytes());
        tcp[TCP_HDR..tcp_hdr_len].copy_from_slice(options);
        tcp[tcp_hdr_len..].copy_from_slice(payload);

        let mut pseudo = [0u8; 12];
        pseudo[0..4].copy_from_slice(&self.ends.gateway.1.octets());
        pseudo[4..8].copy_from_slice(&dst_ip.octets());
        pseudo[9] = TCP_PROTO;
        pseudo[10..12].copy_from_slice(&tcp_len.to_be_bytes());
        let tcp_sum = checksum(&[&pseudo, tcp]);
        tcp[16..18].copy_from_slice(&tcp_sum.to_be_bytes());

        client.recv(&frame, &NO_OFFLOAD);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use consomme::ChecksumState;
    use pal_async::{DefaultDriver, DefaultPool, driver::Driver};

    struct Capture {
        driver: DefaultDriver,
        frames: Vec<Vec<u8>>,
    }

    impl Client for Capture {
        fn driver(&self) -> &dyn Driver {
            &self.driver
        }
        fn recv(&mut self, frame: &[u8], _: &ChecksumState) {
            self.frames.push(frame.to_vec());
        }
        fn rx_mtu(&mut self) -> usize {
            1500
        }
    }

    fn ends() -> Ends {
        Ends {
            gateway: ([2, 0, 0, 0, 0, 1], Ipv4Addr::new(10, 0, 2, 1)),
            guest: ([2, 0, 0, 0, 0, 2], Ipv4Addr::new(10, 0, 2, 2)),
        }
    }

    fn guest_tcp(
        dst_ip: Ipv4Addr,
        src_port: u16,
        dst_port: u16,
        seq: u32,
        ack: u32,
        flags: u8,
        payload: &[u8],
    ) -> Vec<u8> {
        let mut frame = vec![0u8; ETHERNET + IP + TCP_HDR + payload.len()];
        frame[12..14].copy_from_slice(&[8, 0]);
        let ip_len = (IP + TCP_HDR + payload.len()) as u16;
        let ip = &mut frame[ETHERNET..ETHERNET + IP];
        ip[0] = 0x45;
        ip[2..4].copy_from_slice(&ip_len.to_be_bytes());
        ip[9] = TCP_PROTO;
        ip[12..16].copy_from_slice(&[10, 0, 2, 2]);
        ip[16..20].copy_from_slice(&dst_ip.octets());
        let tcp = &mut frame[ETHERNET + IP..];
        tcp[0..2].copy_from_slice(&src_port.to_be_bytes());
        tcp[2..4].copy_from_slice(&dst_port.to_be_bytes());
        tcp[4..8].copy_from_slice(&seq.to_be_bytes());
        tcp[8..12].copy_from_slice(&ack.to_be_bytes());
        tcp[12] = 0x50;
        tcp[13] = flags;
        tcp[14..16].copy_from_slice(&4200u16.to_be_bytes());
        tcp[TCP_HDR..].copy_from_slice(payload);
        frame
    }

    fn verify_and_parse(frame: &[u8]) -> (u32, u32, u8, Vec<u8>) {
        let ip = &frame[ETHERNET..];
        assert_eq!(checksum(&[&ip[..IP]]), 0, "bad IPv4 checksum");
        let ip_total = usize::from(word(ip, 2));
        let tcp = &ip[IP..ip_total];
        let mut pseudo = [0u8; 12];
        pseudo[0..4].copy_from_slice(&ip[12..16]);
        pseudo[4..8].copy_from_slice(&ip[16..20]);
        pseudo[9] = TCP_PROTO;
        pseudo[10..12].copy_from_slice(&(tcp.len() as u16).to_be_bytes());
        assert_eq!(checksum(&[&pseudo, tcp]), 0, "bad TCP checksum");
        let hdr = usize::from(tcp[12] >> 4) * 4;
        let seq = u32::from_be_bytes([tcp[4], tcp[5], tcp[6], tcp[7]]);
        let ack = u32::from_be_bytes([tcp[8], tcp[9], tcp[10], tcp[11]]);
        (seq, ack, tcp[13], tcp[hdr..].to_vec())
    }

    #[test]
    fn assembled_script_is_valid_self_contained_lf() {
        let s = std::str::from_utf8(&script()).unwrap().to_owned();
        assert!(!s.contains('\r'));
        assert!(s.starts_with("#!/bin/sh\n"));
        assert!(!s.contains("@VDAGENT_PY@"));
        assert!(s.contains("class AgentBridge:"));
    }

    #[test]
    fn serves_bsd_script_over_tcp_with_retransmit_and_404() {
        let pool = DefaultPool::new();
        let mut cap = Capture {
            driver: pool.driver(),
            frames: Vec::new(),
        };
        let mut http = BsdHttp::new(ends());

        // Non-gateway or non-port-80 packets are ignored.
        assert!(!http.handle(
            &guest_tcp(Ipv4Addr::new(1, 1, 1, 1), 40000, 80, 1, 0, SYN, &[]),
            &mut cap
        ));
        assert!(!http.handle(
            &guest_tcp(Ipv4Addr::new(10, 0, 2, 1), 40000, 8080, 1, 0, SYN, &[]),
            &mut cap
        ));

        // 3-way handshake + GET /bsd
        assert!(http.handle(
            &guest_tcp(Ipv4Addr::new(10, 0, 2, 1), 50000, 80, 100, 0, SYN, &[]),
            &mut cap
        ));
        let (srv_isn, ack, flags, _) = verify_and_parse(&cap.frames.pop().unwrap());
        assert_eq!((ack, flags), (101, SYN | ACK));
        let mut srv_ack = srv_isn.wrapping_add(1);
        let body_start = srv_ack;
        let req = b"GET /bsd HTTP/1.1\r\nHost: 10.0.2.1\r\n\r\n";
        assert!(http.handle(
            &guest_tcp(
                Ipv4Addr::new(10, 0, 2, 1),
                50000,
                80,
                101,
                srv_ack,
                ACK | PSH,
                req
            ),
            &mut cap
        ));

        let mut received = Vec::new();
        let mut saw_fin = false;
        let mut dup_tested = false;
        while !saw_fin {
            assert!(!cap.frames.is_empty(), "stalled before FIN");
            let mut frames = std::mem::take(&mut cap.frames);
            for frame in frames.drain(..) {
                let (seq, _, f, data) = verify_and_parse(&frame);
                if seq == srv_ack {
                    received.extend_from_slice(&data);
                    srv_ack = srv_ack.wrapping_add(data.len() as u32);
                    if f & FIN != 0 {
                        saw_fin = true;
                        srv_ack = srv_ack.wrapping_add(1);
                    }
                }
            }
            if !dup_tested && !saw_fin {
                // Duplicate ACK for `body_start` (with unacked data in flight) retransmits segment 0.
                dup_tested = true;
                assert!(http.handle(
                    &guest_tcp(
                        Ipv4Addr::new(10, 0, 2, 1),
                        50000,
                        80,
                        101 + req.len() as u32,
                        body_start,
                        ACK,
                        &[]
                    ),
                    &mut cap
                ));
                let (re_seq, _, _, re_data) = verify_and_parse(&cap.frames.pop().unwrap());
                assert_eq!(re_seq, body_start);
                assert!(!re_data.is_empty());
            }
            assert!(http.handle(
                &guest_tcp(
                    Ipv4Addr::new(10, 0, 2, 1),
                    50000,
                    80,
                    101 + req.len() as u32,
                    srv_ack,
                    ACK,
                    &[]
                ),
                &mut cap
            ));
        }
        assert!(dup_tested);
        let split = received.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
        let hdr = std::str::from_utf8(&received[..split]).unwrap();
        assert!(hdr.starts_with("HTTP/1.0 200 OK"));
        assert_eq!(&received[split + 4..], script());

        // 404 for unknown path
        assert!(http.handle(
            &guest_tcp(Ipv4Addr::new(10, 0, 2, 1), 50001, 80, 200, 0, SYN, &[]),
            &mut cap
        ));
        let (srv_isn2, _, _, _) = verify_and_parse(&cap.frames.pop().unwrap());
        assert!(http.handle(
            &guest_tcp(
                Ipv4Addr::new(10, 0, 2, 1),
                50001,
                80,
                201,
                srv_isn2 + 1,
                ACK | PSH,
                b"GET /other HTTP/1.1\r\n\r\n"
            ),
            &mut cap
        ));
        let (_, _, f, data) = verify_and_parse(&cap.frames.pop().unwrap());
        assert_ne!(f & FIN, 0);
        assert!(data.starts_with(b"HTTP/1.0 404 Not Found"));
    }
}
