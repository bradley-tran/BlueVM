//! The SATA controller of Intel's ICH9 in AHCI mode. Windows has a driver for
//! it, but none for virtio disks. It has the system disk and the DVD drives.
use crate::{
    cdrom::{self, Reply, Sense},
    disc::{self, Disc, DiscId, Drive, Link},
    function::Function,
    ioapic::InterruptSink,
    machine::Ram,
    storage::{
        AsyncBackend, BATCH_BYTES, BATCH_COUNT, Batch, BlockBackend, CHANNEL_CAPACITY, FlushPolicy,
        IN_FLIGHT_BYTES, MAX_IO, Op, POOL_SIZE, Request,
    },
    virtio::{Desc, DescChain},
};
use anyhow::{Context, Result, ensure};
use bluevm_core::{Disk, windows::Patch};
use serde::{Deserialize, Serialize};
use std::{collections::VecDeque, fs::File, sync::Arc, thread};

#[cfg(test)]
#[path = "ahci_tests.rs"]
mod tests;

const SECTOR: usize = 512;
const WINDOW: u32 = 4096;
const PORTS: usize = 0x100;
const PORT_SIZE: usize = 0x80;
const SLOTS: u32 = 32;

/// 64-bit addresses, queued commands, clearing BSY, 6 Gbit/s, only AHCI, 32
/// commands per port.
const CAPABILITIES: u32 = 1 << 31 | 1 << 30 | 1 << 24 | 3 << 20 | 1 << 18 | (SLOTS - 1) << 8;
const CONTROL_RESET: u32 = 1;
const CONTROL_INTERRUPTS: u32 = 1 << 1;
const CONTROL_AHCI: u32 = 1 << 31;

// Bits of a port's command register.
const START: u32 = 1;
const CLEAR_BUSY: u32 = 1 << 3;
const RECEIVE: u32 = 1 << 4;
/// Spin up, power on, and these for the drive's kind and power saving.
const COMMAND_WRITABLE: u32 = START | 1 << 1 | 1 << 2 | RECEIVE | 0xf << 24;

// Bits of a port's interrupt status.
const REGISTERS_RECEIVED: u32 = 1;
const PIO_SETUP: u32 = 1 << 1;
const BITS_RECEIVED: u32 = 1 << 3;
const CONNECTED: u32 = 1 << 6;
const READY_CHANGED: u32 = 1 << 22;
const BAD_ADDRESS: u32 = 1 << 29;
const COMMAND_FAILED: u32 = 1 << 30;
const INTERRUPTS: u32 = 0xfdc0_00ff;

// Bits of a port's error register that explain two of them.
const ERROR_READY: u32 = 1 << 16;
const ERROR_CONNECTED: u32 = 1 << 26;

// ATA status and error.
const READY: u8 = 0x50;
const FAILED: u8 = 1;
const ABORTED: u8 = 1 << 2;
const NOT_FOUND: u8 = 1 << 4;
const UNCORRECTABLE: u8 = 1 << 6;

const DISK_SIGNATURE: u32 = 0x0000_0101;
const DVD_SIGNATURE: u32 = 0xeb14_0101;
/// Blocks with ranges to trim in one command, of 64 ranges each.
const TRIM_BLOCKS: u32 = 8;

/// What the guest knows about a port.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Registers {
    commands: u64,
    received: u64,
    status: u32,
    enabled: u32,
    command: u32,
    /// Error and status of the last command.
    task: u32,
    signature: u32,
    control: u32,
    error: u32,
    active: u32,
    issued: u32,
    /// Issued commands that the drive has already seen.
    accepted: u32,
    slot: u32,
    /// The drive takes no more commands until the guest restarts the port.
    halted: bool,
    /// The guest is holding the drive in a reset.
    resetting: bool,
    /// The queued command that failed last, and its sector.
    failed: Option<(u8, u64)>,
    /// Explains the last error of a DVD drive.
    sense: Sense,
    #[serde(default)]
    tray: cdrom::Tray,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Kind {
    Dma,
    /// The guest gets another message in front of the result.
    Pio,
    Queued,
    Packet,
}

/// A command that waits for the worker.
struct Job {
    kind: Kind,
    /// Parts that are not complete.
    parts: usize,
    /// Bytes that the guest has received.
    bytes: usize,
    failed: bool,
    /// The first sector.
    lba: u64,
}

struct Port {
    regs: Registers,
    /// Without an entry, this is the system disk.
    dvd: Option<Vec<Patch>>,
    /// In units of the drive's own sector size. None without a disc.
    sectors: u64,
    /// For a drive whose disc can change.
    link: Option<Link>,
    /// The disc in it, and its number.
    disc: Option<(DiscId, u64)>,
    backend: Option<Box<dyn BlockBackend>>,
    jobs: [Option<Job>; SLOTS as usize],
    /// Parts of all commands in the order in which the worker gets them.
    queue: VecDeque<(Op, Request)>,
    generation: u64,
    in_flight: usize,
    payload: usize,
    pool: Vec<Batch>,
}

#[derive(Serialize, Deserialize)]
pub struct SavedAhci {
    #[serde(with = "crate::state::array")]
    config: [u8; 256],
    control: u32,
    ports: Vec<(Registers, u64)>,
    /// Which port has a disc that can change, and which one it was.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tray: Option<(usize, Option<DiscId>)>,
}

impl SavedAhci {
    pub fn has_tray(&self) -> bool {
        self.tray.is_some()
    }
}

pub struct Ahci {
    function: Function,
    control: u32,
    /// The first one is the system disk.
    ports: Vec<Port>,
}

/// A command as the guest sends it: a "register" message to the drive.
struct Command([u8; 64]);
impl Command {
    fn code(&self) -> u8 {
        self.0[2]
    }
    fn features(&self) -> u32 {
        u32::from(self.0[3]) | u32::from(self.0[11]) << 8
    }
    fn count(&self) -> u32 {
        u32::from(self.0[12]) | u32::from(self.0[13]) << 8
    }
    fn lba48(&self) -> u64 {
        let f = &self.0;
        u64::from_le_bytes([f[4], f[5], f[6], f[8], f[9], f[10], 0, 0])
    }
    fn lba28(&self) -> u64 {
        let f = &self.0;
        u32::from_le_bytes([f[4], f[5], f[6], f[7] & 0xf]).into()
    }
}

/// Where a command's data is in the guest's memory.
struct Table {
    address: u64,
    entries: u32,
}
impl Table {
    /// The first `need` bytes of it, or everything if there is less.
    fn chain(&self, ram: &Ram, need: usize, write: bool) -> Result<DescChain> {
        let mut descs = Vec::new();
        let mut rest = need;
        for i in 0..u64::from(self.entries) {
            if rest == 0 {
                break;
            }
            let entry: [u8; 16] = ram.read(self.address + 0x80 + 16 * i)?;
            let size = u32::from_le_bytes(entry[12..].try_into()?) & 0x3f_ffff;
            let len = rest.min(size as usize + 1);
            let addr = u64::from_le_bytes(entry[..8].try_into()?);
            ram.check_range(addr, len)?;
            descs.push(Desc { addr, len, write });
            rest -= len;
        }
        Ok(DescChain { descs })
    }
}

fn length(chain: &DescChain) -> usize {
    chain.descs.iter().map(|d| d.len).sum()
}

impl Drive for Port {
    fn tray(&mut self) -> &mut cdrom::Tray {
        &mut self.regs.tray
    }

    fn has_disc(&self) -> bool {
        self.backend.is_some()
    }

    fn remove(&mut self, ram: &Ram) -> Result<()> {
        let Some(backend) = self.backend.take() else {
            return Ok(());
        };
        // It may wait for a network drive that is gone.
        thread::spawn(move || backend.close());
        self.disc = None;
        self.sectors = 0;
        self.dvd = Some(Vec::new());
        self.regs.tray.remove();
        // Whatever the worker still finishes, nobody sees it.
        self.generation = self.generation.wrapping_add(1);
        self.queue.clear();
        (self.in_flight, self.payload) = (0, 0);
        if let Some(slot) = self.jobs.iter().position(Option::is_some) {
            self.regs.sense = cdrom::NO_DISC;
            self.finish(ram, slot as u32, Kind::Packet, 0, cdrom::NO_DISC.0 << 4)?;
        }
        Ok(())
    }

    fn load(&mut self, disc: Disc, wake: Arc<dyn Fn() + Send + Sync>) -> Result<()> {
        ensure!(self.backend.is_none(), "there is another disc in the drive");
        let (sectors, backend) = disc::open_dvd(disc.file, wake)?;
        self.sectors = sectors.into();
        self.backend = Some(backend);
        self.dvd = Some(disc.patches);
        self.disc = Some((disc.id, disc.number));
        Ok(())
    }
}

impl Port {
    fn new(dvd: Option<Vec<Patch>>, sectors: u64, backend: Option<Box<dyn BlockBackend>>) -> Self {
        let mut port = Self {
            regs: Registers::default(),
            dvd,
            sectors,
            link: None,
            disc: None,
            backend,
            jobs: [const { None }; SLOTS as usize],
            queue: VecDeque::new(),
            generation: 0,
            in_flight: 0,
            payload: 0,
            pool: Vec::new(),
        };
        port.reset();
        port
    }

    fn with_tray(tray: disc::Tray, wake: Arc<dyn Fn() + Send + Sync>) -> Result<Self> {
        let mut port = Self::new(Some(Vec::new()), 0, None);
        if let Some(disc) = tray.disc {
            port.load(disc, wake)?;
        }
        port.link = Some(tray.link);
        Ok(port)
    }

    /// The controller was reset. The guest's addresses stay.
    fn reset(&mut self) {
        self.cancel();
        self.regs = Registers {
            commands: self.regs.commands,
            received: self.regs.received,
            command: 0b110, // spun up, powered on
            tray: std::mem::take(&mut self.regs.tray),
            ..Registers::default()
        };
        self.regs.tray.locked = false;
        self.introduce();
    }

    /// Forget all commands. The worker can still finish those that it has.
    fn cancel(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.queue.clear();
        self.jobs = [const { None }; SLOTS as usize];
        self.regs.issued = 0;
        self.regs.accepted = 0;
        self.regs.active = 0;
        self.regs.slot = 0;
        self.regs.halted = false;
    }

    /// What a drive says about itself after a reset.
    fn introduce(&mut self) {
        let (signature, status) = match self.dvd {
            Some(_) => (DVD_SIGNATURE, 0),
            None => (DISK_SIGNATURE, READY),
        };
        self.regs.signature = signature;
        self.regs.task = 1 << 8 | u32::from(status);
        self.regs.sense = Sense::default();
        self.regs.failed = None;
    }

    fn idle(&self) -> bool {
        self.in_flight == 0 && self.queue.is_empty()
    }

    fn interrupts(&self) -> u32 {
        let r = &self.regs;
        let mut status = r.status;
        for (error, bit) in [(ERROR_CONNECTED, CONNECTED), (ERROR_READY, READY_CHANGED)] {
            if r.error & error != 0 {
                status |= bit;
            }
        }
        status
    }

    fn read(&self, register: usize) -> u32 {
        let r = &self.regs;
        match register {
            0x00 => r.commands as u32,
            0x04 => (r.commands >> 32) as u32,
            0x08 => r.received as u32,
            0x0c => (r.received >> 32) as u32,
            0x10 => self.interrupts(),
            0x14 => r.enabled,
            0x18 => {
                // What the guest asks for, and that it is so.
                let receiving = (r.command & RECEIVE) << 10;
                let running = (r.command & START) << 15;
                r.command | receiving | running | r.slot << 8
            }
            0x20 => r.task,
            0x24 => r.signature,
            // Connected with 6 Gbit/s, unless the guest resets the connection.
            0x28 if r.control & 0xf == 0 => 0x133,
            0x2c => r.control,
            0x30 => r.error,
            0x34 => r.active,
            0x38 => r.issued,
            _ => 0,
        }
    }

    fn write(&mut self, ram: &Ram, register: usize, value: u32) {
        let half = |old: u64, high: bool| match high {
            true => old & 0xffff_ffff | u64::from(value) << 32,
            false => old & !0xffff_ffff | u64::from(value),
        };
        let r = &mut self.regs;
        match register {
            0x00 | 0x04 => r.commands = half(r.commands, register == 4) & !0x3ff,
            0x08 | 0x0c => r.received = half(r.received, register == 0xc) & !0xff,
            0x10 => r.status &= !value,
            0x14 => r.enabled = value & INTERRUPTS,
            0x18 => {
                let stopped = r.command & START != 0 && value & START == 0;
                r.command = value & COMMAND_WRITABLE;
                if value & CLEAR_BUSY != 0 {
                    r.task &= !0x88;
                }
                if stopped {
                    self.cancel();
                }
                self.process(ram);
            }
            0x2c => {
                let released = r.control & 0xf == 1 && value & 0xf == 0;
                if r.control & 0xf == 0 && value & 0xf != 0 {
                    r.task = 0x7f;
                    r.signature = u32::MAX;
                }
                r.control = value & 0xfff;
                if released {
                    self.cancel();
                    self.regs.resetting = false;
                    self.regs.error |= ERROR_CONNECTED | ERROR_READY;
                    self.introduce();
                    if let Err(error) = self.announce(ram, 0) {
                        self.lost(&error);
                    }
                }
            }
            0x30 => r.error &= !value,
            0x34 if r.command & START != 0 => r.active |= value,
            0x38 if r.command & START != 0 => {
                r.issued |= value;
                self.process(ram);
            }
            _ => (),
        }
    }

    /// The guest gave an address without memory.
    fn lost(&mut self, error: &anyhow::Error) {
        tracing::warn!(%error, "invalid AHCI command");
        self.regs.status |= BAD_ADDRESS;
        self.regs.halted = true;
    }

    /// Take the commands that the guest has issued since the last time.
    fn process(&mut self, ram: &Ram) {
        while self.regs.command & START != 0 && !self.regs.halted {
            let new = self.regs.issued & !self.regs.accepted;
            if new == 0 {
                break;
            }
            // Go around, so that commands stay in the order of the guest.
            let next = (self.regs.slot + 1) % SLOTS;
            let slot = (new.rotate_right(next).trailing_zeros() + next) % SLOTS;
            self.regs.slot = slot;
            self.regs.accepted |= 1 << slot;
            if let Err(error) = self.accept(ram, slot) {
                self.lost(&error);
            }
        }
        if let Err(error) = self.dispatch(ram) {
            self.lost(&error);
        }
    }

    fn accept(&mut self, ram: &Ram, slot: u32) -> Result<()> {
        let header: [u8; 16] = ram.read(self.regs.commands + 32 * u64::from(slot))?;
        let word = |at: usize| u32::from_le_bytes(header[at..at + 4].try_into().unwrap());
        let table = Table {
            address: u64::from(word(8) & !0x7f) | u64::from(word(12)) << 32,
            entries: word(0) >> 16,
        };
        let command = Command(ram.read(table.address)?);
        ensure!(command.0[0] == 0x27, "unknown message to the drive");
        if command.0[1] & 0x80 == 0 {
            // A register for resets, not a command.
            let reset = command.0[15] & 4 != 0;
            self.regs.issued &= !(1 << slot);
            self.regs.accepted &= !(1 << slot);
            if self.regs.resetting && !reset {
                self.introduce();
                self.announce(ram, 0)?;
            }
            self.regs.resetting = reset;
            return Ok(());
        }
        match self.dvd {
            Some(_) => self.dvd_command(ram, slot, &command, &table),
            None => self.disk_command(ram, slot, &command, &table),
        }
    }

    fn disk_command(&mut self, ram: &Ram, slot: u32, c: &Command, table: &Table) -> Result<()> {
        let code = c.code();
        let queued = matches!(code, 0x60 | 0x61);
        let long = |count: u32| if count == 0 { 65536 } else { count };
        let short = |count: u32| if count & 255 == 0 { 256 } else { count & 255 };
        let (lba, count) = match code {
            0x60 | 0x61 => (c.lba48(), long(c.features())),
            // With 48-bit sector numbers, then with 28.
            0x24 | 0x25 | 0x29 | 0x34 | 0x35 | 0x39 | 0x3d => (c.lba48(), long(c.count())),
            0x20 | 0x21 | 0x30 | 0x31 | 0xc4 | 0xc5 | 0xc8 | 0xca => (c.lba28(), short(c.count())),
            0x06 => return self.trim(ram, slot, c, table),
            0xe7 | 0xea => {
                self.start(slot, Kind::Dma, 0);
                self.push(slot, Op::Flush, DescChain { descs: vec![] }, 0, 0, 0);
                return Ok(());
            }
            0xec => return self.data_in(ram, slot, table, &self.identify_disk()),
            0x2f | 0x47 => {
                let page = c.lba28() >> 8 & 255 | c.lba48() >> 32 << 8;
                return match (c.lba28() as u8, page) {
                    (log, 0) => match self.log(log) {
                        Some(data) => self.data_in(ram, slot, table, &data),
                        None => self.finish(ram, slot, Kind::Dma, 0, ABORTED),
                    },
                    _ => self.finish(ram, slot, Kind::Dma, 0, ABORTED),
                };
            }
            // Always on: the guest asks whether the disk sleeps.
            0xe5 | 0x98 => return self.finish(ram, slot, Kind::Dma, 0xff, 0),
            // Verify, seek, geometry, features, power saving.
            0x40 | 0x42 | 0x10 | 0x70 | 0x91 | 0xc6 | 0xef | 0xe0..=0xe3 | 0xe6 => {
                return self.finish(ram, slot, Kind::Dma, 0, 0);
            }
            _ => return self.finish(ram, slot, Kind::Dma, 0, ABORTED),
        };
        let kind = match code {
            _ if queued => Kind::Queued,
            0x20..=0x24 | 0x29..=0x34 | 0x39 | 0xc4 | 0xc5 => Kind::Pio,
            _ => Kind::Dma,
        };
        if queued {
            // The drive has the command, and answers later.
            self.regs.issued &= !(1 << slot);
            self.regs.accepted &= !(1 << slot);
        }
        self.start(slot, kind, lba);
        let len = count as usize * SECTOR;
        if lba > self.sectors || u64::from(count) > self.sectors - lba {
            return self.finish(ram, slot, kind, 0, NOT_FOUND);
        }
        let write = matches!(
            code,
            0x30 | 0x31 | 0x34 | 0x35 | 0x39 | 0x3d | 0x61 | 0xc5 | 0xca
        );
        let chain = table.chain(ram, len, !write)?;
        ensure!(length(&chain) == len, "no room for the data");
        let op = if write { Op::Write } else { Op::Read };
        self.push(slot, op, chain, lba * SECTOR as u64, len, 0);
        // The guest wants to be sure that it is on the disk.
        if code == 0x3d || code == 0x61 && c.0[7] & 0x80 != 0 {
            self.push(slot, Op::Flush, DescChain { descs: vec![] }, 0, 0, 0);
        }
        Ok(())
    }

    fn trim(&mut self, ram: &Ram, slot: u32, c: &Command, table: &Table) -> Result<()> {
        let blocks = c.count();
        if c.features() & 0xff != 1 || !(1..=TRIM_BLOCKS).contains(&blocks) {
            return self.finish(ram, slot, Kind::Dma, 0, ABORTED);
        }
        let mut list = vec![0; blocks as usize * SECTOR];
        table
            .chain(ram, list.len(), false)?
            .read_into(ram, 0, &mut list)?;
        // Neighbors become one, up to a size that does not hold up others.
        const LONGEST: u64 = (256 << 20) / SECTOR as u64;
        let mut ranges: Vec<(u64, u64)> = Vec::new();
        for entry in list.as_chunks::<8>().0 {
            let entry = u64::from_le_bytes(*entry);
            let (lba, count) = (entry & 0xffff_ffff_ffff, entry >> 48);
            if count == 0 {
                continue;
            }
            if lba > self.sectors || count > self.sectors - lba {
                return self.finish(ram, slot, Kind::Dma, 0, NOT_FOUND);
            }
            match ranges.last_mut() {
                Some((start, len)) if *start + *len == lba && *len + count <= LONGEST => {
                    *len += count;
                }
                _ => ranges.push((lba, count)),
            }
        }
        if ranges.is_empty() {
            return self.finish(ram, slot, Kind::Dma, 0, 0);
        }
        self.start(slot, Kind::Dma, 0);
        for (lba, count) in ranges {
            let (at, span) = (lba * SECTOR as u64, count * SECTOR as u64);
            self.push(slot, Op::Discard, DescChain { descs: vec![] }, at, 0, span);
        }
        Ok(())
    }

    fn dvd_command(&mut self, ram: &Ram, slot: u32, c: &Command, table: &Table) -> Result<()> {
        match c.code() {
            0xa1 => return self.data_in(ram, slot, table, &identify_dvd()),
            0xa0 => (),
            0xef | 0xe0..=0xe3 | 0xe6 => return self.finish(ram, slot, Kind::Dma, 0, 0),
            0xe5 => return self.finish(ram, slot, Kind::Dma, 0xff, 0),
            0x08 => {
                self.introduce();
                return self.finish(ram, slot, Kind::Dma, 0, 0);
            }
            code => {
                // It refuses to be a disk, but says what it is.
                if matches!(code, 0xec | 0x20) {
                    self.introduce();
                }
                return self.finish(ram, slot, Kind::Dma, 0, ABORTED);
            }
        }
        let cdb = ram.read(table.address + 0x40)?;
        let regs = &mut self.regs;
        let reply = cdrom::command(&cdb, self.sectors as u32, &mut regs.sense, &mut regs.tray);
        tracing::trace!(slot, command = ?&cdb[..12], ?reply, "DVD");
        self.start(slot, Kind::Packet, 0);
        match reply {
            Reply::Data(data) => {
                let chain = table.chain(ram, data.len(), true)?;
                let bytes = chain.write_all(ram, &data)?;
                self.jobs[slot as usize].as_mut().unwrap().bytes = bytes;
                self.finish(ram, slot, Kind::Packet, 0, 0)?;
                if std::mem::take(&mut self.regs.tray.eject)
                    && let Some(link) = &self.link
                    && let Some((_, number)) = self.disc.take()
                {
                    let _ = link.ejected.send(number);
                    self.remove(ram)?;
                }
                Ok(())
            }
            Reply::Error(sense) => self.finish(ram, slot, Kind::Packet, 0, sense.0 << 4),
            Reply::Read { count: 0, .. } => self.finish(ram, slot, Kind::Packet, 0, 0),
            Reply::Read { sector, count } => {
                let len = count as usize * cdrom::SECTOR;
                let chain = table.chain(ram, len, true)?;
                ensure!(length(&chain) == len, "no room for the data");
                let at = u64::from(sector) * cdrom::SECTOR as u64;
                self.push(slot, Op::Read, chain, at, len, 0);
                Ok(())
            }
        }
    }

    /// Answer a command that asks for a block of information.
    fn data_in(&mut self, ram: &Ram, slot: u32, table: &Table, data: &[u8; 512]) -> Result<()> {
        self.start(slot, Kind::Pio, 0);
        let bytes = table.chain(ram, data.len(), true)?.write_all(ram, data)?;
        self.jobs[slot as usize].as_mut().unwrap().bytes = bytes;
        self.finish(ram, slot, Kind::Pio, 0, 0)
    }

    fn start(&mut self, slot: u32, kind: Kind, lba: u64) {
        self.jobs[slot as usize] = Some(Job {
            kind,
            parts: 0,
            bytes: 0,
            failed: false,
            lba,
        });
    }

    /// Queue work for this command, in parts that each fit in one batch.
    fn push(&mut self, slot: u32, op: Op, chain: DescChain, at: u64, len: usize, span: u64) {
        let job = self.jobs[slot as usize].as_mut().expect("command started");
        for done in (0..len.max(1)).step_by(MAX_IO) {
            let part = MAX_IO.min(len - done);
            let request = Request {
                head: slot as u16,
                chain: DescChain {
                    descs: chain.part(op == Op::Read, done, part).collect(),
                },
                offset: at + done as u64,
                len: part,
                span,
                status: 0,
                more: false,
            };
            job.parts += 1;
            self.queue.push_back((op, request));
        }
    }

    /// Hand as much as possible to the worker.
    fn dispatch(&mut self, ram: &Ram) -> Result<()> {
        while !self.queue.is_empty() && self.in_flight < CHANNEL_CAPACITY {
            let backend = self.backend.as_mut().context("disk worker closed")?;
            let mut batch = self.pool.pop().unwrap_or_else(Batch::new);
            batch.generation = self.generation;
            batch.op = self.queue[0].0;
            let several = batch.op == Op::Write && backend.batch_writes();
            let mut bytes = 0;
            while let Some((_, request)) = self.queue.pop_front_if(|(op, request)| {
                let first = batch.requests.is_empty();
                self.payload + bytes + request.len <= IN_FLIGHT_BYTES
                    && (first
                        || several
                            && *op == Op::Write
                            && batch.requests.len() < BATCH_COUNT
                            && self.in_flight + batch.requests.len() < CHANNEL_CAPACITY
                            && bytes + request.len <= BATCH_BYTES)
            }) {
                bytes += request.len;
                batch.requests.push(request);
            }
            if batch.requests.is_empty() {
                self.pool.push(batch);
                break;
            }
            batch.data.resize(bytes, 0);
            if batch.op == Op::Write {
                let mut dest = &mut batch.data[..];
                for request in &batch.requests {
                    request.chain.read_into(ram, 0, &mut dest[..request.len])?;
                    dest = &mut dest[request.len..];
                }
            }
            let count = batch.requests.len();
            backend.submit(batch)?;
            self.in_flight += count;
            self.payload += bytes;
        }
        Ok(())
    }

    /// Take what the worker has finished. Returns whether there was anything.
    fn poll(&mut self, ram: &Ram) -> bool {
        let mut any = false;
        while let Some(batch) = self.backend.as_mut().and_then(|b| b.try_recv()) {
            any = true;
            self.in_flight -= batch.requests.len();
            self.payload -= batch.data.len();
            if let Err(error) = self.complete(ram, batch).and_then(|()| self.dispatch(ram)) {
                self.lost(&error);
            }
        }
        any
    }

    fn complete(&mut self, ram: &Ram, mut batch: Batch) -> Result<()> {
        if batch.generation == self.generation {
            for request in &batch.requests {
                let slot = u32::from(request.head);
                let failed = request.status != 0;
                let mut written = 0;
                if batch.op == Op::Read && !failed {
                    self.patch(request.offset, &mut batch.data);
                    written = request.chain.write_all(ram, &batch.data)?;
                }
                let job = self.jobs[slot as usize]
                    .as_mut()
                    .context("no such command")?;
                job.bytes += if batch.op == Op::Write {
                    request.len
                } else {
                    written
                };
                job.failed |= failed;
                // Less only if the guest uses a slot again too early.
                job.parts = job.parts.saturating_sub(1);
                if job.parts > 0 {
                    continue;
                }
                let (kind, failed) = (job.kind, job.failed);
                let error = match (failed, kind) {
                    (false, _) => 0,
                    (true, Kind::Packet) => {
                        self.regs.sense = cdrom::UNREADABLE;
                        cdrom::UNREADABLE.0 << 4
                    }
                    (true, _) => UNCORRECTABLE,
                };
                self.finish(ram, slot, kind, 0, error)?;
            }
        }
        if self.pool.len() < POOL_SIZE && batch.data.capacity() <= BATCH_BYTES {
            batch.requests.clear();
            self.pool.push(batch);
        }
        Ok(())
    }

    /// Replace the bytes of the ISO that BlueVM changes.
    fn patch(&self, at: u64, data: &mut [u8]) {
        for (start, bytes) in self.dvd.iter().flatten() {
            let end = at + data.len() as u64;
            let from = at.max(*start);
            let to = end.min(start + bytes.len() as u64);
            if from < to {
                let source = (from - start) as usize..(to - start) as usize;
                data[(from - at) as usize..(to - at) as usize].copy_from_slice(&bytes[source]);
            }
        }
    }

    /// Tell the guest that a command is complete, or why it failed.
    fn finish(&mut self, ram: &Ram, slot: u32, kind: Kind, count: u16, error: u8) -> Result<()> {
        let job = self.jobs[slot as usize].take();
        let (bytes, lba) = job.map_or((0, 0), |job| (job.bytes, job.lba));
        let status = READY | if error != 0 { FAILED } else { 0 };
        self.regs.task = u32::from(error) << 8 | u32::from(status);
        if error != 0 {
            tracing::debug!(slot, ?kind, error, lba, "SATA command failed");
            self.regs.halted = true;
            self.regs.status |= COMMAND_FAILED;
        }
        if kind == Kind::Queued {
            let mut done = 0;
            if error == 0 {
                done = 1 << slot;
            } else {
                self.regs.failed = Some((slot as u8, lba));
            }
            let mut message = [0; 8];
            message[..4].copy_from_slice(&[0xa1, 0x40, status & 0x77, error]);
            message[4..].copy_from_slice(&u32::to_le_bytes(done));
            self.send(ram, 0x58, &message)?;
            self.regs.active &= !done;
            self.regs.status |= BITS_RECEIVED;
            return Ok(());
        }
        let count = match kind {
            // The guest gets data, or the end of the command.
            Kind::Packet => 3,
            _ => count,
        };
        ram.put(
            self.regs.commands + 32 * u64::from(slot) + 4,
            &(bytes as u32).to_le_bytes(),
        )?;
        if kind == Kind::Pio {
            let mut message = [0; 20];
            message[..4].copy_from_slice(&[0x5f, 0x60, status, error]);
            message[15] = status;
            message[16..18].copy_from_slice(&(bytes as u16).to_le_bytes());
            self.send(ram, 0x20, &message)?;
            self.regs.status |= PIO_SETUP;
        }
        self.announce(ram, count)?;
        self.regs.status |= REGISTERS_RECEIVED;
        // A command that failed stays, so that the guest finds it.
        if error == 0 {
            self.regs.issued &= !(1 << slot);
            self.regs.accepted &= !(1 << slot);
        }
        Ok(())
    }

    /// Send the drive's registers to the guest.
    fn announce(&mut self, ram: &Ram, count: u16) -> Result<()> {
        let [status, error, ..] = self.regs.task.to_le_bytes();
        let mut message = [0; 20];
        message[..4].copy_from_slice(&[0x34, 0x40, status, error]);
        message[12..14].copy_from_slice(&count.to_le_bytes());
        if count == 0 && error == 1 {
            // The signature, as it follows a reset.
            let [count, low, mid, high] = self.regs.signature.to_le_bytes();
            message[4..7].copy_from_slice(&[low, mid, high]);
            message[12] = count;
        }
        self.send(ram, 0x40, &message)
    }

    /// Put a message where the guest receives them.
    fn send(&mut self, ram: &Ram, at: u64, message: &[u8]) -> Result<()> {
        if self.regs.command & RECEIVE != 0 {
            ram.put(self.regs.received + at, message)?;
        }
        Ok(())
    }

    /// Pages that describe the disk's errors. Page 0 lists the others.
    fn log(&self, page: u8) -> Option<[u8; 512]> {
        let mut data = [0; 512];
        match page {
            0 => {
                data[0] = 1;
                data[2 * 0x10] = 1;
            }
            0x10 => {
                let Some((slot, lba)) = self.regs.failed else {
                    data[0] = 0x80;
                    return Some(data);
                };
                let [status, error, ..] = self.regs.task.to_le_bytes();
                data[..4].copy_from_slice(&[slot, 0, status, error]);
                let at = lba.to_le_bytes();
                data[4..7].copy_from_slice(&at[..3]);
                data[7] = 0x40;
                data[8..11].copy_from_slice(&at[3..6]);
                data[511] = data.iter().fold(0u8, |sum, b| sum.wrapping_sub(*b));
            }
            _ => return None,
        }
        Some(data)
    }

    fn identify_disk(&self) -> [u8; 512] {
        let total = self.sectors;
        let mut words = [0u16; 256];
        describe(&mut words, "BlueVM system disk");
        let short = total.min(0x0fff_ffff) as u32;
        for (at, value) in [
            (0, 0x0040),
            (1, 16383), // a geometry for large disks
            (3, 16),
            (6, 63),
            (47, 0x8010),
            (49, 0x0b00), // DMA, sector numbers, and it never waits
            (50, 0x4000),
            (53, 0b110), // words 64 to 70 and 88
            (59, 0x0110),
            (60, short as u16),
            (61, (short >> 16) as u16),
            (63, 7),
            (64, 3),
            (65, 120),
            (66, 120),
            (67, 120),
            (68, 120),
            (75, SLOTS as u16 - 1),
            (76, 0x010e), // queued commands, 1.5 to 6 Gbit/s
            (77, 0x0006),
            (78, 0),
            (82, 0x4020), // write cache
            (83, 0x7400), // flushes, 48-bit sector numbers
            (84, 0x4160), // logs, world wide name, sure writes
            (85, 0x4020),
            (86, 0xb400),
            (87, 0x4160),
            (88, 0x207f),
            (100, total as u16),
            (101, (total >> 16) as u16),
            (102, (total >> 32) as u16),
            (105, TRIM_BLOCKS as u16),
            (106, 0x6003), // eight sectors belong together
            (108, 0x5000), // world wide name
            (109, 0x0000),
            (110, 0x626c),
            (111, 0x7565),
            (119, 0x4000),
            (120, 0x4000),
            (169, 1), // trim
            (217, 1), // it does not rotate
            (222, 0x101e),
        ] {
            words[at] = value;
        }
        bytes(&words)
    }
}

fn describe(words: &mut [u16; 256], model: &str) {
    words[20] = 3;
    words[21] = 512;
    let mut text = |at: usize, len: usize, text: &str| {
        let padded = format!("{text:<width$}", width = 2 * len);
        for (word, pair) in words[at..at + len]
            .iter_mut()
            .zip(padded.as_bytes().chunks(2))
        {
            *word = u16::from_be_bytes([pair[0], pair[1]]);
        }
    };
    text(10, 10, "BLUEVM0001");
    text(23, 4, "1.0");
    text(27, 20, model);
    words[80] = 0x01f0; // ATA/ATAPI-4 to ATA8-ACS
}

fn identify_dvd() -> [u8; 512] {
    let mut words = [0u16; 256];
    describe(&mut words, "BlueVM DVD-ROM");
    for (at, value) in [
        (0, 0x85c0),  // removable, packets of 12 bytes
        (49, 0x0b00), // as for the disk
        (50, 0x4000),
        (53, 0b110),
        (63, 7),
        (64, 3),
        (65, 120),
        (66, 120),
        (67, 120),
        (68, 120),
        (76, 0x000e),
        (77, 0x0006),
        (82, 0x4010), // packets
        (83, 0x4000),
        (84, 0x4000),
        (85, 0x4010),
        (87, 0x4000),
        (88, 0x207f),
        (222, 0x101e),
    ] {
        words[at] = value;
    }
    bytes(&words)
}

fn bytes(words: &[u16; 256]) -> [u8; 512] {
    let mut data = [0; 512];
    for (to, word) in data.as_chunks_mut::<2>().0.iter_mut().zip(words) {
        *to = word.to_le_bytes();
    }
    data
}

impl Ahci {
    /// A controller with a system disk, a drive whose disc can change, and
    /// drives with fixed discs. The DVD drives can replace a few bytes of their
    /// ISOs.
    pub fn new(
        slot: u8,
        disk: Disk,
        tray: Option<disc::Tray>,
        dvds: Vec<(File, Vec<Patch>)>,
        flush: FlushPolicy,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Self> {
        let sectors = disk.capacity() / SECTOR as u64;
        let backend = AsyncBackend::spawn(disk, false, flush, wake.clone())?;
        let mut ports = vec![Port::new(None, sectors, Some(Box::new(backend)))];
        if let Some(tray) = tray {
            ports.push(Port::with_tray(tray, wake.clone())?);
        }
        for (file, patches) in dvds {
            let (sectors, backend) = disc::open_dvd(file, wake.clone())?;
            ports.push(Port::new(Some(patches), sectors.into(), Some(backend)));
        }
        Ok(Self::with_ports(slot, ports))
    }

    fn tray(&self) -> Option<usize> {
        self.ports.iter().position(|port| port.link.is_some())
    }

    fn with_ports(slot: u8, ports: Vec<Port>) -> Self {
        // AHCI, SATA, storage. The address of the window is in the last register.
        Self {
            function: Function::new(slot, 0x2922_8086, [1, 6, 1], 0x24, WINDOW),
            control: 0,
            ports,
        }
    }

    pub fn config(&mut self, offset: usize, width: u8, write: Option<u32>) -> u32 {
        self.function.access(offset, width, write)
    }

    /// Offset of this address in the registers.
    pub fn offset(&self, gpa: u64, len: usize) -> Option<usize> {
        self.function.offset(gpa, len)
    }

    fn pending(&self) -> u32 {
        let ports = self.ports.iter().enumerate();
        ports
            .filter(|(_, port)| port.interrupts() & port.regs.enabled != 0)
            .fold(0, |bits, (i, _)| bits | 1 << i)
    }

    fn interrupts(&self) -> bool {
        self.control & CONTROL_INTERRUPTS != 0 && self.pending() != 0
    }

    /// Send a message for everything that is pending.
    fn notify(&self, sink: &dyn InterruptSink) {
        if self.interrupts() {
            self.function.notify(sink);
        }
    }

    pub fn irq_line(&self) -> u8 {
        self.function.irq_line()
    }

    pub fn intx_asserted(&self) -> bool {
        self.function.uses_intx() && self.interrupts()
    }

    fn read(&self, at: usize) -> u32 {
        match at {
            0x00 => CAPABILITIES | (self.ports.len() - 1) as u32,
            0x04 => self.control | CONTROL_AHCI,
            0x08 => self.pending(),
            0x0c => (1 << self.ports.len()) - 1,
            0x10 => 0x0001_0301, // version 1.3.1
            _ => at
                .checked_sub(PORTS)
                .and_then(|at| Some(self.ports.get(at / PORT_SIZE)?.read(at % PORT_SIZE)))
                .unwrap_or(0),
        }
    }

    fn write(&mut self, ram: &Ram, at: usize, value: u32) {
        if at == 4 {
            self.control = value & CONTROL_INTERRUPTS;
            if value & CONTROL_RESET != 0 {
                self.control = 0;
                self.ports.iter_mut().for_each(Port::reset);
            }
        } else if let Some(at) = at.checked_sub(PORTS)
            && let Some(port) = self.ports.get_mut(at / PORT_SIZE)
        {
            port.write(ram, at % PORT_SIZE, value);
        }
    }

    pub fn mmio(
        &mut self,
        ram: &Ram,
        at: usize,
        data: &mut [u8],
        write: bool,
        sink: &dyn InterruptSink,
    ) {
        if !write {
            for (at, byte) in (at..).zip(data) {
                *byte = self.read(at & !3).to_le_bytes()[at & 3];
            }
        } else if at.is_multiple_of(4) && data.len().is_multiple_of(4) {
            for (at, value) in (at..).step_by(4).zip(data.as_chunks::<4>().0) {
                self.write(ram, at, u32::from_le_bytes(*value));
            }
            self.notify(sink);
        }
    }

    pub fn poll(&mut self, ram: &Ram, sink: &dyn InterruptSink) {
        let mut any = false;
        for port in &mut self.ports {
            any |= port.poll(ram);
            any |= port.link.is_some()
                && disc::handle(port, |port| port.link.as_ref().unwrap(), ram).unwrap_or_else(
                    |error| {
                        port.lost(&error);
                        true
                    },
                );
        }
        if any {
            self.notify(sink);
        }
    }

    /// Whether every command that the guest issued has completed.
    pub fn idle(&self) -> bool {
        self.ports.iter().all(Port::idle)
    }

    /// Make completed writes durable. The disk must be idle.
    pub fn sync(&mut self) -> Result<()> {
        ensure!(self.idle(), "disk is busy");
        let backend = self.ports[0].backend.as_mut();
        let backend = backend.context("disk worker closed")?;
        backend.submit(Batch::sync())?;
        let done = backend.recv()?;
        ensure!(done.requests[0].status == 0, "could not flush the disk");
        Ok(())
    }

    pub fn save(&self) -> SavedAhci {
        SavedAhci {
            config: self.function.config,
            control: self.control,
            ports: self
                .ports
                .iter()
                .map(|port| (port.regs.clone(), port.sectors))
                .collect(),
            tray: self.tray().map(|i| {
                let disc = self.ports[i].disc.as_ref();
                (i, disc.map(|(id, _)| id.clone()))
            }),
        }
    }

    pub fn restore(&mut self, saved: SavedAhci) -> Result<()> {
        let tray = self.tray();
        ensure!(
            saved.ports.len() == self.ports.len()
                && saved.tray.as_ref().map(|(i, _)| *i) == tray
                && (0..)
                    .zip(&saved.ports)
                    .zip(&self.ports)
                    .all(|((i, saved), port)| Some(i) == tray || saved.1 == port.sectors),
            "saved disk mismatch"
        );
        self.function.config = saved.config;
        self.control = saved.control;
        for (port, (regs, _)) in self.ports.iter_mut().zip(saved.ports) {
            port.regs = regs;
        }
        if let Some((i, before)) = saved.tray {
            let port = &mut self.ports[i];
            let now = port.disc.as_ref().map(|(id, _)| id);
            port.regs.tray.compare(before.as_ref(), now);
        }
        Ok(())
    }

    /// Close the disk, but keep everything that the guest knows about it. The
    /// disk must be idle and gets no commands until `attach`.
    pub fn detach(&mut self) -> Result<()> {
        ensure!(self.idle(), "disk is busy");
        let backend = self.ports[0].backend.take();
        backend.context("disk worker closed")?.close()
    }

    /// Continue with a disk that has the same contents.
    pub fn attach(
        &mut self,
        disk: Disk,
        flush: FlushPolicy,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<()> {
        let port = &mut self.ports[0];
        ensure!(
            port.backend.is_none() && disk.capacity() / SECTOR as u64 == port.sectors,
            "disk mismatch"
        );
        port.backend = Some(Box::new(AsyncBackend::spawn(disk, false, flush, wake)?));
        Ok(())
    }

    pub fn close(self) -> Result<()> {
        let mut ports = self.ports.into_iter();
        let disk = ports.next().and_then(|port| port.backend);
        for backend in ports.filter_map(|port| port.backend) {
            let _ = backend.close();
        }
        disk.map_or(Ok(()), |disk| disk.close())
    }
}
