use super::*;
use crate::{function::MSI, ioapic::TestSink, state::reload, storage::SyncBackend};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};

const LIST: u64 = 0x1_0000;
const RECEIVED: u64 = 0x1_1000;
const TABLES: u64 = 0x2_0000;
const DATA: u64 = 0x10_0000;
const DISK_SECTORS: u64 = 4096;
const WINDOW_AT: u32 = 0xc000_0000;

fn sync(disk: Disk, ro: bool) -> Box<dyn BlockBackend> {
    Box::new(SyncBackend {
        disk,
        ro,
        done: VecDeque::new(),
    })
}
fn file(data: &[u8]) -> Result<File> {
    use std::io::Write;
    let mut file = tempfile::tempfile()?;
    file.write_all(data)?;
    Ok(file)
}
/// Every byte tells its sector.
fn pattern(sectors: u64, size: usize) -> Vec<u8> {
    (0..sectors as usize * size)
        .map(|i| (i / size) as u8 ^ (i % size) as u8)
        .collect()
}

struct Guest {
    ram: Ram,
    dev: Ahci,
    sink: TestSink,
}

impl Guest {
    fn new(patches: Vec<Patch>) -> Result<Self> {
        let disk = Disk::raw(file(&pattern(DISK_SECTORS, 512))?)?;
        let disc = Disk::raw(file(&pattern(64, 2048))?)?;
        Self::with(vec![
            Port::new(None, DISK_SECTORS, Some(sync(disk, false))),
            Port::new(Some(patches), 64, Some(sync(disc, true))),
        ])
    }

    /// Set up both ports as a driver does.
    fn with(ports: Vec<Port>) -> Result<Self> {
        let mut dev = Ahci::with_ports(1, ports);
        dev.config(0x24, 4, Some(WINDOW_AT));
        dev.config(4, 2, Some(0b110));
        let mut guest = Self {
            ram: Ram::new(48 << 20)?,
            dev,
            sink: TestSink::new(),
        };
        guest.set(4, CONTROL_INTERRUPTS | CONTROL_AHCI);
        for port in 0..guest.dev.ports.len() {
            let shift = 0x4_0000 * port as u32;
            guest.set_port(port, 0x00, LIST as u32 + shift);
            guest.set_port(port, 0x08, RECEIVED as u32 + shift);
            guest.set_port(port, 0x14, u32::MAX);
            guest.set_port(port, 0x18, RECEIVE);
            guest.set_port(port, 0x18, RECEIVE | START);
        }
        Ok(guest)
    }
    fn set(&mut self, at: usize, value: u32) {
        let at = self
            .dev
            .offset(u64::from(WINDOW_AT) + at as u64, 4)
            .unwrap();
        let mut value = value.to_le_bytes();
        self.dev.mmio(&self.ram, at, &mut value, true, &self.sink);
    }
    fn get(&mut self, at: usize) -> u32 {
        let mut value = [0; 4];
        self.dev.mmio(&self.ram, at, &mut value, false, &self.sink);
        u32::from_le_bytes(value)
    }
    fn set_port(&mut self, port: usize, at: usize, value: u32) {
        self.set(PORTS + PORT_SIZE * port + at, value);
    }
    fn port(&mut self, port: usize, at: usize) -> u32 {
        self.get(PORTS + PORT_SIZE * port + at)
    }

    /// Put a command into a slot without issuing it.
    fn prepare(&self, port: usize, slot: u32, message: &[u8], data: &[(u64, usize)]) {
        let shift = 0x4_0000 * port as u64;
        let table = TABLES + shift + 0x1000 * u64::from(slot);
        let mut header = [0; 16];
        header[..4].copy_from_slice(&(5 | (data.len() as u32) << 16).to_le_bytes());
        header[8..].copy_from_slice(&table.to_le_bytes());
        let at = LIST + shift + 32 * u64::from(slot);
        self.ram.put(at, &header).unwrap();
        let mut full = [0; 0x80];
        full[..message.len()].copy_from_slice(message);
        self.ram.put(table, &full).unwrap();
        for (i, (addr, len)) in (0..).zip(data) {
            let mut entry = [0; 16];
            entry[..8].copy_from_slice(&addr.to_le_bytes());
            entry[12..].copy_from_slice(&(*len as u32 - 1).to_le_bytes());
            self.ram.put(table + 0x80 + 16 * i, &entry).unwrap();
        }
    }
    fn run(&mut self, port: usize, message: &[u8], data: &[(u64, usize)]) {
        self.prepare(port, 0, message, data);
        self.set_port(port, 0x38, 1);
        self.dev.poll(&self.ram, &self.sink);
    }
    fn packet(&mut self, cdb: &[u8], data: &[(u64, usize)]) {
        let mut message = [0; 0x50];
        message[..4].copy_from_slice(&[0x27, 0x80, 0xa0, 1]);
        message[0x40..0x40 + cdb.len()].copy_from_slice(cdb);
        self.run(1, &message, data);
    }
    /// Start a port again after an error.
    fn restart(&mut self, port: usize) {
        self.set_port(port, 0x18, RECEIVE);
        self.set_port(port, 0x30, u32::MAX);
        self.set_port(port, 0x10, u32::MAX);
        self.set_port(port, 0x18, RECEIVE | START);
    }
    fn bytes(&self, at: u64, len: usize) -> Vec<u8> {
        let mut data = vec![0; len];
        self.ram.get(at, &mut data).unwrap();
        data
    }
}

/// A message with a 48-bit sector number.
fn ata(code: u8, lba: u64, count: u16) -> [u8; 20] {
    let l = lba.to_le_bytes();
    let c = count.to_le_bytes();
    [
        0x27, 0x80, code, 0, l[0], l[1], l[2], 0x40, l[3], l[4], l[5], 0, c[0], c[1], 0, 0, 0, 0,
        0, 0,
    ]
}
fn queued(code: u8, lba: u64, count: u16, tag: u8) -> [u8; 20] {
    let mut message = ata(code, lba, u16::from(tag) << 3);
    (message[3], message[11]) = (count as u8, (count >> 8) as u8);
    message
}

#[test]
fn drives_say_what_they_are() -> Result<()> {
    let mut guest = Guest::new(vec![])?;
    assert_eq!(guest.get(0xc), 0b11);
    assert_eq!(guest.get(0) & 0x1f, 1);
    assert_eq!(guest.get(4), CONTROL_AHCI | CONTROL_INTERRUPTS);
    for (port, signature) in [(0, DISK_SIGNATURE), (1, DVD_SIGNATURE)] {
        assert_eq!(guest.port(port, 0x24), signature);
        assert_eq!(guest.port(port, 0x28), 0x133);
        assert_eq!(guest.port(port, 0x20) & 0x88, 0);
    }
    // Nothing is behind the last port.
    assert_eq!(guest.port(2, 0x28), 0);

    let word = |data: &[u8], at: usize| u16::from_le_bytes([data[2 * at], data[2 * at + 1]]);
    guest.run(0, &ata(0xec, 0, 0), &[(DATA, 512)]);
    let disk = guest.bytes(DATA, 512);
    assert_eq!(word(&disk, 100), DISK_SECTORS as u16);
    assert_eq!(word(&disk, 75), 31);
    assert_eq!(&disk[54..64], b"lBeuMVs sy");
    assert_eq!(guest.ram.read::<4>(LIST + 4)?, 512u32.to_le_bytes());
    // The message in front of the data, and the one after the command.
    assert_eq!(guest.bytes(RECEIVED + 0x20, 1), [0x5f]);
    assert_eq!(guest.bytes(RECEIVED + 0x40, 4), [0x34, 0x40, READY, 0]);
    assert_eq!(guest.port(0, 0x10), REGISTERS_RECEIVED | PIO_SETUP);

    guest.run(1, &ata(0xa1, 0, 0), &[(DATA, 512)]);
    assert_eq!(word(&guest.bytes(DATA, 512), 0), 0x85c0);
    // Each drive refuses the other's question.
    guest.run(1, &ata(0xec, 0, 0), &[(DATA, 512)]);
    assert_eq!(guest.port(1, 0x20), 0x451);
    assert_eq!(guest.port(1, 0x24), DVD_SIGNATURE);
    Ok(())
}

#[test]
fn data_goes_to_scattered_memory_and_back() -> Result<()> {
    let mut guest = Guest::new(vec![])?;
    let parts = [(DATA + 6, 1000), (DATA + 0x2000, 24), (DATA + 0x5002, 3072)];
    guest.run(0, &ata(0x25, 100, 8), &parts);
    let read: Vec<u8> = parts
        .iter()
        .flat_map(|&(at, n)| guest.bytes(at, n))
        .collect();
    let all = pattern(DISK_SECTORS, 512);
    assert!(read == all[100 * 512..108 * 512]);
    assert_eq!(guest.ram.read::<4>(LIST + 4)?, 4096u32.to_le_bytes());

    guest.run(0, &ata(0x35, 7, 8), &parts);
    // More than fits into one part, with a table that has room for more.
    let large = 12 << 20;
    guest.run(
        0,
        &ata(0x25, 0, 4096),
        &[(DATA, 4 << 20), (DATA + large, 4 << 20)],
    );
    let mut expected = all.clone();
    expected.copy_within(100 * 512..108 * 512, 7 * 512);
    assert!(guest.bytes(DATA, expected.len()) == expected);
    assert_eq!(guest.port(0, 0x38), 0);
    Ok(())
}

#[test]
fn queued_commands_complete_by_their_slots() -> Result<()> {
    let mut guest = Guest::new(vec![])?;
    for slot in 0..32 {
        let lba = 64 * u64::from(slot);
        let at = DATA + 0x1000 * u64::from(slot);
        guest.prepare(0, slot, &queued(0x60, lba, 2, slot as u8), &[(at, 1024)]);
    }
    guest.set_port(0, 0x34, u32::MAX);
    guest.set_port(0, 0x38, u32::MAX);
    // The drive has them all, and has not finished one.
    assert_eq!((guest.port(0, 0x38), guest.port(0, 0x34)), (0, u32::MAX));
    guest.dev.poll(&guest.ram, &guest.sink);
    assert_eq!(guest.port(0, 0x34), 0);
    assert_eq!(guest.port(0, 0x10), BITS_RECEIVED);
    assert_eq!(guest.bytes(RECEIVED + 0x58, 2), [0xa1, 0x40]);
    let all = pattern(DISK_SECTORS, 512);
    for slot in 0..32 {
        let start = 64 * 512 * slot;
        assert!(guest.bytes(DATA + 0x1000 * slot as u64, 1024) == all[start..start + 1024]);
    }
    // A write that has to be on the disk at once.
    let mut sure = queued(0x61, 0, 1, 3);
    sure[7] |= 0x80;
    guest.prepare(0, 3, &sure, &[(DATA + 0x1000, 512)]);
    guest.set_port(0, 0x34, 1 << 3);
    guest.set_port(0, 0x38, 1 << 3);
    guest.dev.poll(&guest.ram, &guest.sink);
    assert_eq!(guest.port(0, 0x34), 0);
    Ok(())
}

#[test]
fn an_error_stops_the_port_until_the_guest_restarts_it() -> Result<()> {
    let mut guest = Guest::new(vec![])?;
    for (lba, count) in [(DISK_SECTORS - 1, 2), (u64::MAX >> 16, 1), (0, 0)] {
        guest.run(0, &ata(0x25, lba, count), &[(DATA, 4096)]);
        assert_eq!(guest.port(0, 0x20), u32::from(NOT_FOUND) << 8 | 0x51);
        assert_ne!(guest.port(0, 0x10) & COMMAND_FAILED, 0);
        // The guest finds the command that failed, and nothing else runs.
        assert_eq!(guest.port(0, 0x38), 1);
        guest.prepare(0, 1, &ata(0xec, 0, 0), &[(DATA, 512)]);
        guest.set_port(0, 0x38, 2);
        guest.dev.poll(&guest.ram, &guest.sink);
        assert_eq!(guest.port(0, 0x38), 3);
        guest.restart(0);
        assert_eq!((guest.port(0, 0x38), guest.port(0, 0x10)), (0, 0));
    }
    guest.run(0, &ata(0x99, 0, 0), &[]);
    assert_eq!(guest.port(0, 0x20), u32::from(ABORTED) << 8 | 0x51);
    guest.restart(0);

    // The log says which of the queued commands it was.
    guest.prepare(0, 5, &queued(0x60, DISK_SECTORS, 8, 5), &[(DATA, 4096)]);
    guest.set_port(0, 0x34, 1 << 5);
    guest.set_port(0, 0x38, 1 << 5);
    assert_eq!((guest.port(0, 0x38), guest.port(0, 0x34)), (0, 1 << 5));
    guest.restart(0);
    guest.run(0, &ata(0x2f, 0x10, 1), &[(DATA, 512)]);
    let log = guest.bytes(DATA, 512);
    assert_eq!(log[..6], [5, 0, 0x51, NOT_FOUND, 0, 0x10]);
    assert_eq!(log.iter().fold(0u8, |sum, b| sum.wrapping_add(*b)), 0);
    Ok(())
}

#[test]
fn trim_frees_ranges_inside_the_disk() -> Result<()> {
    let mut guest = Guest::new(vec![])?;
    let mut trim = ata(0x06, 0, 1);
    trim[3] = 1;
    let list = |ranges: &[(u64, u64)]| {
        let mut data = [0; 512];
        for (entry, (lba, count)) in data.as_chunks_mut::<8>().0.iter_mut().zip(ranges) {
            *entry = (lba | count << 48).to_le_bytes();
        }
        data
    };
    guest.ram.put(
        DATA,
        &list(&[(8, 8), (16, 100), (1000, 1), (DISK_SECTORS, 0)]),
    )?;
    guest.run(0, &trim, &[(DATA, 512)]);
    assert_eq!((guest.port(0, 0x38), guest.port(0, 0x20)), (0, 0x50));
    guest
        .ram
        .put(DATA, &list(&[(0, 1), (DISK_SECTORS - 1, 2)]))?;
    guest.run(0, &trim, &[(DATA, 512)]);
    assert_eq!(guest.port(0, 0x20), u32::from(NOT_FOUND) << 8 | 0x51);
    Ok(())
}

#[test]
fn a_dvd_shows_the_iso_with_its_patches() -> Result<()> {
    let patch = vec![0xaa; 3000];
    let mut guest = Guest::new(vec![(2048 * 10 + 100, patch)])?;
    guest.packet(&[0x28, 0, 0, 0, 0, 9, 0, 0, 4, 0], &[(DATA, 8192)]);
    let mut expected = pattern(64, 2048);
    expected[20580..23580].fill(0xaa);
    assert!(guest.bytes(DATA, 8192) == expected[9 * 2048..13 * 2048]);
    assert_eq!(guest.ram.read::<4>(LIST + 0x4_0004)?, 8192u32.to_le_bytes());
    // Past the end, with an explanation.
    guest.packet(&[0x28, 0, 0, 0, 0, 63, 0, 0, 2, 0], &[(DATA, 8192)]);
    assert_eq!(guest.port(1, 0x20), 0x5051);
    guest.restart(1);
    guest.packet(&[0x03, 0, 0, 0, 18, 0], &[(DATA, 18)]);
    assert_eq!(guest.bytes(DATA, 18)[12], 0x21);
    // An answer that is shorter than its buffer.
    guest.packet(&[0x12, 0, 0, 0, 5, 0], &[(DATA, 512)]);
    assert_eq!(guest.ram.read::<4>(LIST + 0x4_0004)?, 5u32.to_le_bytes());
    Ok(())
}

#[test]
fn interrupts_as_a_line_and_as_a_message() -> Result<()> {
    let mut guest = Guest::new(vec![])?;
    guest.run(0, &ata(0xe7, 0, 0), &[]);
    assert!(guest.dev.intx_asserted());
    assert_eq!(guest.get(8), 1);
    guest.set_port(0, 0x10, u32::MAX);
    assert!(!guest.dev.intx_asserted());

    guest.dev.config(MSI + 4, 4, Some(0xfee0_1000));
    guest.dev.config(MSI + 12, 2, Some(0x41));
    guest.dev.config(MSI + 2, 2, Some(1));
    guest.run(0, &ata(0xe7, 0, 0), &[]);
    assert!(!guest.dev.intx_asserted());
    let sent = guest.sink.take();
    assert_eq!(sent.len(), 1);
    assert_eq!((sent[0].address, sent[0].data), (0xfee0_1000, 0x41));
    // None while the guest does not want any.
    guest.set_port(0, 0x10, u32::MAX);
    guest.set_port(0, 0x14, 0);
    guest.run(0, &ata(0xe7, 0, 0), &[]);
    assert!(guest.sink.take().is_empty());
    Ok(())
}

#[test]
fn registers_have_the_size_of_their_window() -> Result<()> {
    let mut guest = Guest::new(vec![])?;
    let dev = &mut guest.dev;
    assert_eq!(dev.config(0, 4, Some(0)), 0x2922_8086);
    assert_eq!(dev.config(8, 4, None) >> 8, 0x01_0601);
    assert_eq!(dev.config(0x24, 4, Some(u32::MAX)), 0xffff_f000);
    for bar in [0x10, 0x14, 0x18, 0x1c, 0x20] {
        assert_eq!(dev.config(bar, 4, Some(u32::MAX)), 0);
    }
    assert_eq!(dev.config(0x24, 4, Some(WINDOW_AT)), WINDOW_AT);
    let at = u64::from(WINDOW_AT);
    assert_eq!(dev.offset(at + 0xffc, 4), Some(0xffc));
    assert_eq!(dev.offset(at + 0xffd, 4), None);
    assert_eq!(dev.offset(at - 1, 4), None);
    dev.config(4, 2, Some(0));
    assert_eq!(dev.offset(at, 4), None);
    Ok(())
}

/// The test decides when the disk answers.
struct Paused {
    tx: SyncSender<Batch>,
    rx: Receiver<Batch>,
}
impl BlockBackend for Paused {
    fn batch_writes(&self) -> bool {
        true
    }
    fn submit(&mut self, batch: Batch) -> Result<()> {
        self.tx.try_send(batch).map_err(|_| anyhow::anyhow!("full"))
    }
    fn try_recv(&mut self) -> Option<Batch> {
        self.rx.try_recv().ok()
    }
    fn recv(&mut self) -> Result<Batch> {
        Ok(self.rx.recv()?)
    }
    fn close(self: Box<Self>) -> Result<()> {
        Ok(())
    }
}

#[test]
fn a_reset_drops_what_is_in_flight() -> Result<()> {
    let (tx, submitted) = sync_channel(CHANNEL_CAPACITY);
    let (finished, rx) = sync_channel(CHANNEL_CAPACITY);
    let port = Port::new(None, DISK_SECTORS, Some(Box::new(Paused { tx, rx })));
    let mut guest = Guest::with(vec![port])?;
    let marker = [0x5a; 512];
    guest.ram.put(DATA, &marker)?;
    // Stop the port, hold the connection in a reset, or reset everything.
    for reset in 0..3 {
        guest.prepare(0, 0, &ata(0x25, 0, 1), &[(DATA, 512)]);
        guest.set_port(0, 0x38, 1);
        assert!(!guest.dev.idle());
        match reset {
            0 => guest.restart(0),
            1 => {
                guest.set_port(0, 0x2c, 0x301);
                assert_eq!(guest.port(0, 0x28), 0);
                guest.set_port(0, 0x2c, 0x300);
                assert_eq!(guest.port(0, 0x28), 0x133);
                assert_ne!(guest.port(0, 0x10) & CONNECTED, 0);
                guest.set_port(0, 0x30, u32::MAX);
                assert_eq!(guest.port(0, 0x10) & CONNECTED, 0);
            }
            _ => guest.set(4, CONTROL_RESET),
        }
        let mut batch = submitted.recv()?;
        batch.data.fill(0xff);
        finished.send(batch)?;
        guest.dev.poll(&guest.ram, &guest.sink);
        assert!(guest.dev.idle());
        assert_eq!(guest.port(0, 0x38), 0);
        assert_eq!(guest.ram.read::<512>(DATA)?, marker);
    }
    // Everything has to be set up again after the last one.
    assert_eq!(guest.port(0, 0x14), 0);
    assert_eq!(guest.port(0, 0x18), 0b110);
    assert_eq!(guest.port(0, 0x00), LIST as u32);
    Ok(())
}

#[test]
fn a_slot_that_is_used_again_too_early_does_no_harm() -> Result<()> {
    let (tx, submitted) = sync_channel(CHANNEL_CAPACITY);
    let (finished, rx) = sync_channel(CHANNEL_CAPACITY);
    let port = Port::new(None, DISK_SECTORS, Some(Box::new(Paused { tx, rx })));
    let mut guest = Guest::with(vec![port])?;
    // The second command with the same number has no room for its data.
    for table in [&[(DATA, 512)][..], &[]] {
        guest.prepare(0, 3, &queued(0x60, 0, 1, 3), table);
        guest.set_port(0, 0x34, 1 << 3);
        guest.set_port(0, 0x38, 1 << 3);
    }
    assert_ne!(guest.port(0, 0x10) & BAD_ADDRESS, 0);
    finished.send(submitted.recv()?)?;
    guest.dev.poll(&guest.ram, &guest.sink);
    assert!(guest.dev.idle());
    guest.restart(0);
    assert_eq!(guest.port(0, 0x34), 0);
    Ok(())
}

#[test]
fn neighbors_are_written_together_and_the_worker_is_not_flooded() -> Result<()> {
    let (tx, submitted) = sync_channel(CHANNEL_CAPACITY);
    let (finished, rx) = sync_channel(CHANNEL_CAPACITY);
    let port = Port::new(None, 1 << 30, Some(Box::new(Paused { tx, rx })));
    let mut guest = Guest::with(vec![port])?;
    for slot in 0..4 {
        let message = queued(0x61, 8 * u64::from(slot), 8, slot as u8);
        guest.prepare(0, slot, &message, &[(DATA, 4096)]);
    }
    guest.set_port(0, 0x34, 0xf);
    guest.set_port(0, 0x38, 0xf);
    let batch = submitted.try_recv()?;
    assert_eq!((batch.requests.len(), batch.data.len()), (4, 4 * 4096));
    finished.send(batch)?;
    guest.dev.poll(&guest.ram, &guest.sink);
    assert_eq!(guest.port(0, 0x34), 0);

    // 32 commands with 32 MiB each.
    let table: Vec<_> = (0..8).map(|_| (DATA, 4 << 20)).collect();
    for slot in 0..32 {
        guest.prepare(0, slot, &queued(0x60, 0, 0, slot as u8), &table);
    }
    guest.set_port(0, 0x34, u32::MAX);
    guest.set_port(0, 0x38, u32::MAX);
    let mut parts = 0;
    while !guest.dev.idle() {
        assert!(guest.dev.ports[0].payload <= IN_FLIGHT_BYTES);
        parts += 1;
        finished.send(submitted.recv()?)?;
        guest.dev.poll(&guest.ram, &guest.sink);
    }
    assert_eq!(parts, 32 * 8);
    assert_eq!(guest.port(0, 0x34), 0);
    Ok(())
}

#[test]
fn a_soft_reset_brings_back_the_signature() -> Result<()> {
    let mut guest = Guest::new(vec![])?;
    for (port, signature) in [(0, DISK_SIGNATURE), (1, DVD_SIGNATURE)] {
        for reset in [4, 0] {
            let mut message = [0; 20];
            message[0] = 0x27;
            message[15] = reset;
            guest.run(port, &message, &[]);
            assert_eq!(guest.port(port, 0x38), 0);
        }
        let shift = 0x4_0000 * port as u64;
        let message = guest.bytes(RECEIVED + shift + 0x40, 13);
        let [count, low, mid, high] = signature.to_le_bytes();
        assert_eq!(message[4..7], [low, mid, high]);
        assert_eq!(message[12], count);
    }
    Ok(())
}

#[test]
fn a_restored_controller_continues() -> Result<()> {
    let mut guest = Guest::new(vec![])?;
    guest.packet(&[0xff], &[]);
    let saved = reload(guest.dev.save());
    let mut other = Guest::new(vec![])?;
    other.dev.restore(saved)?;
    other.ram.put(LIST, &guest.bytes(LIST, 0x8_0000))?;
    assert_eq!(other.port(1, 0x38), 1);
    assert_eq!(other.port(1, 0x20), 0x5051);
    other.restart(1);
    other.packet(&[0x03, 0, 0, 0, 18, 0], &[(DATA, 18)]);
    assert_eq!(other.bytes(DATA, 18)[12], 0x20);
    other.run(0, &ata(0x25, 9, 1), &[(DATA, 512)]);
    assert!(other.bytes(DATA, 512) == pattern(10, 512)[9 * 512..]);

    let mut saved = other.dev.save();
    saved.ports[0].1 += 1;
    assert!(other.dev.restore(saved).is_err());
    Ok(())
}

#[test]
fn hostile_commands_do_no_harm() -> Result<()> {
    let mut guest = Guest::new(vec![])?;
    // Addresses without memory, and data that does not fit.
    for port in 0..2 {
        guest.set_port(port, 0x04, 0xffff);
        guest.set_port(port, 0x38, 1);
        assert_ne!(guest.port(port, 0x10) & BAD_ADDRESS, 0);
        guest.restart(port);
        guest.set_port(port, 0x04, 0);
    }
    for data in [&[(u64::MAX - 100, 512)][..], &[(DATA, 100)], &[]] {
        guest.run(0, &ata(0x25, 0, 1), data);
        assert_ne!(guest.port(0, 0x10) & BAD_ADDRESS, 0);
        guest.restart(0);
    }
    let mut seed = 7u64;
    let mut random = || {
        seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
        seed >> 32
    };
    for _ in 0..30_000 {
        let port = (random() % 2) as usize;
        let slot = (random() % 32) as u32;
        let mut message = [0; 0x50];
        message.fill_with(|| random() as u8);
        message[0] = 0x27;
        message[1] |= if random() % 8 == 0 { 0 } else { 0x80 };
        if port == 1 {
            message[2] = 0xa0;
        }
        // Mostly inside the disk.
        message[6] = 0;
        message[8..11].fill(0);
        let table: Vec<_> = (0..random() % 5)
            .map(|_| (DATA + random() % 0x4000, 1 + random() as usize % 0x3f_ffff))
            .collect();
        guest.prepare(port, slot, &message, &table);
        for _ in 0..3 {
            guest.set_port(port, (random() % 28) as usize * 4 + 0x10, random() as u32);
        }
        guest.set_port(port, 0x34, 1 << slot);
        guest.set_port(port, 0x38, 1 << slot);
        guest.dev.poll(&guest.ram, &guest.sink);
        guest.dev.poll(&guest.ram, &guest.sink);
        if random() % 4 == 0 {
            guest.restart(port);
        }
    }
    Ok(())
}

#[test]
fn discs_change_in_a_dvd_drive() -> Result<()> {
    use crate::disc::{Command, Disc, test_tray};
    const NO_DISC: u32 = 0x20 << 8 | 0x51;
    const NEW_DISC: u32 = 0x60 << 8 | 0x51;

    let drive = |disc| -> Result<_> {
        let disk = Disk::raw(file(&pattern(DISK_SECTORS, 512))?)?;
        let (tray, commands, ejected) = test_tray(disc);
        let wake = Arc::new(|| ());
        let ports = vec![
            Port::new(None, DISK_SECTORS, Some(sync(disk, false))),
            Port::with_tray(tray, wake)?,
        ];
        Ok((Guest::with(ports)?, commands, ejected))
    };
    let ready = [0; 6];
    let news = [0x4a, 1, 0, 0, 0x10, 0, 0, 0, 8];
    let read = [0x28, 0, 0, 0, 0, 5, 0, 0, 1];
    // The task register after a command.
    let send = |guest: &mut Guest, cdb: &[u8]| {
        guest.packet(cdb, &[(DATA, 2048)]);
        while !guest.dev.idle() {
            guest.dev.poll(&guest.ram, &guest.sink);
        }
        let task = guest.port(1, 0x20);
        guest.restart(1);
        task
    };

    let (mut guest, commands, ejected) = drive(None)?;
    assert_eq!(send(&mut guest, &ready), NO_DISC);
    let (reply, answer) = sync_channel(1);
    commands.try_send(Command::Insert(Disc::test(7, 64), reply))?;
    guest.dev.poll(&guest.ram, &guest.sink);
    answer.recv()??;
    send(&mut guest, &news);
    assert_eq!(guest.bytes(DATA + 4, 2), [2, 2]);
    assert_eq!(send(&mut guest, &ready), NEW_DISC);
    send(&mut guest, &read);
    assert!(guest.bytes(DATA, 2048) == [7 ^ 5; 2048]);

    // The same disc, another one, and none.
    for (disc, status) in [(Some(7), 0x50), (Some(8), NEW_DISC), (None, NO_DISC)] {
        let (mut other, ..) = drive(disc.map(|number| Disc::test(number, 64)))?;
        assert!(guest.dev.save().has_tray());
        other.dev.restore(reload(guest.dev.save()))?;
        for (at, address) in [(0, LIST), (8, RECEIVED)] {
            other.set_port(1, at, address as u32 + 0x4_0000);
        }
        assert_eq!(send(&mut other, &ready) & 0xffff, status);
    }

    // Eject inside the guest.
    send(&mut guest, &[0x1b, 0, 0, 0, 2]);
    assert_eq!(ejected.try_recv(), Ok(7));
    assert_eq!(send(&mut guest, &ready), NO_DISC);
    // The disk does not notice anything.
    guest.run(0, &ata(0x25, 9, 1), &[(DATA, 512)]);
    assert_eq!(guest.bytes(DATA, 512), pattern(10, 512)[9 * 512..]);
    Ok(())
}
