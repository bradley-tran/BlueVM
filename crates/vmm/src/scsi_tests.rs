use super::*;
use crate::{disc::Command, ioapic::TestSink};
use async_channel::Sender;
use std::{
    sync::mpsc::{self, sync_channel},
    time::{Duration, Instant},
};

const TABLES: u64 = 0x10000;
const HEADERS: u64 = 0x20000;
const DATA: u64 = 0x40000;

/// Keeps commands until the drive loses its disc.
struct Paused;
impl BlockBackend for Paused {
    fn batch_writes(&self) -> bool {
        false
    }
    fn submit(&mut self, _: Batch) -> Result<()> {
        Ok(())
    }
    fn try_recv(&mut self) -> Option<Batch> {
        None
    }
    fn recv(&mut self) -> Result<Batch> {
        anyhow::bail!("paused")
    }
    fn close(self: Box<Self>) -> Result<()> {
        Ok(())
    }
}

/// How a command ended: the kind of response, sense, and its data.
#[derive(Debug, PartialEq)]
struct End(u8, Option<Sense>, Vec<u8>);

fn good(data: &[u8]) -> End {
    End(0, None, data.into())
}
fn failed(sense: Sense) -> End {
    End(0, Some(sense), Vec::new())
}

struct Guest {
    ram: Ram,
    dev: Scsi,
    sink: TestSink,
    commands: Sender<Command>,
    ejected: mpsc::Receiver<u64>,
    sent: [u16; QUEUES],
}

impl Guest {
    fn new(disc: Option<Disc>) -> Result<Self> {
        let (tray, commands, ejected) = disc::test_tray(disc);
        let mut guest = Self {
            ram: Ram::new(48 << 20)?,
            dev: Scsi::new(2, tray, Arc::new(|| ()))?,
            sink: TestSink::new(),
            commands,
            ejected,
            sent: [0; QUEUES],
        };
        guest.start();
        Ok(guest)
    }

    fn write(&mut self, off: usize, width: u8, value: u32) {
        self.dev.io(&self.ram, off, width, Some(value), &self.sink);
    }

    fn start(&mut self) {
        self.sent = [0; QUEUES];
        for (off, width, value) in [(20, 1, 0), (20, 1, 3), (8, 4, 0), (12, 4, 1 << 28)] {
            self.write(off, width, value);
        }
        for (off, width, value) in [(8, 4, 1), (12, 4, 1), (20, 1, 11)] {
            self.write(off, width, value);
        }
        for queue in 0..QUEUES as u32 {
            let at = TABLES as u32 + 0x4000 * queue;
            self.ram.put(at.into(), &[0; 0x4000]).unwrap();
            for (off, width, value) in [
                (22, 2, queue),
                (32, 4, at),
                (40, 4, at + 0x1000),
                (48, 4, at + 0x2000),
                (28, 2, 1),
            ] {
                self.write(off, width, value);
            }
        }
        self.write(20, 1, 15);
    }

    /// Put a request into a queue, with the parts that the drive fills.
    fn queue(&mut self, queue: usize, request: &[u8], parts: &[(u64, u32)]) -> u16 {
        let base = TABLES + 0x4000 * queue as u64;
        let index = self.sent[queue];
        let head = index % 32 * 4;
        let at = HEADERS + 0x400 * u64::from(head) + 0x100;
        self.ram.put(at, request).unwrap();
        let parts = [&[(at, request.len() as u32)], parts].concat();
        for (i, &(address, len)) in parts.iter().enumerate() {
            let desc = base + 16 * (u64::from(head) + i as u64);
            let more = i + 1 < parts.len();
            let flags = u16::from(more) | u16::from(i > 0) << 1;
            self.ram.put(desc, &address.to_le_bytes()).unwrap();
            self.ram.put(desc + 8, &len.to_le_bytes()).unwrap();
            self.ram.put(desc + 12, &flags.to_le_bytes()).unwrap();
            let next = head + i as u16 + 1;
            self.ram.put(desc + 14, &next.to_le_bytes()).unwrap();
        }
        let slot = base + 0x1004 + 2 * u64::from(index % MAX_QUEUE);
        self.ram.put(slot, &head.to_le_bytes()).unwrap();
        self.sent[queue] = index.wrapping_add(1);
        self.ram
            .store_index(base + 0x1002, self.sent[queue])
            .unwrap();
        head
    }

    fn send_to(&mut self, lun: [u8; 4], cdb: &[u8], room: u32) -> u16 {
        let mut request = [0; REQUEST_LEN];
        request[..4].copy_from_slice(&lun);
        request[CDB_AT..][..cdb.len()].copy_from_slice(cdb);
        let head = self.sent[REQUESTS] % 32 * 4;
        let response = HEADERS + 0x400 * u64::from(head);
        let data = DATA + 0x1_0000 * u64::from(head);
        // The data begins in one part and ends in another one.
        let parts = [
            (response, RESPONSE_LEN as u32),
            (data, 5),
            (data + 5, room - 5),
        ];
        self.queue(
            REQUESTS,
            &request,
            if room == 0 { &parts[..1] } else { &parts },
        )
    }

    fn send(&mut self, cdb: &[u8], room: u32) -> u16 {
        self.send_to([1, 0, 0x40, 0], cdb, room.max(5))
    }

    fn completed(&self, queue: usize) -> u16 {
        let base = TABLES + 0x4000 * queue as u64;
        self.ram.load_index(base + 0x2002).unwrap()
    }

    fn kick(&mut self) {
        self.write(NOTIFY + 4, 2, REQUESTS as u32);
        let end = Instant::now() + Duration::from_secs(10);
        while self.completed(REQUESTS) != self.sent[REQUESTS] {
            assert!(Instant::now() < end, "commands did not complete");
            self.dev.poll(&self.ram, &self.sink);
        }
    }

    fn end(&self, head: u16, room: u32) -> End {
        let at = HEADERS + 0x400 * u64::from(head);
        let r: [u8; RESPONSE_LEN] = self.ram.read(at).unwrap();
        let rest = u32::from_le_bytes(r[4..8].try_into().unwrap());
        let sense = (r[10] == CHECK_CONDITION).then_some(Sense(r[14], r[24], r[25]));
        let mut data = vec![0; (room.max(5) - rest) as usize];
        let from = DATA + 0x1_0000 * u64::from(head);
        self.ram.get_aligned(from, &mut data).unwrap();
        End(r[11], sense, data)
    }

    fn run(&mut self, cdb: &[u8], room: u32) -> End {
        let head = self.send(cdb, room);
        self.kick();
        self.end(head, room)
    }

    fn insert(&mut self, disc: Disc) -> Result<()> {
        let (reply, answer) = sync_channel(1);
        self.commands.try_send(Command::Insert(disc, reply))?;
        self.dev.poll(&self.ram, &self.sink);
        answer.recv()?
    }

    fn eject(&mut self, force: bool) -> Result<bool> {
        let (reply, answer) = sync_channel(1);
        self.commands.try_send(Command::Eject {
            force,
            request: true,
            reply,
        })?;
        self.dev.poll(&self.ram, &self.sink);
        Ok(answer.recv()?)
    }

    fn news(&mut self) -> (u8, u8) {
        let End(0, None, data) = self.run(&NEWS, 8) else {
            panic!("no news")
        };
        (data[4], data[5])
    }
}

const READY: [u8; 6] = [0; 6];
const NEWS: [u8; 10] = [0x4a, 1, 0, 0, 0x10, 0, 0, 0, 8, 0];
const LOCK: [u8; 6] = [0x1e, 0, 0, 0, 1, 0];
const UNLOCK: [u8; 6] = [0x1e, 0, 0, 0, 0, 0];
const EJECT: [u8; 6] = [0x1b, 0, 0, 0, 2, 0];
const NEW_DISC: Sense = Sense(6, 0x28, 0);

fn read(sector: u8, count: u8) -> [u8; 10] {
    [0x28, 0, 0, 0, 0, sector, 0, 0, count, 0]
}

#[test]
fn an_empty_drive_explains_itself() -> Result<()> {
    let mut guest = Guest::new(None)?;
    assert_eq!(
        guest.dev.pci(&guest.ram, 0, 4, None, &guest.sink),
        0x1048_1af4
    );
    assert_eq!(guest.run(&READY, 0), failed(NO_DISC));
    assert_eq!(guest.run(&read(0, 1), 2048), failed(NO_DISC));
    let End(0, None, inquiry) = guest.run(&[0x12, 0, 0, 0, 36, 0], 36) else {
        panic!("no inquiry")
    };
    assert_eq!(inquiry[..8], [5, 0x80, 5, 2, 31, 0, 0, 0]);
    assert_eq!(&inquiry[8..16], b"BlueVM  ");
    let units = guest.run(&[0xa0, 0, 0, 0, 0, 0, 0, 0, 16, 0, 0, 0], 16);
    assert_eq!(units.2[..8], [0, 0, 0, 8, 0, 0, 0, 0]);
    // Nothing else is on this bus.
    for lun in [[1, 1, 0x40, 0], [1, 0, 0x40, 1], [1, 0, 0x41, 0]] {
        let head = guest.send_to(lun, &READY, 5);
        guest.kick();
        assert_eq!(guest.end(head, 5).0, RESPONSE_BAD_TARGET);
    }
    Ok(())
}

#[test]
fn discs_change_while_the_guest_runs() -> Result<()> {
    let mut guest = Guest::new(None)?;
    guest.insert(Disc::test(7, 64))?;
    assert!(guest.insert(Disc::test(8, 64)).is_err());
    assert_eq!(guest.news(), (2, 2));
    assert_eq!(guest.run(&READY, 0), failed(NEW_DISC));
    assert_eq!(guest.run(&READY, 0), good(&[]));
    let sectors = |number: u8| [[number ^ 5; 2048], [number ^ 6; 2048]].concat();
    assert_eq!(guest.run(&read(5, 2), 4096), good(&sectors(7)));
    assert_eq!(guest.run(&read(63, 2), 4096), failed(Sense(5, 0x21, 0)));

    // The guest uses it, so it only gets a request.
    guest.run(&LOCK, 0);
    assert!(!guest.eject(false)?);
    assert_eq!(guest.news(), (1, 2));
    guest.run(&UNLOCK, 0);
    assert!(guest.eject(false)?);
    assert_eq!(guest.news(), (3, 0));
    assert_eq!(guest.run(&READY, 0), failed(NO_DISC));

    guest.insert(Disc::test(9, 64))?;
    assert_eq!(guest.run(&read(5, 2), 4096), failed(NEW_DISC));
    assert_eq!(guest.run(&read(5, 2), 4096), good(&sectors(9)));
    // Nobody hears about discs that the host takes out.
    assert!(guest.ejected.try_recv().is_err());
    assert_eq!(guest.run(&EJECT, 0), good(&[]));
    assert_eq!(guest.ejected.try_recv(), Ok(9));
    assert_eq!(guest.run(&READY, 0), failed(NO_DISC));
    Ok(())
}

#[test]
fn many_commands_wait_for_their_turn() -> Result<()> {
    let mut guest = Guest::new(Some(Disc::test(1, 64)))?;
    for _ in 0..5 {
        let heads: Vec<_> = (0..32).map(|i| guest.send(&read(i, 1), 2048)).collect();
        guest.kick();
        for (sector, head) in (0..).zip(heads) {
            assert_eq!(guest.end(head, 2048), good(&[sector ^ 1; 2048]));
        }
    }
    assert!(guest.dev.idle());
    Ok(())
}

#[test]
fn commands_end_without_their_data() -> Result<()> {
    let mut guest = Guest::new(Some(Disc::test(1, 64)))?;
    let wait = |guest: &mut Guest| {
        guest.dev.state.backend = Some(Box::new(Paused));
        let heads: Vec<_> = (0..3).map(|i| guest.send(&read(i, 1), 2048)).collect();
        guest.write(NOTIFY + 4, 2, REQUESTS as u32);
        assert!(!guest.dev.idle());
        heads
    };
    // The guest lost its patience.
    let heads = wait(&mut guest);
    let answer = HEADERS - 0x100;
    guest.queue(CONTROL, &[0; 24], &[(answer, 1)]);
    guest.write(NOTIFY, 2, CONTROL as u32);
    assert_eq!(guest.ram.read(answer)?, [FUNCTION_SUCCEEDED]);
    for head in heads {
        assert_eq!(guest.end(head, 2048), End(RESPONSE_ABORTED, None, vec![]));
    }
    // The host takes the disc out by force.
    let heads = wait(&mut guest);
    guest.run_locked_eject()?;
    for head in heads {
        assert_eq!(guest.end(head, 2048), failed(NO_DISC));
    }
    assert!(guest.dev.idle());
    guest.insert(Disc::test(2, 64))?;
    guest.run(&READY, 0);
    assert_eq!(guest.run(&read(0, 1), 2048), good(&[2; 2048]));

    // The guest restarts its driver.
    wait(&mut guest);
    guest.start();
    guest.dev.state.in_flight = 0;
    assert_eq!(guest.run(&NEWS, 8).1, None);
    Ok(())
}

impl Guest {
    fn run_locked_eject(&mut self) -> Result<()> {
        self.dev.state.tray.locked = true;
        assert!(!self.eject(false)?);
        assert!(self.eject(true)?);
        Ok(())
    }
}

#[test]
fn a_resumed_guest_notices_another_disc() -> Result<()> {
    for (disc, event, first) in [
        (Some(Disc::test(1, 64)), (0, 2), good(&[])),
        (Some(Disc::test(2, 64)), (2, 2), failed(NEW_DISC)),
        (None, (3, 0), failed(NO_DISC)),
    ] {
        let mut guest = Guest::new(Some(Disc::test(1, 64)))?;
        guest.run(&LOCK, 0);
        let saved = serde_json::to_vec(&guest.dev.save())?;
        let (tray, commands, ejected) = disc::test_tray(disc);
        guest.dev = Scsi::new(2, tray, Arc::new(|| ()))?;
        guest
            .dev
            .restore(serde_json::from_slice(&saved)?, &guest.ram)?;
        (guest.commands, guest.ejected) = (commands, ejected);
        assert_eq!(guest.dev.state.tray.locked, event == (0, 2));
        assert_eq!(guest.news(), event);
        assert_eq!(guest.run(&READY, 0), first);
    }
    Ok(())
}

#[test]
fn bad_requests_stop_the_queue() -> Result<()> {
    for (request, room) in [(REQUEST_LEN, 107), (REQUEST_LEN - 1, 200), (8, 0)] {
        let mut guest = Guest::new(Some(Disc::test(1, 64)))?;
        guest.queue(REQUESTS, &vec![1; request], &[(HEADERS, room)]);
        guest.write(NOTIFY + 4, 2, REQUESTS as u32);
        assert_ne!(guest.dev.state.status & NEEDS_RESET, 0, "{request} {room}");
        guest.start();
        assert_eq!(guest.run(&READY, 0), good(&[]));
    }
    // More data than there is room for.
    let mut guest = Guest::new(Some(Disc::test(1, 64)))?;
    guest.send(&read(0, 2), 2048);
    guest.write(NOTIFY + 4, 2, REQUESTS as u32);
    assert_ne!(guest.dev.state.status & NEEDS_RESET, 0);
    Ok(())
}

#[test]
fn advertises_non_zero_bounds_and_rejects_other_targets() -> Result<()> {
    let mut guest = Guest::new(Some(Disc::test(1, 64)))?;
    let cfg = Transport::device_config();
    assert_eq!(u16::from_le_bytes([cfg[28], cfg[29]]), 0);
    assert_eq!(u16::from_le_bytes([cfg[30], cfg[31]]), 1);
    assert_eq!(u32::from_le_bytes(cfg[32..36].try_into()?), 1);

    for bad_lun in [[1, 1, 0x40, 0], [1, 0, 0x40, 1]] {
        let head = guest.send_to(bad_lun, &READY, 5);
        guest.kick();
        assert_eq!(guest.end(head, 5).0, RESPONSE_BAD_TARGET);
    }
    Ok(())
}
