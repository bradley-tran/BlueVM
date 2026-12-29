use super::*;
use crate::{
    ioapic::{Msi, TestSink},
    state::reload,
    udp::{
        checksum,
        tests::{answer, received, to_address},
    },
    virtio::MSIX_CAP_OFF,
};
use std::{
    io::{ErrorKind, Read},
    net::{SocketAddr, TcpListener, TcpStream, UdpSocket},
    time::{Duration, Instant},
};

fn available() -> Result<TcpListener> {
    Ok(TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?)
}

fn noop_wake() -> Arc<dyn Fn() + Send + Sync> {
    Arc::new(|| {})
}

#[test]
fn local_forwards_are_exclusive_and_survive_reboot() -> Result<()> {
    let reserved = available()?;
    let busy = available()?;
    let host = reserved.local_addr()?;
    let rule: Forward = format!("{}:22", host.port()).parse()?;
    let conflict: Forward = format!("{}:80", busy.local_addr()?.port()).parse()?;
    let id = Uuid::new_v4();
    let mut config = Network {
        mode: NetworkMode::Off,
        forwards: vec![rule, conflict],
        joined: None,
    };
    assert!(
        NetworkSession::bind(id, &config, None)?
            .adapter(noop_wake())?
            .is_none()
    );
    drop(reserved);
    config.mode = NetworkMode::Nat;
    let error = NetworkSession::bind(id, &config, None)
        .err()
        .expect("port in use");
    assert!(error.to_string().contains(&conflict.to_string()));
    config.forwards.pop();
    let session = NetworkSession::bind(id, &config, None)?;
    assert_eq!(
        lock(&session.live).ports[0].1.local_addr()?.as_socket(),
        Some(host)
    );
    let mac = session.own.unwrap().0;
    assert_eq!(mac[0] & 3, 2);
    for _ in 0..2 {
        let net = session.adapter(noop_wake())?.unwrap();
        assert_eq!(mac, net.state.nic.mac);
        let (stream, guest) = dial(&net.state.nic, host)?;
        assert_eq!(guest, rule.guest.get());
        drop(stream);
        drop(net);
        assert!(NetworkSession::bind(id, &config, None).is_err());
    }
    drop(session);
    Ok(())
}

/// Connect to a forward. Returns the guest port that the guest gets to see.
fn dial(nic: &Nic, host: SocketAddr) -> Result<(TcpStream, u16)> {
    let stream = TcpStream::connect_timeout(&host, Duration::from_secs(2))?;
    let port = stream.local_addr()?.port();
    loop {
        // The NAT repeats itself, because these guests never answer.
        let packet = receive(nic)?;
        assert_eq!(&packet[10..12], &1u16.to_le_bytes());
        let tcp = &packet[HEADER + 14 + 20..];
        assert_eq!(tcp[13] & 2, 2);
        if tcp[..2] == port.to_be_bytes() {
            return Ok((stream, u16::from_be_bytes([tcp[2], tcp[3]])));
        }
    }
}

/// Change the forwards as an edit does.
fn change(session: &NetworkSession, rules: &[Forward]) -> Result<()> {
    session.commit(session.prepare(rules)?)
}

#[test]
fn forwards_change_while_the_guest_runs() -> Result<()> {
    let (first, second) = (available()?, available()?);
    let (a, b) = (first.local_addr()?, second.local_addr()?);
    let busy = available()?;
    drop((first, second));
    let rule = |host: SocketAddr, guest: u16| -> Forward {
        format!("{}:{guest}", host.port()).parse().unwrap()
    };
    let session = NetworkSession::bind(Uuid::new_v4(), &Network::default(), None)?;
    let net = session.adapter(noop_wake())?.unwrap();
    let nic = &net.state.nic;

    change(&session, &[rule(a, 22)])?;
    let (mut open, guest) = dial(nic, a)?;
    assert_eq!(guest, 22);

    // A port that is in use changes nothing.
    let conflict = rule(busy.local_addr()?, 80);
    let error = change(&session, &[rule(b, 80), conflict]).unwrap_err();
    assert!(error.to_string().contains(&conflict.to_string()));
    assert!(dial(nic, b).is_err());

    // Swap the guest ports of two forwards while a connection is open. Windows
    // would not let go of the first host port now.
    change(&session, &[rule(a, 22), rule(b, 80)])?;
    change(&session, &[rule(b, 22), rule(a, 80)])?;
    assert_eq!(dial(nic, a)?.1, 80);
    assert_eq!(dial(nic, b)?.1, 22);

    change(&session, &[rule(b, 22)])?;
    assert!(dial(nic, a).is_err());
    open.set_read_timeout(Some(Duration::from_millis(100)))?;
    let error = open.read(&mut [0]).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::TimedOut);

    // A change without a guest counts for the next one.
    drop(net);
    change(&session, &[rule(b, 443)])?;
    let net = session.adapter(noop_wake())?.unwrap();
    let nic = &net.state.nic;
    assert_eq!(dial(nic, b)?.1, 443);
    change(&session, &[])?;
    assert!(dial(nic, b).is_err());
    assert!(lock(&session.live).ports.is_empty());

    // Nothing is bound without a network.
    let off = NetworkSession::bind(Uuid::new_v4(), &Network::offline(), None)?;
    change(&off, &[conflict])
}

#[test]
fn a_forward_opens_for_others_and_closes_again() -> Result<()> {
    let reserved = available()?;
    let here = reserved.local_addr()?;
    let other = available()?;
    let busy: Forward = format!("{}:80", other.local_addr()?.port()).parse()?;
    drop(reserved);
    let everywhere = SocketAddr::from((EVERYWHERE, here.port()));
    let own: Forward = format!("{}:22", here.port()).parse()?;
    let lan = Forward { lan: true, ..own };
    let session = NetworkSession::bind(Uuid::new_v4(), &Network::default(), None)?;
    let net = session.adapter(noop_wake())?.unwrap();
    let nic = &net.state.nic;
    let reaches = |this: bool, others: bool| {
        assert_eq!(dial(nic, here).is_ok(), this);
        assert_eq!(dial(nic, everywhere).is_ok(), others);
    };
    change(&session, &[own])?;
    reaches(true, false);
    change(&session, &[lan])?;
    reaches(false, true);

    // A change that fails, or that nobody commits, leaves it as it was.
    assert!(session.prepare(&[own, busy]).is_err());
    reaches(false, true);
    let prepared = session.prepare(&[own])?;
    reaches(false, false);
    drop(prepared);
    reaches(false, true);

    // Another guest port at the same time.
    let moved: Forward = format!("{}:443", here.port()).parse()?;
    change(&session, &[moved])?;
    assert_eq!(dial(nic, here)?.1, 443);
    assert!(dial(nic, everywhere).is_err());
    assert_eq!(lock(&session.live).ports.len(), 1);
    drop(net);
    change(&session, &[lan])?;
    let net = session.adapter(noop_wake())?.unwrap();
    assert!(dial(&net.state.nic, everywhere).is_ok());
    Ok(())
}

#[test]
fn udp_client_gets_its_answer() -> Result<()> {
    let reserved = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))?;
    let host = reserved.local_addr()?;
    let rule: Forward = format!("{}:53/udp", host.port()).parse()?;
    let network = Network {
        forwards: vec![rule],
        ..Default::default()
    };
    assert!(NetworkSession::bind(Uuid::new_v4(), &network, None).is_err());
    drop(reserved);
    let session = NetworkSession::bind(Uuid::new_v4(), &network, None)?;
    let client = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))?;
    client.connect(host)?;
    client.set_read_timeout(Some(Duration::from_secs(5)))?;
    let port = client.local_addr()?.port();
    let check = |nic: &Nic, guest| -> Result<()> {
        client.send(b"question")?;
        let question = receive(nic)?;
        assert_eq!(
            received(&question[HEADER..]),
            (port, guest, b"question".to_vec())
        );
        let packet = Event::Packet(answer(guest, port, b"answer"));
        nic.tx.send_blocking(packet).unwrap();
        let mut buffer = [0; 16];
        let len = client.recv(&mut buffer)?;
        assert_eq!(&buffer[..len], b"answer");
        Ok(())
    };
    let net = session.adapter(noop_wake())?.unwrap();
    check(&net.state.nic, 53)?;
    // TCP has its own port 53 and its own host ports.
    let tcp: Forward = format!("{}:53", available()?.local_addr()?.port()).parse()?;
    let moved = Forward {
        guest: 54.try_into()?,
        ..rule
    };
    change(&session, &[tcp, moved])?;
    check(&net.state.nic, 54)?;
    drop(net);
    let net = session.adapter(noop_wake())?.unwrap();
    check(&net.state.nic, 54)?;
    change(&session, &[tcp])?;
    UdpSocket::bind(host)?;
    Ok(())
}

const SYN: u8 = 2;
const RST: u8 = 4;
const ACK: u8 = 16;

/// A TCP segment without data from port 22 of the guest.
fn segment(target: ([u8; 4], u16), flags: u8, seq: u32, ack: u32) -> Vec<u8> {
    let mut ip = [0; 20];
    ip[0] = 0x45;
    ip[3] = 40;
    ip[8] = 64;
    ip[9] = 6;
    ip[12..16].copy_from_slice(&[10, 0, 2, 2]);
    ip[16..].copy_from_slice(&target.0);
    let sum = checksum(&[&ip]);
    ip[10..12].copy_from_slice(&sum.to_be_bytes());
    let mut tcp = [0; 20];
    tcp[..2].copy_from_slice(&22u16.to_be_bytes());
    tcp[2..4].copy_from_slice(&target.1.to_be_bytes());
    tcp[4..8].copy_from_slice(&seq.to_be_bytes());
    tcp[8..12].copy_from_slice(&ack.to_be_bytes());
    tcp[12] = 0x50;
    tcp[13] = flags;
    tcp[14] = 0x40;
    let sum = checksum(&[&ip[12..], &[0, 6, 0, 20], &tcp]);
    tcp[16..18].copy_from_slice(&sum.to_be_bytes());
    [
        &[0x52, 0x55, 10, 0, 0, 1, 2, 2, 2, 2, 2, 2, 8, 0],
        &ip[..],
        &tcp,
    ]
    .concat()
}

/// The NAT shows a program on Windows to the guest under an address of the
/// virtual network, and translates it back in the other direction.
#[test]
fn a_forward_does_not_open_windows_to_the_guest() -> Result<()> {
    let forwarded = available()?.local_addr()?;
    let network = Network {
        forwards: vec![format!("{}:22", forwarded.port()).parse()?],
        ..Default::default()
    };
    let session = NetworkSession::bind(Uuid::new_v4(), &network, None)?;
    let net = session.adapter(noop_wake())?.unwrap();
    let nic = &net.state.nic;
    let send = |frame| nic.tx.send_blocking(Event::Packet(frame)).unwrap();

    // The guest accepts a connection from Windows.
    let mut client = TcpStream::connect_timeout(&forwarded, Duration::from_secs(2))?;
    let packet = receive(nic)?;
    let (ip, tcp) = packet[HEADER + 14..].split_at(20);
    let windows: [u8; 4] = ip[12..16].try_into()?;
    assert_eq!(windows[..3], [10, 0, 2]);
    let port = u16::from_be_bytes([tcp[0], tcp[1]]);
    let next = u32::from_be_bytes(tcp[4..8].try_into()?) + 1;
    send(segment((windows, port), SYN | ACK, 100, next));

    // It must not reach other programs there.
    let secret = available()?;
    secret.set_nonblocking(true)?;
    let datagrams = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))?;
    datagrams.set_read_timeout(Some(Duration::from_millis(500)))?;
    send(segment((windows, secret.local_addr()?.port()), SYN, 1, 0));
    let to = (windows.into(), datagrams.local_addr()?.port());
    send(to_address(to, b"hello"));
    let udp = datagrams.recv(&mut [0; 16]).is_ok();
    let tcp = secret.accept().is_ok();
    assert_eq!((tcp, udp), (false, false), "reached 127.0.0.1");

    // The first connection still works, up to its end.
    client.set_read_timeout(Some(Duration::from_secs(5)))?;
    send(segment((windows, port), RST | ACK, 101, next));
    assert_eq!(client.read(&mut [0])?, 0);
    Ok(())
}

#[test]
fn the_guest_only_asks_the_gateway_and_the_world() {
    let udp = |last| to_address(([10, 0, 2, last].into(), 53), b"");
    let icmp = |last| {
        let mut frame = udp(last);
        frame[14 + 9] = 1;
        frame
    };
    for flags in 0..=255 {
        let opens = flags & SYN != 0 && flags & ACK == 0;
        for last in 0..=255 {
            let frame = segment(([10, 0, 2, last], 80), flags, 1, 1);
            assert_eq!(permitted(&frame), last == 1 || !opens, "{last} {flags}");
        }
        for other in [[10, 0, 3, 254], [192, 168, 2, 254], [1, 1, 1, 1]] {
            assert!(permitted(&segment((other, 80), flags, 1, 1)));
        }
    }
    for last in 0..=255 {
        assert_eq!(permitted(&udp(last)), last == 1);
        assert_eq!(permitted(&icmp(last)), last == 1);
    }
    assert!(permitted(&discover([2; 6])));
    // The flags come after the options of the IP header, if there are any.
    let mut options = segment(([10, 0, 2, 254], 80), SYN, 1, 0);
    options[14] = 0x46;
    options.splice(34..34, [1, 1, 1, 0]);
    assert!(!permitted(&options));
    // Nothing gets through because it is too short to tell.
    let whole = segment(([10, 0, 2, 254], 80), ACK, 1, 1);
    assert!(permitted(&whole));
    for len in 14..48 {
        assert!(!permitted(&whole[..len]), "{len}");
    }
}

fn receive(nic: &Nic) -> Result<Vec<u8>> {
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(5) {
        if let Ok(packet) = nic.rx.try_recv() {
            return Ok(packet);
        }
        thread::sleep(Duration::from_millis(2));
    }
    anyhow::bail!("timed out waiting for NAT response")
}

fn discover(mac: [u8; 6]) -> Vec<u8> {
    let mut frame = vec![0; 14 + 20 + 8 + 300];
    frame[..6].fill(255);
    frame[6..12].copy_from_slice(&mac);
    frame[12] = 8;
    let ip = &mut frame[14..34];
    ip[0] = 0x45;
    ip[2..4].copy_from_slice(&328u16.to_be_bytes());
    ip[8] = 64;
    ip[9] = 17;
    ip[16..20].fill(255);
    let sum: u32 = ip
        .as_chunks::<2>()
        .0
        .iter()
        .map(|chunk| u32::from(u16::from_be_bytes(*chunk)))
        .sum();
    let checksum = !((sum >> 16) + (sum & 0xffff)) as u16;
    ip[10..12].copy_from_slice(&checksum.to_be_bytes());
    frame[34..40].copy_from_slice(&[0, 68, 0, 67, 1, 52]);
    let bootp = &mut frame[42..];
    bootp[..8].copy_from_slice(&[1, 1, 6, 0, 1, 2, 3, 4]);
    bootp[28..34].copy_from_slice(&mac);
    bootp[236..244].copy_from_slice(&[99, 130, 83, 99, 53, 1, 1, 255]);
    frame
}

#[test]
fn independent_vm_ids_get_distinct_macs_and_isolated_dhcp() -> Result<()> {
    let source = NetworkSession::bind(Uuid::new_v4(), &Network::default(), None)?;
    let copy = NetworkSession::bind(Uuid::new_v4(), &Network::default(), None)?;
    let source = source.adapter(noop_wake())?.unwrap();
    let copy = copy.adapter(noop_wake())?.unwrap();
    let pair = [&source.state.nic, &copy.state.nic];
    assert_ne!(pair[0].mac, pair[1].mac);
    for nic in pair {
        nic.tx
            .send_blocking(Event::Packet(discover(nic.mac)))
            .unwrap();
    }
    for nic in pair {
        let reply = receive(nic)?;
        let offer = &reply[HEADER + 42..];
        assert_eq!(offer[16..20], [10, 0, 2, 2]);
        assert_eq!(offer[28..34], nic.mac);
    }
    Ok(())
}

/// The NAT and the switch work together.
#[test]
fn a_member_gets_its_address_and_forwards() -> Result<()> {
    let root = tempfile::tempdir()?;
    let lib = Library::at(root.path().join("VMs"))?;
    let forwarded = available()?.local_addr()?;
    let id = Uuid::new_v4();
    std::fs::create_dir(lib.dir(id))?;
    for (mode, router) in [("nat", true), ("private", false)] {
        let vm = serde_json::json!({
            "version": 7, "id": id, "name": "Web", "memory_mib": 2048, "disk_gib": 16,
            "iso": "unused.iso", "installed": true, "network": {
                "mode": mode, "forwards": [{ "host": forwarded.port(), "guest": 22 }],
                "joined": { "name": "lab", "address": "10.0.2.42" },
            },
        });
        std::fs::write(lib.dir(id).join("vm.json"), vm.to_string())?;
        let session = NetworkSession::new(&lib, &lib.get(id)?)?;
        let net = session.adapter(noop_wake())?.unwrap();
        let nic = &net.state.nic;
        let request = Event::Packet(discover(nic.mac));
        nic.tx.send_blocking(request).unwrap();
        let reply = receive(nic)?;
        let offer = &reply[HEADER + 42..];
        assert_eq!(offer[16..20], [10, 0, 2, 42]);
        assert_eq!(offer[28..34], nic.mac);
        let has = |option: &[u8]| offer[240..].windows(option.len()).any(|w| w == option);
        assert!(has(b"\x0f\x08internal\xff"));
        assert!(has(&[6, 4, 10, 0, 2, 1]));
        assert_eq!(has(&[3, 4, 10, 0, 2, 1]), router);

        let _client = TcpStream::connect_timeout(&forwarded, Duration::from_secs(2))?;
        let packet = receive(nic)?;
        assert_eq!(packet[HEADER + 14 + 16..][..4], [10, 0, 2, 42]);
    }
    Ok(())
}

#[test]
fn nat_dhcp_offer_and_ipv6_filter() -> Result<()> {
    let session = NetworkSession::bind(Uuid::new_v4(), &Network::default(), None)?;
    let net = session.adapter(noop_wake())?.unwrap();
    let mut frame = discover(net.state.nic.mac);
    net.state
        .nic
        .tx
        .send_blocking(Event::Packet(frame.clone()))
        .unwrap();
    let response = receive(&net.state.nic)?;
    assert_eq!(&response[10..12], &1u16.to_le_bytes());
    let bootp = &response[HEADER + 42..];
    assert_eq!(&bootp[16..20], &[10, 0, 2, 2]);
    assert!(bootp[240..].windows(3).any(|w| w == [53, 1, 2]));
    for option in [3, 6] {
        assert!(
            bootp[240..]
                .windows(6)
                .any(|w| w == [option, 4, 10, 0, 2, 1])
        );
    }
    frame[12..14].copy_from_slice(&[0x86, 0xdd]);
    assert!(!supported(&frame));
    assert!(!supported(&frame[..12]));
    Ok(())
}

fn descriptor(r: &Ram, base: u64, address: u64, len: u32, flags: u16) -> Result<()> {
    r.put(base, &address.to_le_bytes())?;
    r.put(base + 8, &len.to_le_bytes())?;
    r.put(base + 12, &flags.to_le_bytes())?;
    r.put(base + 14, &1u16.to_le_bytes())
}

#[test]
fn modern_net_msix_arp_round_trip_and_reset() -> Result<()> {
    arp_round_trip(false)
}

#[test]
fn new_nat_answers_after_a_restore() -> Result<()> {
    arp_round_trip(true)
}

fn arp_round_trip(suspend: bool) -> Result<()> {
    let ram = Ram::new(8 << 20)?;
    let sink = TestSink::new();
    let session = NetworkSession::bind(Uuid::new_v4(), &Network::default(), None)?;
    let mac = session.own.unwrap().0;
    let mut dev = session.adapter(noop_wake())?.unwrap();

    assert_eq!(dev.pci(&ram, 0, 4, None, &sink), 0x1041_1af4);
    for (i, b) in mac.iter().enumerate() {
        assert_eq!(dev.io(&ram, DEVICE + i, 1, None, &sink), u32::from(*b));
    }

    // Enable MSI-X with split vectors: rx=1 (APIC 1, vec 0x51), tx=2 (APIC 2, vec 0x52).
    dev.pci(&ram, MSIX_CAP_OFF + 2, 2, Some(0x8000), &sink);
    for vec in 0..=2u64 {
        dev.mmio(
            vec * 16,
            &mut (0xfee0_0000 | (vec << 12)).to_le_bytes(),
            true,
            &sink,
        );
        dev.mmio(
            vec * 16 + 8,
            &mut (0x4050u32 + vec as u32).to_le_bytes(),
            true,
            &sink,
        );
        dev.mmio(vec * 16 + 12, &mut 0u32.to_le_bytes(), true, &sink);
    }

    let f_lo = dev.io(&ram, 4, 4, None, &sink);
    dev.io(&ram, 0, 4, Some(1), &sink);
    let f_hi = dev.io(&ram, 4, 4, None, &sink);
    for (off, w, v) in [
        (20, 1, 3),
        (8, 4, 0),
        (12, 4, f_lo),
        (8, 4, 1),
        (12, 4, f_hi),
        (20, 1, 11),
    ] {
        dev.io(&ram, off, w, Some(v), &sink);
    }
    for index in 0..2u32 {
        let base = 0x10000 + u64::from(index) * 0x4000;
        for (off, w, v) in [
            (22, 2, index),
            (24, 2, 16),
            (26, 2, index + 1),
            (32, 4, base as u32),
            (40, 4, (base + 0x1000) as u32),
            (48, 4, (base + 0x2000) as u32),
            (28, 2, 1),
        ] {
            dev.io(&ram, off, w, Some(v), &sink);
        }
    }
    dev.io(&ram, 20, 1, Some(15), &sink);

    if suspend {
        let saved = dev.save();
        drop(dev);
        dev = session.adapter(noop_wake())?.unwrap();
        dev.restore(reload(saved), &ram)?;
    }

    // Send ARP request on TX queue 1 -> expects MSI-X vector 2.
    let mut arp = vec![0xff; 6];
    arp.extend(mac);
    arp.extend([8, 6, 0, 1, 8, 0, 6, 4, 0, 1]);
    arp.extend(mac);
    arp.extend([10, 0, 2, 2, 0, 0, 0, 0, 0, 0, 10, 0, 2, 1]);
    ram.put(0x6000, &arp)?;
    ram.put(0x5000, &[0u8; HEADER])?;
    let tx_base = 0x14000;
    descriptor(&ram, tx_base, 0x5000, HEADER as u32, 1)?;
    descriptor(&ram, tx_base + 16, 0x6000, arp.len() as u32, 0)?;
    ram.put(tx_base + 0x1004, &0u16.to_le_bytes())?;
    ram.store_index(tx_base + 0x1002, 1)?;
    dev.io(&ram, NOTIFY + 2, 2, Some(1), &sink);
    assert_eq!(
        sink.take(),
        vec![Msi {
            address: 0xfee0_2000,
            data: 0x4052,
        }]
    );

    // Post RX buffer on queue 0 and wait for ARP reply -> expects MSI-X vector 1.
    let rx_base = 0x10000;
    descriptor(&ram, rx_base, 0x7000, HEADER as u32, 3)?;
    descriptor(&ram, rx_base + 16, 0x8000, 2048, 2)?;
    ram.put(rx_base + 0x1004, &0u16.to_le_bytes())?;
    ram.store_index(rx_base + 0x1002, 1)?;
    let start = Instant::now();
    let mut got = Vec::new();
    while got.is_empty() {
        assert!(start.elapsed() < Duration::from_secs(5));
        dev.poll(&ram, &sink);
        got = sink.take();
        if got.is_empty() {
            thread::sleep(Duration::from_millis(1));
        }
    }
    assert_eq!(
        got,
        vec![Msi {
            address: 0xfee0_1000,
            data: 0x4051,
        }]
    );
    let mut expected_hdr = [0u8; HEADER];
    expected_hdr[10..12].copy_from_slice(&1u16.to_le_bytes());
    assert_eq!(ram.read::<HEADER>(0x7000)?, expected_hdr);
    assert_eq!(ram.read::<6>(0x8000)?, mac);
    assert_eq!(ram.read::<2>(0x8014)?, [0, 2]);
    assert_eq!(ram.read::<4>(0x801c)?, [10, 0, 2, 1]);
    assert_eq!(u32::from_le_bytes(ram.read(rx_base + 0x2008)?), 54);

    // Reset clears queue enable and vectors.
    dev.io(&ram, 20, 1, Some(0), &sink);
    assert_eq!(dev.io(&ram, 28, 2, None, &sink), 0);
    assert_eq!(dev.io(&ram, 26, 2, None, &sink), u32::from(NO_VECTOR));
    Ok(())
}

/// Lost packets can stop a TCP connection for good.
#[test]
fn packets_wait_for_a_busy_nat() -> Result<()> {
    let ram = Ram::new(8 << 20)?;
    let sink = TestSink::new();
    let (tx, events) = bounded(2);
    let (_frames, rx) = bounded(2);
    let blocked = Arc::new(AtomicBool::new(false));
    let mut dev = Net::new(Nic {
        mac: [2; 6],
        tx,
        rx,
        blocked: blocked.clone(),
        worker: None,
    });
    let base = 0x10000;
    dev.state.features = VIRTIO_F_VERSION_1;
    dev.state.status = 15;
    dev.state.queues[1] = Ring {
        size: 16,
        desc: base,
        avail: base + 0x1000,
        used: base + 0x2000,
        ..Ring::new(MAX_QUEUE)
    };
    dev.state.queues[1].enable(&ram)?;

    // Five packets, which differ in their last byte.
    for i in 0..5u8 {
        let at = 0x20000 + u64::from(i) * 0x1000;
        let mut frame = segment(([1, 1, 1, 1], 80), 16, 1, 1);
        frame.push(i);
        let packet = packet(&frame);
        // The guest leaves this field empty.
        ram.put(at, &packet)?;
        let slot = base + u64::from(i) * 16;
        ram.put(slot, &at.to_le_bytes())?;
        ram.put(slot + 8, &(packet.len() as u32).to_le_bytes())?;
        ram.put(slot + 12, &0u32.to_le_bytes())?;
        ram.put(
            base + 0x1004 + u64::from(i) * 2,
            &u16::from(i).to_le_bytes(),
        )?;
    }
    ram.store_index(base + 0x1002, 5)?;
    let done = || ram.load_index(base + 0x2002);
    let mut arrived = Vec::new();
    let mut take = |events: &Receiver<Event>| {
        while let Ok(Event::Packet(frame)) = events.try_recv() {
            arrived.extend(frame.last().copied());
        }
        arrived.clone()
    };

    dev.io(&ram, NOTIFY + 2, 2, Some(1), &sink);
    assert_eq!(done()?, 2);
    // The NAT has to wake the device. Without room, nothing changes.
    assert!(blocked.load(SeqCst));
    dev.poll(&ram, &sink);
    assert_eq!(done()?, 2);

    assert_eq!(take(&events), [0, 1]);
    dev.poll(&ram, &sink);
    assert_eq!(done()?, 4);
    assert_eq!(take(&events), [0, 1, 2, 3]);
    dev.poll(&ram, &sink);
    assert_eq!(done()?, 5);
    assert_eq!(take(&events), [0, 1, 2, 3, 4]);
    Ok(())
}
