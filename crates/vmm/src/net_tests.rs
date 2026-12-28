use super::*;
use crate::{pci::Pci, queue::PAGE};
use std::{
    net::TcpListener,
    time::{Duration, Instant},
};

fn available() -> Result<TcpListener> {
    Ok(TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?)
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
    };
    assert!(NetworkSession::bind(id, &config)?.adapter()?.is_none());
    drop(reserved);
    config.mode = NetworkMode::Nat;
    let error = NetworkSession::bind(id, &config)
        .err()
        .expect("port in use");
    assert!(error.to_string().contains(&conflict.to_string()));
    config.forwards.pop();
    let session = NetworkSession::bind(id, &config)?;
    let (rule, socket) = &session.ports[0];
    assert_eq!(socket.local_addr()?.as_socket(), Some(host));
    let mac = session.mac.unwrap();
    assert_eq!(mac[0] & 3, 2);
    for _ in 0..2 {
        let nic = session.adapter()?.unwrap();
        assert_eq!(mac, nic.mac);
        let stream = std::net::TcpStream::connect_timeout(&host, Duration::from_secs(2))?;
        let syn = receive(&nic)?;
        let tcp = HEADER + 14 + 20;
        assert_eq!(&syn[tcp + 2..tcp + 4], &rule.guest.get().to_be_bytes());
        assert_eq!(syn[tcp + 13] & 2, 2);
        drop(stream);
        drop(nic);
        assert!(NetworkSession::bind(id, &config).is_err());
    }
    drop(session);
    Ok(())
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
fn nat_dhcp_offer_and_ipv6_filter() -> Result<()> {
    let session = NetworkSession::bind(Uuid::new_v4(), &Network::default())?;
    let nic = session.adapter()?.unwrap();
    let mut frame = discover(nic.mac);
    nic.tx.send_blocking(Event::Packet(frame.clone())).unwrap();
    let response = receive(&nic)?;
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

fn post(r: &Ram, base: u64, count: u16) -> Result<()> {
    r.put(base + 16 * u64::from(Q) + 2, &count.to_le_bytes())
}

fn pci_id(bus: &mut Pci, ram: &Ram, slot: u32) -> Result<u32> {
    bus.access(ram, 0xcf8, 4, Some(0x8000_0000 | (slot << 11)))?;
    Ok(bus.access(ram, 0xcfc, 4, None)?.0)
}

#[test]
fn pci_slots_and_arp_round_trip() -> Result<()> {
    let ram = Ram::new(8 << 20)?;
    let file = tempfile::tempfile()?;
    let mut offline = Pci::new(
        bluevm_core::Disk::raw(file.try_clone()?)?,
        None,
        None,
        None,
        None,
        None,
        None,
    )?;
    assert_eq!(pci_id(&mut offline, &ram, 1)?, 0x10011af4);
    assert_eq!(pci_id(&mut offline, &ram, 3)?, u32::MAX);
    assert_eq!(pci_id(&mut offline, &ram, 5)?, u32::MAX);
    assert_eq!(pci_id(&mut offline, &ram, 6)?, u32::MAX);
    assert_eq!(pci_id(&mut offline, &ram, 7)?, u32::MAX);
    assert_eq!(pci_id(&mut offline, &ram, 8)?, u32::MAX);
    let session = NetworkSession::bind(Uuid::new_v4(), &Network::default())?;
    let mac = session.mac.unwrap();
    let mut bus = Pci::new(
        bluevm_core::Disk::raw(file)?,
        None,
        session.adapter()?,
        None,
        None,
        None,
        None,
    )?;
    assert_eq!(pci_id(&mut bus, &ram, 2)?, u32::MAX);
    assert_eq!(pci_id(&mut bus, &ram, 3)?, 0x10001af4);
    assert_eq!(bus.access(&ram, 0x1200, 4, None)?.0, 1 << 5);
    for (i, b) in mac.iter().enumerate() {
        assert_eq!(
            bus.access(&ram, 0x1214 + i as u16, 1, None)?.0,
            u32::from(*b)
        );
    }
    for index in 0..2 {
        bus.access(&ram, 0x120e, 2, Some(index))?;
        assert_eq!(bus.access(&ram, 0x120c, 2, None)?.0, u32::from(Q));
        bus.access(&ram, 0x1208, 4, Some(1 + 2 * index))?;
    }
    bus.access(&ram, 0x1212, 1, Some(7))?;

    let mut arp = vec![0xff; 6];
    arp.extend(mac);
    arp.extend([8, 6, 0, 1, 8, 0, 6, 4, 0, 1]);
    arp.extend(mac);
    arp.extend([10, 0, 2, 2, 0, 0, 0, 0, 0, 0, 10, 0, 2, 1]);
    ram.put(0x6000, &arp)?;
    descriptor(&ram, 3 * PAGE, 0x5000, HEADER as u32, 1)?;
    descriptor(&ram, 3 * PAGE + 16, 0x6000, arp.len() as u32, 0)?;
    post(&ram, 3 * PAGE, 1)?;
    assert_eq!(bus.access(&ram, 0x1210, 2, Some(1))?.1, Some(5));
    assert_eq!(bus.access(&ram, 0x1213, 1, None)?.0, 1);
    assert_eq!(bus.access(&ram, 0x1213, 1, None)?.0, 0);
    assert_eq!(ram.read::<2>(4 * PAGE + 2)?, 1u16.to_le_bytes());

    // The reply must wait for posted buffers and then raise an IRQ even if
    // there are no more device writes from the guest.
    assert_eq!(bus.poll_network(&ram)?, None);
    descriptor(&ram, PAGE, 0x7000, HEADER as u32, 3)?;
    descriptor(&ram, PAGE + 16, 0x8000, 2048, 2)?;
    post(&ram, PAGE, 1)?;
    let start = Instant::now();
    while bus.poll_network(&ram)? != Some(5) {
        assert!(start.elapsed() < Duration::from_secs(5));
        thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(ram.read::<HEADER>(0x7000)?, [0; HEADER]);
    assert_eq!(ram.read::<6>(0x8000)?, mac);
    assert_eq!(ram.read::<2>(0x8014)?, [0, 2]);
    assert_eq!(ram.read::<4>(0x801c)?, [10, 0, 2, 1]);
    assert_eq!(u32::from_le_bytes(ram.read(2 * PAGE + 8)?), 52);
    assert_eq!(bus.access(&ram, 0x1213, 1, None)?.0, 1);

    // A bogus DMA address disables only the offending queue.
    descriptor(&ram, 3 * PAGE, u64::MAX, 42, 0)?;
    post(&ram, 3 * PAGE, 2)?;
    bus.access(&ram, 0x1210, 2, Some(1))?;
    assert_ne!(bus.access(&ram, 0x1212, 1, None)?.0 & 64, 0);
    bus.access(&ram, 0x1212, 1, Some(0))?;
    for index in 0..2 {
        bus.access(&ram, 0x120e, 2, Some(index))?;
        assert_eq!(bus.access(&ram, 0x1208, 4, None)?.0, 0);
    }
    assert_eq!(bus.access(&ram, 0x1213, 1, None)?.0, 0);
    assert_eq!(pci_id(&mut bus, &ram, 1)?, 0x10011af4);
    Ok(())
}
