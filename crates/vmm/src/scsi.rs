//! Modern Virtio 1.0 SCSI controller (`1af4:1048`) with a single DVD drive, whose
//! disc can change. A drive on a SATA controller would hold up each boot of a
//! Linux guest: Linux waits for the connection, and it interrupts the whole port
//! for about 40 ms to find out why a command failed. An empty drive fails often.
use crate::{
    cdrom::{self, NO_DISC, Reply, Sense, UNREADABLE},
    disc::{self, Disc, DiscId, Drive, Link},
    ioapic::InterruptSink,
    machine::Ram,
    pci::extract,
    state::saved,
    storage::{Batch, BlockBackend, MAX_IO, Op, Request},
    virtio::{
        DRIVER_OK, DescChain, DeviceSpec, FAILED, FEATURES_OK, NEEDS_RESET, NO_VECTOR, PciCore,
        PciStep, Ring, VIRTIO_F_VERSION_1, VIRTIO_RING_F_INDIRECT_DESC,
    },
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{collections::VecDeque, sync::Arc, thread};

const OFFERED: u64 = VIRTIO_F_VERSION_1 | VIRTIO_RING_F_INDIRECT_DESC;
const MAX_QUEUE: u16 = 128;
const QUEUES: usize = 3;
const CONTROL: usize = 0;
/// Has buffers for events, but the guest finds out about discs by asking.
const REQUESTS: usize = 2;

const NOTIFY: usize = 56;
const ISR: usize = 64;
const DEVICE: usize = 68;
const DEVICE_LEN: usize = 36;

/// Commands that the worker has at the same time.
const MAX_IN_FLIGHT: usize = 16;
const SEGMENTS: u32 = MAX_QUEUE as u32 - 2;
const REQUEST_LEN: usize = 51;
const CDB_AT: usize = 19;
const RESPONSE_LEN: usize = 108;
const SENSE_AT: usize = 12;

const CHECK_CONDITION: u8 = 2;
const RESPONSE_ABORTED: u8 = 2;
const RESPONSE_BAD_TARGET: u8 = 3;
const FUNCTION_SUCCEEDED: u8 = 10;

#[cfg(test)]
#[path = "scsi_tests.rs"]
mod tests;

/// What the guest gets besides data: the kind of response, and the status of the
/// command.
enum Status {
    Good,
    Failed(Sense),
    Response(u8),
}

/// A command that waits for the worker.
struct Job {
    head: u16,
    chain: DescChain,
}

struct Transport {
    feature_select: u32,
    driver_select: u32,
    features: u64,
    status: u8,
    isr: u8,
    selected: u16,
    /// Each with its used index.
    queues: [(Ring, u16); QUEUES],
    tray: cdrom::Tray,
    link: Link,
    /// The disc, its number and its sectors.
    disc: Option<(DiscId, u64, u32)>,
    backend: Option<Box<dyn BlockBackend>>,
    /// In the order in which the worker has them.
    jobs: VecDeque<Job>,
    generation: u64,
    in_flight: usize,
}

saved! {
    struct Fields of Transport {
        feature_select: u32,
        driver_select: u32,
        features: u64,
        status: u8,
        isr: u8,
        selected: u16,
    }
}

#[derive(Serialize, Deserialize)]
pub struct SavedScsi {
    pci: PciCore,
    fields: Fields,
    queues: Vec<(Ring, u16)>,
    tray: cdrom::Tray,
    disc: Option<DiscId>,
}

impl Drive for Transport {
    fn tray(&mut self) -> &mut cdrom::Tray {
        &mut self.tray
    }

    fn has_disc(&self) -> bool {
        self.disc.is_some()
    }

    fn load(&mut self, disc: Disc, wake: Arc<dyn Fn() + Send + Sync>) -> Result<()> {
        ensure!(self.disc.is_none(), "there is another disc in the drive");
        let (sectors, backend) = disc::open_dvd(disc.file, wake)?;
        self.backend = Some(backend);
        self.disc = Some((disc.id, disc.number, sectors));
        Ok(())
    }

    fn remove(&mut self, ram: &Ram) -> Result<()> {
        self.disc = None;
        if let Some(backend) = self.backend.take() {
            // It may wait for a network drive that is gone.
            thread::spawn(move || backend.close());
        }
        self.tray.remove();
        self.in_flight = 0;
        self.fail_all(ram, &Status::Failed(NO_DISC))
    }
}

impl Transport {
    fn new(link: Link) -> Self {
        Self {
            feature_select: 0,
            driver_select: 0,
            features: 0,
            status: 0,
            isr: 0,
            selected: 0,
            queues: [(Ring::new(MAX_QUEUE), 0); QUEUES],
            tray: cdrom::Tray::default(),
            link,
            disc: None,
            backend: None,
            jobs: VecDeque::new(),
            generation: 0,
            in_flight: 0,
        }
    }

    fn reset(&mut self) {
        self.feature_select = 0;
        self.driver_select = 0;
        self.features = 0;
        self.status = 0;
        self.isr = 0;
        self.selected = 0;
        self.queues = [(Ring::new(MAX_QUEUE), 0); QUEUES];
        self.tray.locked = false;
        // The worker can still finish what it has.
        self.generation = self.generation.wrapping_add(1);
        self.jobs.clear();
    }

    fn enabled(&self) -> bool {
        self.status & (DRIVER_OK | FEATURES_OK | NEEDS_RESET | FAILED) == DRIVER_OK | FEATURES_OK
    }

    fn sectors(&self) -> u32 {
        self.disc.as_ref().map_or(0, |(_, _, sectors)| *sectors)
    }

    fn device_config() -> [u8; DEVICE_LEN] {
        let mut config = [0; DEVICE_LEN];
        let values = [
            1, // queues for commands
            SEGMENTS,
            (MAX_IO / 512) as u32,
            MAX_IN_FLIGHT as u32,
            16, // size of an event
            96, // size of the sense data
            32, // size of a command
        ];
        // Advertise max_target=1 and max_lun=1 so BSD SCSI scanners using
        // exclusive bounds (`< max`) still probe (target 0, lun 0).
        // `execute()` returns RESPONSE_BAD_TARGET for anything besides (0, 0).
        for (i, value) in values.into_iter().enumerate() {
            config[4 * i..][..4].copy_from_slice(&value.to_le_bytes());
        }
        config[28..30].copy_from_slice(&0u16.to_le_bytes()); // max_channel
        config[30..32].copy_from_slice(&1u16.to_le_bytes()); // max_target
        config[32..36].copy_from_slice(&1u32.to_le_bytes()); // max_lun
        config
    }

    fn complete(&mut self, ram: &Ram, queue: usize, head: u16, written: usize) -> Result<bool> {
        let (ring, used) = &mut self.queues[queue];
        ring.push_used(ram, used, head, written as u32)
    }

    /// Finish a command whose data, if any, is already in place.
    fn finish(&mut self, ram: &Ram, job: &Job, data: usize, status: &Status) -> Result<bool> {
        let mut response = [0; RESPONSE_LEN];
        let room = job.chain.writable_len() - RESPONSE_LEN;
        response[4..8].copy_from_slice(&((room - data) as u32).to_le_bytes());
        match status {
            Status::Good => (),
            Status::Failed(Sense(key, code, qualifier)) => {
                response[0] = 18;
                response[10] = CHECK_CONDITION;
                let sense = &mut response[SENSE_AT..];
                (sense[0], sense[2], sense[7]) = (0x70, *key, 10);
                (sense[12], sense[13]) = (*code, *qualifier);
            }
            Status::Response(response_code) => response[11] = *response_code,
        }
        job.chain.write_all(ram, &response)?;
        self.complete(ram, REQUESTS, job.head, RESPONSE_LEN + data)
    }

    /// End everything that waits for the worker. Nobody sees its data any more.
    fn fail_all(&mut self, ram: &Ram, status: &Status) -> Result<()> {
        self.generation = self.generation.wrapping_add(1);
        for job in std::mem::take(&mut self.jobs) {
            self.finish(ram, &job, 0, status)?;
        }
        Ok(())
    }

    /// Take the commands that the worker has room for.
    fn process(&mut self, ram: &Ram) -> Result<bool> {
        let mut notify = false;
        while self.enabled() && self.in_flight < MAX_IN_FLIGHT {
            let ring = &mut self.queues[REQUESTS].0;
            let Some(head) = ring.next_head(ram)? else {
                break;
            };
            let chain = ring.chain(ram, head, MAX_IO + 4096)?;
            ensure!(
                chain.has_write_after_read()
                    && chain.readable_len() >= REQUEST_LEN
                    && chain.writable_len() >= RESPONSE_LEN,
                "bad SCSI request"
            );
            ring.advance();
            notify |= self.execute(ram, Job { head, chain })?;
        }
        Ok(notify)
    }

    /// Returns whether the guest wants to know that the command is complete.
    fn execute(&mut self, ram: &Ram, job: Job) -> Result<bool> {
        let mut request = [0; REQUEST_LEN];
        job.chain.read_into(ram, 0, &mut request)?;
        // Only target 0 with unit 0 exists.
        if request[0] != 1 || request[1] != 0 || (request[2] & 0x3f, request[3]) != (0, 0) {
            return self.finish(ram, &job, 0, &Status::Response(RESPONSE_BAD_TARGET));
        }
        let cdb = request[CDB_AT..][..16].try_into()?;
        let sectors = self.sectors();
        let reply = command(&cdb, sectors, &mut self.tray);
        tracing::trace!(command = ?&cdb[..12], ?reply, "DVD");
        let room = job.chain.writable_len() - RESPONSE_LEN;
        match reply {
            Reply::Error(sense) => self.finish(ram, &job, 0, &Status::Failed(sense)),
            Reply::Data(mut data) => {
                data.truncate(room);
                self.put(ram, &job.chain, &data)?;
                let mut notify = self.finish(ram, &job, data.len(), &Status::Good)?;
                if std::mem::take(&mut self.tray.eject)
                    && let Some((_, number, _)) = self.disc
                {
                    let _ = self.link.ejected.send(number);
                    self.remove(ram)?;
                    notify = true;
                }
                Ok(notify)
            }
            Reply::Read { count: 0, .. } => self.finish(ram, &job, 0, &Status::Good),
            Reply::Read { sector, count } => {
                let len = count as usize * cdrom::SECTOR;
                ensure!(len <= room && len <= MAX_IO, "no room for the data");
                let backend = self.backend.as_mut().context("DVD worker closed")?;
                backend.submit(Batch {
                    generation: self.generation,
                    op: Op::Read,
                    requests: vec![Request {
                        head: job.head,
                        chain: DescChain { descs: Vec::new() },
                        offset: u64::from(sector) * cdrom::SECTOR as u64,
                        len,
                        span: 0,
                        status: 0,
                        more: false,
                    }],
                    data: vec![0; len],
                    ..Batch::new()
                })?;
                self.in_flight += 1;
                self.jobs.push_back(job);
                Ok(false)
            }
        }
    }

    fn put(&self, ram: &Ram, chain: &DescChain, data: &[u8]) -> Result<()> {
        let descs = chain.part(true, RESPONSE_LEN, data.len()).collect();
        DescChain { descs }.write_all(ram, data)?;
        Ok(())
    }

    /// Requests to abort commands or to reset the drive.
    fn control(&mut self, ram: &Ram) -> Result<bool> {
        let mut notify = false;
        while self.enabled()
            && let Some(head) = self.queues[CONTROL].0.next_head(ram)?
        {
            let ring = &mut self.queues[CONTROL].0;
            let chain = ring.chain(ram, head, 4096)?;
            ring.advance();
            let mut kind = [0; 4];
            chain.read_into(ram, 0, &mut kind)?;
            let mut response = vec![0; chain.writable_len()];
            let last = response.last_mut().context("bad SCSI control request")?;
            // The other kinds ask about events, of which there are none.
            if u32::from_le_bytes(kind) == 0 {
                self.fail_all(ram, &Status::Response(RESPONSE_ABORTED))?;
                *last = FUNCTION_SUCCEEDED;
            }
            let written = chain.write_all(ram, &response)?;
            notify |= self.complete(ram, CONTROL, head, written)?;
        }
        Ok(notify)
    }

    fn poll(&mut self, pci: &mut PciCore, ram: &Ram, sink: &dyn InterruptSink) -> Result<()> {
        let mut notify = false;
        while let Some(batch) = self.backend.as_mut().and_then(|b| b.try_recv()) {
            self.in_flight -= 1;
            if batch.generation == self.generation
                && let Some(job) = self.jobs.pop_front()
            {
                notify |= if batch.requests[0].status == 0 {
                    self.put(ram, &job.chain, &batch.data)?;
                    self.finish(ram, &job, batch.data.len(), &Status::Good)?
                } else {
                    self.finish(ram, &job, 0, &Status::Failed(UNREADABLE))?
                };
            }
            notify |= self.process(ram)?;
        }
        if disc::handle(self, |drive| &drive.link, ram)? {
            notify |= self.enabled();
        }
        if notify {
            pci.signal_queue(REQUESTS, &mut self.isr, sink);
        }
        Ok(())
    }

    fn kick(
        &mut self,
        pci: &mut PciCore,
        ram: &Ram,
        queue: usize,
        sink: &dyn InterruptSink,
    ) -> Result<()> {
        let requests = match queue {
            // It ends commands before it answers.
            CONTROL if self.control(ram)? => {
                pci.signal_queue(CONTROL, &mut self.isr, sink);
                true
            }
            REQUESTS => self.process(ram)?,
            _ => false,
        };
        if requests {
            pci.signal_queue(REQUESTS, &mut self.isr, sink);
        }
        Ok(())
    }

    fn access(
        &mut self,
        pci: &mut PciCore,
        ram: &Ram,
        off: usize,
        width: u8,
        write: Option<u32>,
        sink: &dyn InterruptSink,
    ) -> Result<u32> {
        let selected = usize::from(self.selected);
        if let Some(v) = write {
            match (off, width) {
                (0, 4) => self.feature_select = v,
                (8, 4) => self.driver_select = v,
                (12, 4) if self.driver_select < 2 && self.status & FEATURES_OK == 0 => {
                    let shift = 32 * self.driver_select;
                    self.features = ((self.features & !(0xffff_ffffu64 << shift))
                        | (u64::from(v) << shift))
                        & OFFERED;
                }
                (16, 2) => {
                    pci.set_config_vector(v as u16);
                }
                (20, 1) if v == 0 => {
                    self.reset();
                    pci.reset_vectors();
                }
                (20, 1) => {
                    self.status = v as u8 | (self.status & NEEDS_RESET);
                    if (self.features & VIRTIO_F_VERSION_1) == 0 {
                        self.status &= !(FEATURES_OK | DRIVER_OK);
                    }
                }
                (22, 2) => self.selected = v as u16,
                (26, 2) if selected < QUEUES => {
                    pci.set_queue_vector(selected, v as u16);
                }
                (NOTIFY..ISR, 2) => self.kick(pci, ram, v as usize, sink)?,
                _ => {
                    if let Some((ring, _)) = self.queues.get_mut(selected)
                        && !ring.enabled
                    {
                        match (off, width) {
                            (24, 2) => ring.size = v as u16,
                            (28, 2) if v == 1 => ring.enable(ram)?,
                            (32 | 36 | 40 | 44 | 48 | 52, 4) => {
                                let addr = match off {
                                    32 | 36 => &mut ring.desc,
                                    40 | 44 => &mut ring.avail,
                                    _ => &mut ring.used,
                                };
                                let shift = 8 * (off % 8);
                                *addr =
                                    (*addr & !(0xffff_ffffu64 << shift)) | (u64::from(v) << shift);
                            }
                            _ => (),
                        }
                    }
                }
            }
            return Ok(0);
        }
        let ring = self.queues.get(selected).map(|(ring, _)| ring);
        Ok(match off {
            0 => self.feature_select,
            4 if self.feature_select < 2 => (OFFERED >> (32 * self.feature_select)) as u32,
            8 => self.driver_select,
            12 if self.driver_select < 2 => (self.features >> (32 * self.driver_select)) as u32,
            16 => u32::from(pci.config_vector),
            18 => QUEUES as u32,
            20 => u32::from(self.status),
            22 => u32::from(self.selected),
            24 => ring.map_or(0, |r| u32::from(r.size)),
            26 => {
                let vector = pci.queue_vectors.get(selected).copied();
                vector.unwrap_or(NO_VECTOR).into()
            }
            28 => ring.map_or(0, |r| u32::from(r.enabled)),
            30 => u32::from(self.selected),
            32 | 36 | 40 | 44 | 48 | 52 => ring.map_or(0, |r| {
                let addr = match off {
                    32 | 36 => r.desc,
                    40 | 44 => r.avail,
                    _ => r.used,
                };
                (addr >> (8 * (off % 8))) as u32
            }),
            ISR => u32::from(std::mem::take(&mut self.isr)),
            DEVICE.. => extract(&Self::device_config(), off - DEVICE, width),
            _ => 0,
        })
    }
}

/// The commands of the drive, and those that a real controller adds.
fn command(cdb: &[u8; 16], sectors: u32, tray: &mut cdrom::Tray) -> Reply {
    const INQUIRY: u8 = 0x12;
    const REPORT_LUNS: u8 = 0xa0;
    if cdb[0] == REPORT_LUNS {
        // One unit with number 0.
        let mut units = vec![0, 0, 0, 8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        let room = u32::from_be_bytes([cdb[6], cdb[7], cdb[8], cdb[9]]);
        units.truncate(room as usize);
        return Reply::Data(units);
    }
    // The reason comes with each error, so nobody has to ask for it.
    let mut reply = cdrom::command(cdb, sectors, &mut Sense::default(), tray);
    if let Reply::Data(data) = &mut reply
        && cdb[0] == INQUIRY
        && let Some(versions) = data.get_mut(2..4)
    {
        // SPC-3 instead of ATAPI.
        versions.copy_from_slice(&[5, 2]);
    }
    reply
}

pub struct Scsi {
    pci: PciCore,
    state: Transport,
}

impl Scsi {
    /// Create a virtio-scsi controller with a fixed, non-ejectable ISO CD-ROM.
    pub fn fixed(
        slot: u8,
        path: &std::path::Path,
        file: std::fs::File,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Self> {
        let (_, commands) = async_channel::bounded(1);
        let (ejected, _) = std::sync::mpsc::channel();
        let tray = disc::Tray {
            disc: Some(Disc::fixed(path, file)?),
            link: Link {
                commands,
                ejected,
                wake: wake.clone(),
            },
        };
        Self::new(slot, tray, wake)
    }

    pub fn new(slot: u8, tray: disc::Tray, wake: Arc<dyn Fn() + Send + Sync>) -> Result<Self> {
        let mut state = Transport::new(tray.link);
        if let Some(disc) = tray.disc {
            state.load(disc, wake)?;
        }
        let pci = PciCore::new(DeviceSpec {
            slot,
            device_id: 0x1048,
            subsystem_id: 0x0008,
            class: 1,
            subclass: 0,
            notify_off: NOTIFY,
            notify_len: (ISR - NOTIFY) as u8,
            isr_off: ISR,
            device_off: DEVICE,
            device_len: DEVICE_LEN as u8,
            num_queues: QUEUES,
            num_vectors: 1 + QUEUES,
        });
        Ok(Self { pci, state })
    }

    /// Whether every command that the guest announced has completed.
    pub fn idle(&self) -> bool {
        self.state.in_flight == 0
    }

    pub fn save(&self) -> SavedScsi {
        SavedScsi {
            pci: self.pci.clone(),
            fields: self.state.save_fields(),
            queues: self.state.queues.to_vec(),
            tray: self.state.tray.clone(),
            disc: self.state.disc.as_ref().map(|(id, _, _)| id.clone()),
        }
    }

    pub fn restore(&mut self, saved: SavedScsi, ram: &Ram) -> Result<()> {
        let state = &mut self.state;
        ensure!(saved.queues.len() == QUEUES, "saved DVD drive mismatch");
        self.pci.restore(saved.pci)?;
        state.load_fields(saved.fields);
        for ((ring, used), saved) in state.queues.iter_mut().zip(saved.queues) {
            ring.restore(saved.0, ram)?;
            *used = saved.1;
        }
        state.tray = saved.tray;
        let now = state.disc.as_ref().map(|(id, _, _)| id);
        state.tray.compare(saved.disc.as_ref(), now);
        Ok(())
    }

    pub fn close(self) -> Result<()> {
        self.state.backend.map_or(Ok(()), |backend| backend.close())
    }

    pub fn irq_line(&self) -> u8 {
        self.pci.irq_line()
    }

    pub fn intx_asserted(&self) -> bool {
        self.pci.intx_asserted(self.state.isr)
    }

    pub fn offset(&self, port: u16) -> Option<usize> {
        self.pci.bar0_offset(port)
    }

    pub fn bar1_offset(&self, gpa: u64, len: usize) -> Option<u64> {
        self.pci.bar1_offset(gpa, len)
    }

    pub fn mmio(&mut self, offset: u64, data: &mut [u8], write: bool, sink: &dyn InterruptSink) {
        self.pci.mmio(offset, data, write, sink);
    }

    pub fn poll(&mut self, ram: &Ram, sink: &dyn InterruptSink) {
        if let Err(error) = self.state.poll(&mut self.pci, ram, sink) {
            self.disable(&error, sink);
        }
    }

    fn disable(&mut self, error: &anyhow::Error, sink: &dyn InterruptSink) {
        tracing::warn!(%error, "disabling invalid virtio-scsi queue");
        self.state.status |= NEEDS_RESET;
        self.pci.signal_config(&mut self.state.isr, sink);
    }

    pub fn pci(
        &mut self,
        ram: &Ram,
        off: usize,
        width: u8,
        write: Option<u32>,
        sink: &dyn InterruptSink,
    ) -> u32 {
        match self.pci.pci_begin(off, width, write, sink) {
            PciStep::Done(v) => v,
            PciStep::Bar0 { offset, len, data } => {
                let value = self.io(ram, offset, len, data, sink);
                self.pci.pci_finish(off, width, write.is_some(), value)
            }
        }
    }

    pub fn io(
        &mut self,
        ram: &Ram,
        off: usize,
        width: u8,
        write: Option<u32>,
        sink: &dyn InterruptSink,
    ) -> u32 {
        let state = &mut self.state;
        state
            .access(&mut self.pci, ram, off, width, write, sink)
            .unwrap_or_else(|error| {
                self.disable(&error, sink);
                0
            })
    }
}
