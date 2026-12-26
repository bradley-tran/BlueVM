use super::*;
use crate::{net::HEADER, udp::checksum};
use anyhow::{Context, Result};
use async_channel::{Receiver, bounded};
use bluevm_core::{Edit, Join, Library, NetworkMode, Uuid};
use std::{
    fs,
    time::{Duration, Instant},
};

type Station = (Mac, Ipv4Addr);

const WEB: Station = ([2, 1, 1, 1, 1, 1], Ipv4Addr::new(10, 0, 2, 10));
const DB: Station = ([2, 2, 2, 2, 2, 2], Ipv4Addr::new(10, 0, 2, 11));
const ROUTER: Station = ([0x52, 0x55, 10, 0, 0, 1], GATEWAY);
const ALL: Station = ([255; 6], Ipv4Addr::BROADCAST);

fn udp(from: Station, to: Station, port: u16, payload: &[u8]) -> Vec<u8> {
    let datagram = Datagram {
        source: (from.1, 1000),
        target: (to.1, port),
        payload,
    };
    datagram.frame(from.0, to.0)
}

/// The beginning of a TCP packet, which is all that the switch looks at.
fn tcp(from: Station, to: Station) -> Vec<u8> {
    let mut frame = udp(from, to, 80, &[0; 20]);
    frame[ETHERNET + 9] = 6;
    frame
}

fn arp_request(from: Station, target: Ipv4Addr) -> Vec<u8> {
    [
        &[255; 6][..],
        &from.0,
        &[8, 6, 0, 1, 8, 0, 6, 4, 0, 1],
        &from.0,
        &from.1.octets(),
        &[0; 6],
        &target.octets(),
    ]
    .concat()
}

#[test]
fn a_vm_cannot_pretend_to_be_another() {
    let ok = |frame: &[u8]| accepted(frame, WEB, DB);
    let good = udp(WEB, DB, 80, b"data");
    assert!(ok(&good));
    assert!(ok(&tcp(WEB, DB)));
    let other = ([2, 3, 3, 3, 3, 3], Ipv4Addr::new(10, 0, 2, 12));
    let everyone = |last: [u8; 4]| (ALL.0, last.into());
    let multicast = ([1, 0, 0x5e, 0, 0, 251], [224, 0, 0, 251].into());
    for to in [
        everyone([255; 4]),
        everyone([10, 0, 2, 255]),
        multicast,
        (DB.0, Ipv4Addr::BROADCAST),
    ] {
        assert!(ok(&udp(WEB, to, 5353, b"")), "{to:?}");
    }
    for (from, to) in [
        ((other.0, WEB.1), DB),
        ((WEB.0, other.1), DB),
        ((WEB.0, GATEWAY), DB),
        ((WEB.0, Ipv4Addr::UNSPECIFIED), DB),
        // It cannot use this VM as its router either.
        (WEB, (DB.0, GATEWAY)),
        (WEB, (DB.0, [1, 1, 1, 1].into())),
        (WEB, (other.0, DB.1)),
        (WEB, everyone([10, 0, 3, 255])),
    ] {
        assert!(!ok(&udp(from, to, 80, b"")), "{from:?} {to:?}");
    }
    // Only the NAT gives out addresses.
    for port in [67, 68] {
        for to in [DB, ALL] {
            assert!(!ok(&udp(WEB, to, port, b"")));
        }
    }
    let mut fragment = udp(WEB, DB, 68, b"");
    fragment[ETHERNET + 6] = 0x20;
    assert!(!ok(&fragment));
    // A later one has no ports.
    fragment[ETHERNET + 7] = 1;
    assert!(ok(&fragment));
    // Neither ARP nor IPv6 comes from another VM.
    for kind in [6, 0x86] {
        let mut frame = good.clone();
        frame[13] = kind;
        assert!(!ok(&frame));
    }
    for len in 0..ETHERNET + IP {
        assert!(!ok(&good[..len]), "{len}");
    }
}

/// A question for the type A.
fn query(name: &str) -> Vec<u8> {
    let mut bytes = vec![7, 9, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0];
    for label in name.split('.').filter(|l| !l.is_empty()) {
        bytes.push(label.len() as u8);
        bytes.extend(label.as_bytes());
    }
    bytes.extend([0, 0, 1, 0, 1]);
    bytes
}

fn ask(payload: &[u8]) -> Option<Question> {
    Question::parse(&udp(WEB, ROUTER, 53, payload))
}

#[test]
fn members_have_names() {
    let member = |host: &str, address| Member {
        id: Uuid::new_v4(),
        name: String::new(),
        host: host.into(),
        address,
    };
    let members = [member("web", WEB.1), member("db-1", DB.1)];
    let answer = |payload: &[u8]| {
        let question = ask(payload).unwrap();
        assert!(question.is_ours());
        let answer = question.answer(&members);
        assert_eq!(
            (answer.source, answer.target),
            ((GATEWAY, 53), (WEB.1, 1000))
        );
        let bytes = answer.payload;
        // It repeats the ID, the wish for recursion and the question.
        assert_eq!(bytes[..3], [7, 9, 0x85]);
        assert_eq!(bytes[12..payload.len()], payload[12..]);
        let found = bytes[payload.len()..].to_vec();
        assert_eq!(
            bytes[4..12],
            [0, 1, 0, u8::from(!found.is_empty()), 0, 0, 0, 0]
        );
        (bytes[3] & 15, found)
    };
    let found = |address: [u8; 4]| {
        let record = [&[0xc0, 12, 0, 1, 0, 1, 0, 0, 0, 5, 0, 4][..], &address];
        (0, record.concat())
    };
    assert_eq!(answer(&query("web.internal")), found([10, 0, 2, 10]));
    assert_eq!(answer(&query("DB-1.Internal")), found([10, 0, 2, 11]));
    for unknown in ["db.internal", "www.web.internal"] {
        assert_eq!(answer(&query(unknown)), (3, vec![]), "{unknown}");
    }
    // There are no IPv6 addresses, but the name exists.
    let mut ipv6 = query("web.internal");
    let at = ipv6.len() - 3;
    ipv6[at] = 28;
    assert_eq!(answer(&ipv6), (0, vec![]));
    assert_eq!(answer(&query("internal")), (0, vec![]));

    for other in ["example.com", "web", "webinternal", "internal.example", ""] {
        assert!(!ask(&query(other)).unwrap().is_ours(), "{other}");
    }
    let good = query("web.internal");
    for len in 0..good.len() {
        assert!(ask(&good[..len]).is_none(), "{len}");
    }
    // An answer, a pointer in the name, and two questions.
    for (at, value) in [(2, 0x81), (12, 0xc0), (5, 2)] {
        let mut bad = good.clone();
        bad[at] = value;
        assert!(ask(&bad).is_none(), "{at}");
    }
    assert!(Question::parse(&udp(WEB, ROUTER, 54, &good)).is_none());
    assert!(Question::parse(&udp(WEB, DB, 53, &good)).is_none());
}

#[test]
fn guests_learn_the_domain_with_their_address() {
    let offer = |options: &[u8], address: [u8; 4]| {
        let mut payload = vec![0; 240];
        payload[16..20].copy_from_slice(&address);
        payload.extend(options);
        payload.resize(300, 0);
        let datagram = Datagram {
            source: (GATEWAY, 67),
            target: (WEB.1, 68),
            payload: &payload,
        };
        datagram.frame(ROUTER.0, WEB.0)
    };
    let kind = [53, 1, 5];
    let router = [3, 4, 10, 0, 2, 1];
    let dns = [6, 4, 10, 0, 2, 1];
    let domain = [&[15, 8][..], b"internal", &[255]].concat();
    let options = [&kind[..], &router, &[0], &dns, &[255]].concat();
    let own = WEB.1.octets();
    for (private, router) in [(false, &router[..]), (true, &[])] {
        let frame = lease(&offer(&options, own), private).unwrap();
        assert_eq!(frame[..12], [WEB.0, ROUTER.0].concat());
        assert_eq!(checksum(&[&frame[ETHERNET..ETHERNET + IP]]), 0);
        let payload = Datagram::parse(&frame).unwrap().payload;
        let expected = [&kind[..], router, &dns, &domain].concat();
        assert_eq!(payload.len(), 300);
        assert_eq!(payload[240..][..expected.len()], expected);
    }
    // A refusal, damaged options, and other packets stay as they are.
    assert!(lease(&offer(&options, [0; 4]), false).is_none());
    assert!(lease(&offer(&[53, 200], own), false).is_none());
    assert!(lease(&udp(ROUTER, WEB, 68, &[1; 300]), false).is_none());
}

/// A guest that runs without a NAT.
struct Guest {
    switch: Switch,
    frames: Receiver<Vec<u8>>,
}

impl Guest {
    fn own(&self) -> Station {
        self.switch.own
    }

    fn receive(&self) -> Result<Vec<u8>> {
        let started = Instant::now();
        while started.elapsed() < Duration::from_secs(5) {
            if let Ok(packet) = self.frames.try_recv() {
                return Ok(packet[HEADER..].to_vec());
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        anyhow::bail!("timed out")
    }

    fn resolve(&self, name: &str) -> Result<(u8, Vec<u8>)> {
        let next = self.switch.send(&udp(self.own(), ROUTER, 53, &query(name)));
        anyhow::ensure!(next == Next::Done, "the NAT has to answer");
        let frame = self.receive()?;
        assert_eq!(frame[..12], [self.own().0, ROUTER.0].concat());
        let answer = Datagram::parse(&frame).context("no answer")?.payload;
        Ok((answer[3] & 15, answer[answer.len() - 4..].to_vec()))
    }
}

fn add(lib: &Library, name: &str, mode: NetworkMode, network: &str) -> Result<Uuid> {
    let id = Uuid::new_v4();
    fs::create_dir(lib.dir(id))?;
    fs::write(lib.dir(id).join("disk.raw"), [])?;
    let vm = serde_json::json!({
        "version": 1, "id": id, "name": name, "memory_mib": 2048, "disk_gib": 16,
        "iso": "unused.iso", "installed": true,
    });
    fs::write(lib.dir(id).join("vm.json"), vm.to_string())?;
    let edit = Edit::Network {
        mode,
        forwards: None,
        joined: Join::Network(network.into()),
    };
    lib.apply(id, edit)?;
    Ok(id)
}

fn start(lib: &Library, id: Uuid) -> Result<Guest> {
    let vm = lib.get(id)?;
    let links = Arc::new(Links::open(lib, &vm)?.context("no network")?);
    let (tx, frames) = bounded(256);
    let output = Output {
        frames: tx,
        wake: Arc::new(|| ()),
    };
    let address = vm.network.joined.and_then(|j| j.address);
    let own = (mac(id), address.context("no address")?);
    let private = vm.network.mode == NetworkMode::Private;
    Ok(Guest {
        switch: Switch::new(links, own, private, output),
        frames,
    })
}

#[test]
fn guests_reach_each_other_but_a_private_one_nothing_else() -> Result<()> {
    let root = tempfile::tempdir()?;
    let lib = Library::at(root.path().join("VMs"))?;
    let (nat, private) = (NetworkMode::Nat, NetworkMode::Private);
    let ids = [
        add(&lib, "Web", nat, "lab")?,
        add(&lib, "Db", private, "lab")?,
        add(&lib, "Off", nat, "lab")?,
        add(&lib, "Other", nat, "other")?,
    ];
    let [web, db, other] = [ids[0], ids[1], ids[3]].map(|id| start(&lib, id).unwrap());
    let started = Instant::now();
    while !(web.switch.links.reaches(ids[1]) && db.switch.links.reaches(ids[0])) {
        assert!(started.elapsed() < Duration::from_secs(5));
        std::thread::sleep(Duration::from_millis(5));
    }
    let done = |guest: &Guest, frame: &[u8]| assert_eq!(guest.switch.send(frame), Next::Done);

    for (from, to) in [(&web, &db), (&db, &web)] {
        // Find the other VM, and talk to it.
        done(from, &arp_request(from.own(), to.own().1));
        let reply = from.receive()?;
        assert_eq!(reply[..12], [from.own().0, to.own().0].concat());
        assert_eq!(reply[20..22], [0, 2]);
        let sender = [&to.own().0[..], &to.own().1.octets()].concat();
        assert_eq!(reply[22..32], sender);
        assert_eq!(reply[32..38], from.own().0);
        for frame in [
            udp(from.own(), to.own(), 7, b"hi"),
            tcp(from.own(), to.own()),
        ] {
            done(from, &frame);
            assert_eq!(to.receive()?, frame);
        }
        // Forged frames do not arrive, but the next one does.
        done(from, &udp((from.own().0, GATEWAY), to.own(), 7, b""));
        done(
            from,
            &udp(from.own(), (to.own().0, [1, 1, 1, 1].into()), 7, b""),
        );
        let last = udp(from.own(), to.own(), 7, b"last");
        done(from, &last);
        assert_eq!(to.receive()?, last);

        assert_eq!(from.resolve("web.internal")?, (0, vec![10, 0, 2, 10]));
        assert_eq!(from.resolve("off.internal")?, (0, vec![10, 0, 2, 12]));
        assert_eq!(from.resolve("other.internal")?.0, 3);
        // Nobody answers for a stopped VM, a free address, or this VM.
        for target in [12, 13, from.own().1.octets()[3]] {
            done(from, &arp_request(from.own(), [10, 0, 2, target].into()));
        }
        for target in [1, 254] {
            let request = arp_request(from.own(), [10, 0, 2, target].into());
            assert_eq!(from.switch.send(&request), Next::Nat);
        }
        // Everyone gets a broadcast, but no request for an address.
        let hello = udp(from.own(), ALL, 5000, b"hello");
        let next = from.switch.send(&hello);
        assert_eq!(next == Next::Nat, !from.switch.private);
        assert_eq!(to.receive()?, hello);
        let request = udp((from.own().0, Ipv4Addr::UNSPECIFIED), ALL, 67, b"");
        assert_eq!(from.switch.send(&request), Next::Nat);
        let renewal = udp(from.own(), ROUTER, 67, b"");
        assert_eq!(from.switch.send(&renewal), Next::Nat);
    }

    // The rest is only for the NAT, and none of it for a private VM.
    let far = |address: [u8; 4]| (ROUTER.0, address.into());
    let windows = far([10, 0, 2, 254]);
    for (to, port) in [
        (ROUTER, 80),
        (ROUTER, 5353),
        (far([1, 1, 1, 1]), 53),
        (far([1, 1, 1, 1]), 67),
        (far([192, 168, 1, 1]), 443),
        (far([255; 4]), 7),
        (windows, 53),
    ] {
        assert_eq!(web.switch.send(&udp(web.own(), to, port, b"")), Next::Nat);
        done(&db, &udp(db.own(), to, port, b""));
    }
    for to in [ROUTER, far([1, 1, 1, 1]), far([10, 0, 3, 254])] {
        assert_eq!(web.switch.send(&tcp(web.own(), to)), Next::Nat);
        done(&db, &tcp(db.own(), to));
    }
    let question = udp(web.own(), ROUTER, 53, &query("example.com"));
    assert_eq!(web.switch.send(&question), Next::Nat);
    assert_eq!(db.resolve("example.com")?.0, 3);
    // Except for answers to a forward.
    for guest in [&web, &db] {
        assert_eq!(guest.switch.send(&tcp(guest.own(), windows)), Next::Nat);
        for len in 0..ETHERNET + IP {
            done(guest, &tcp(guest.own(), windows)[..len]);
        }
    }
    std::thread::sleep(Duration::from_millis(100));
    for guest in [&web, &db, &other] {
        assert!(guest.frames.is_empty());
    }
    Ok(())
}
