//! Legacy PC peripherals, I/O APIC, and PCI bus protected by `Mutex<Board>`.
use crate::{
    Exit, Input,
    firmware::{Firmware, SavedFirmware},
    flash::Flash,
    fwcfg::FwCfg,
    ioapic::{self, InterruptSink, IoApic},
    machine::{Mappings, Ram},
    memory::MemoryReclaim,
    pci::{Pci, SavedPci, restore},
    question::Line,
    state::saved,
    tpm::Tpm,
    video::Video,
};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    collections::VecDeque,
    fs::File,
    io::Write,
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};
use windows_sys::Win32::System::SystemInformation::{GetLocalTime, GetSystemTime};

/// Time since the VM started, without the time it was suspended. Unlike an
/// `Instant` it can continue after the host has restarted.
struct Clock {
    base: Duration,
    since: Option<Instant>,
}
impl Clock {
    fn paused(base: Duration) -> Self {
        Self { base, since: None }
    }
    fn now(&self) -> Duration {
        self.base + self.since.map_or(Duration::ZERO, |s| s.elapsed())
    }
    fn pause(&mut self) {
        *self = Self::paused(self.now());
    }
    fn resume(&mut self) {
        self.since.get_or_insert_with(Instant::now);
    }
}

#[derive(Clone, Default, Serialize, Deserialize)]
struct Pic {
    base: u8,
    mask: u8,
    irr: u8,
    isr: u8,
    /// Level-triggered input lines currently asserted (kept asserted in `irr`
    /// while high so level-triggered PCI INTx re-triggers after EOI until the
    /// guest clears the device's ISR).
    #[serde(default)]
    level: u8,
    init: u8,
    read_isr: bool,
}
impl Pic {
    fn set_level(&mut self, n: u8, asserted: bool) {
        let bit = 1u8 << n;
        if asserted {
            self.level |= bit;
            self.irr |= bit;
        } else {
            self.level &= !bit;
            self.irr &= !bit;
        }
    }
    fn write(&mut self, data: bool, v: u8) {
        if !data {
            if v & 0x10 != 0 {
                self.init = 1;
                self.irr = self.level;
                self.isr = 0
            } else if v & 8 != 0 {
                if v & 2 != 0 {
                    self.read_isr = v & 1 != 0
                }
            } else if v & 0x20 != 0 {
                let irq = if v & 0x40 != 0 {
                    v & 7
                } else {
                    self.isr.trailing_zeros().min(7) as u8
                };
                self.isr &= !(1 << irq);
                self.irr |= self.level;
            }
        } else {
            match self.init {
                1 => {
                    self.base = v & 0xf8;
                    self.init = 2;
                }
                2 => self.init = 3,
                3 => self.init = 0,
                _ => self.mask = v,
            }
        }
    }
    fn read(&self, data: bool) -> u8 {
        if data {
            self.mask
        } else if self.read_isr {
            self.isr
        } else {
            self.irr
        }
    }
    fn next(&self) -> Option<u8> {
        let irq = (self.irr & !self.mask).trailing_zeros();
        (irq < self.isr.trailing_zeros()).then_some(irq as u8)
    }
    fn ack(&mut self, n: u8) -> u8 {
        self.irr &= !(1 << n);
        self.isr |= 1 << n;
        self.base + n
    }
}
#[derive(Clone, Default, Serialize, Deserialize)]
struct Pics([Pic; 2]);
impl Pics {
    fn raise(&mut self, n: u8) {
        self.0[(n / 8) as usize].irr |= 1 << (n % 8)
    }
    fn level_mask(&self) -> u16 {
        u16::from(self.0[0].level) | (u16::from(self.0[1].level) << 8)
    }
    fn set_level(&mut self, n: u8, asserted: bool) {
        if n < 16 && n != 2 {
            self.0[(n / 8) as usize].set_level(n % 8, asserted);
        }
    }
    fn next(&mut self) -> Option<u8> {
        let slave = self.0[1].next();
        if slave.is_some() {
            self.raise(2)
        } else {
            self.0[0].irr &= !4
        }
        match self.0[0].next() {
            Some(2) => slave.map(|n| n + 8),
            v => v,
        }
    }
    fn ack(&mut self, n: u8) -> u8 {
        if n >= 8 {
            self.0[0].ack(2);
            self.0[1].ack(n - 8)
        } else {
            self.0[0].ack(n)
        }
    }
}
#[derive(Clone, Default, Serialize, Deserialize)]
struct Pit {
    start: Option<Duration>,
    reload: u16,
    periodic: bool,
    write_high: bool,
    read_high: bool,
    latch: Option<u16>,
    mode: u8,
    /// The guest has not looked at channel 2 since it started it.
    #[serde(default)]
    unseen: bool,
    /// It has looked at it since the time was up.
    #[serde(default)]
    done: bool,
}
impl Pit {
    fn count(&self) -> u64 {
        if self.reload == 0 {
            65536
        } else {
            u64::from(self.reload)
        }
    }
    fn ticks(&self, now: Duration) -> u64 {
        self.start
            .map(|s| (now.saturating_sub(s).as_nanos() * 1193182 / 1000000000) as u64)
            .unwrap_or(0)
    }
    fn value(&self, now: Duration) -> u16 {
        (self.count() - self.ticks(now) % self.count()) as u16
    }
    fn control(&mut self, v: u8, now: Duration) {
        if v & 0x30 == 0 {
            self.latch = Some(self.value(now));
            self.read_high = false
        } else {
            self.mode = (v >> 4) & 3;
            self.periodic = matches!(v & 0xe, 4 | 6);
            self.read_high = self.mode == 2;
            self.write_high = self.read_high;
            self.start = None
        }
    }
    fn write(&mut self, v: u8, now: Duration) {
        if self.write_high {
            self.reload = (self.reload & 255) | (u16::from(v) << 8)
        } else {
            self.reload = u16::from(v)
        }
        if self.mode == 3 {
            self.write_high = !self.write_high
        }
        if !self.write_high || self.mode == 2 {
            self.start = Some(now);
            self.unseen = true;
            self.done = false
        }
    }
    /// Output of channel 2. Linux polls it to measure the processor clock, and
    /// reads the clock after it starts the channel and after each look but the
    /// last. The host can interrupt it at any time. So that no interruption is
    /// missing from its measurement, time starts with the first look, and the
    /// guest gets one more look when the time is up. Linux can only detect a
    /// measurement that took too long. Its clock would otherwise run too fast.
    fn output(&mut self, now: Duration) -> bool {
        if std::mem::take(&mut self.unseen) {
            self.start = Some(now)
        }
        let up = self.ticks(now) >= self.count();
        std::mem::replace(&mut self.done, up) && up
    }
    fn read(&mut self, now: Duration) -> u8 {
        let val = self.latch.unwrap_or_else(|| self.value(now));
        let byte = if self.read_high {
            (val >> 8) as u8
        } else {
            val as u8
        };
        if self.mode == 3 {
            self.read_high = !self.read_high
        }
        if !self.read_high {
            self.latch = None
        }
        byte
    }
    fn expired(&mut self, now: Duration) -> bool {
        if self.start.is_none() || self.ticks(now) < self.count() {
            return false;
        }
        if self.periodic {
            let periods = self.ticks(now) / self.count();
            self.start = self.start.and_then(|s| {
                s.checked_add(Duration::from_nanos(
                    periods * self.count() * 1_000_000_000 / 1_193_182,
                ))
            });
        } else {
            self.start = None
        }
        true
    }
}
#[derive(Clone, Default, Serialize, Deserialize)]
struct Ps2 {
    pending: u8,
    mode: u8,
    q: VecDeque<(bool, u8)>,
    mouse: bool,
    parameter: Option<bool>,
    buttons: u8,
    #[serde(default)]
    rate_pending: bool,
    #[serde(default)]
    rate_seq: [u8; 3],
    #[serde(default)]
    wheel: bool,
}
impl Ps2 {
    fn send(&mut self, aux: bool, bytes: &[u8]) {
        if self.q.len() < 2048 {
            self.q.extend(bytes.iter().map(|&b| (aux, b)))
        }
    }
    fn irq_line(&self) -> Option<u8> {
        let &(aux, _) = self.q.front()?;
        (self.mode & if aux { 2 } else { 1 } != 0).then_some(if aux { 12 } else { 1 })
    }
    fn command(&mut self, v: u8) {
        match v {
            0x20 => self.send(false, &[self.mode]),
            0xaa => self.send(false, &[0x55]),
            0xab | 0xa9 => self.send(false, &[0]),
            0xa7 => self.mode |= 32,
            0xa8 => self.mode &= !32,
            0xad => self.mode |= 16,
            0xae => self.mode &= !16,
            0xd0 => self.send(false, &[3]),
            _ => self.pending = v,
        }
    }
    fn data(&mut self, v: u8) {
        let aux = match std::mem::take(&mut self.pending) {
            0x60 => {
                self.mode = v;
                return;
            }
            0xd3 => {
                self.send(true, &[v]);
                return;
            }
            0xd1 => return,
            0xd4 => true,
            _ => false,
        };
        self.send(aux, &[0xfa]);
        if self.parameter == Some(aux) {
            self.parameter = None;
            if aux && std::mem::take(&mut self.rate_pending) {
                self.rate_seq.rotate_left(1);
                self.rate_seq[2] = v;
                if self.rate_seq == [200, 100, 80] {
                    self.wheel = true;
                }
            }
            return;
        }
        match (aux, v) {
            (true, 0xff) => {
                self.mouse = false;
                self.wheel = false;
                self.rate_seq = [0; 3];
                self.rate_pending = false;
                self.send(true, &[0xaa, 0])
            }
            (true, 0xf2) => self.send(true, &[if self.wheel { 3 } else { 0 }]),
            (true, 0xe9) => self.send(true, &[0, 2, 100]),
            (true, 0xf4) => self.mouse = true,
            (true, 0xf5) => self.mouse = false,
            (true, 0xf6) => {
                self.mouse = false;
                self.wheel = false;
                self.rate_seq = [0; 3];
                self.rate_pending = false;
            }
            (true, 0xf3) => {
                self.parameter = Some(true);
                self.rate_pending = true;
            }
            (false, 0xff) => self.send(false, &[0xaa]),
            (false, 0xf2) => self.send(false, &[0xab, 0x83]),
            (_, 0xf3 | 0xed | 0xe8 | 0xf0) => self.parameter = Some(aux),
            _ => (),
        }
    }
    fn motion(&mut self, dx: i16, dy: i16, buttons: u8, dz: i8) {
        if !self.mouse {
            return;
        }
        self.buttons = buttons & 7;
        let x = dx.clamp(-255, 255);
        let y = dy.saturating_neg().clamp(-255, 255);
        let hdr = 8 | self.buttons | if x < 0 { 16 } else { 0 } | if y < 0 { 32 } else { 0 };
        if self.wheel {
            let z = dz.saturating_neg().clamp(-8, 7) as u8;
            self.send(true, &[hdr, x as u8, y as u8, z]);
        } else {
            self.send(true, &[hdr, x as u8, y as u8]);
        }
    }
}
fn default_elcr() -> [u8; 2] {
    [0x00, 0x02] // IRQ 9 ACPI SCI level-triggered
}

pub struct Board {
    pub pci: Pci,
    firmware: Option<Firmware>,
    serial: File,
    /// The end of what the guest has written there.
    pub line: Line,
    uart: [u8; 8],
    divisor: [u8; 2],
    thre: bool,
    cmos: u8,
    rtc: [u8; 128],
    rtc_irqs: u8,
    rtc_next: Option<Duration>,
    pics: Pics,
    elcr: [u8; 2],
    ioapic: IoApic,
    sink: Arc<dyn InterruptSink>,
    pit: [Pit; 3],
    speaker: u8,
    ps: Ps2,
    clock: Clock,
    /// The clock chip shows local time, as Windows expects it.
    pub local_time: bool,
    pm_status: u16,
    pm_enable: u16,
    pub exit: Option<Exit>,
    /// News about `Input::Reclaim` when no guest agent device exists.
    pub reclaim_report: Option<crate::agent::Reclaim>,
    /// News about `Input::ReclaimMemory`.
    pub memory_report: Option<MemoryReclaim>,
}
saved! {
    struct Fields of Board {
        uart: [u8; 8],
        divisor: [u8; 2],
        thre: bool,
        cmos: u8,
        #[serde(with = "crate::state::array")]
        rtc: [u8; 128],
        #[serde(default)]
        rtc_irqs: u8,
        #[serde(default)]
        rtc_next: Option<Duration>,
        pics: Pics,
        #[serde(default = "default_elcr")]
        elcr: [u8; 2],
        ioapic: IoApic,
        pit: [Pit; 3],
        speaker: u8,
        ps: Ps2,
        pm_status: u16,
        pm_enable: u16,
    }
}
#[derive(Serialize, Deserialize)]
pub struct SavedBoard {
    clock: Duration,
    fields: Fields,
    pub pci: SavedPci,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    firmware: Option<SavedFirmware>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    line: Vec<u8>,
}
impl Board {
    pub fn new(pci: Pci, serial: File, sink: Arc<dyn InterruptSink>) -> Self {
        let mut rtc = [0; 128];
        rtc[0xa] = 0x26;
        rtc[0xb] = 2;
        rtc[0x14] = 2;
        Self {
            pci,
            firmware: None,
            serial,
            line: Line::default(),
            uart: [0; 8],
            divisor: [1, 0],
            thre: false,
            cmos: 0,
            rtc,
            rtc_irqs: 0,
            rtc_next: None,
            pics: Pics::default(),
            elcr: default_elcr(),
            ioapic: IoApic::default(),
            sink,
            pit: Default::default(),
            speaker: 0,
            ps: Ps2 {
                mode: 0x47,
                ..Default::default()
            },
            clock: Clock {
                base: Duration::ZERO,
                since: Some(Instant::now()),
            },
            local_time: false,
            pm_status: 0,
            pm_enable: 0,
            exit: None,
            reclaim_report: None,
            memory_report: None,
        }
    }

    /// Become the board of a VM with UEFI or legacy BIOS firmware.
    pub fn use_firmware(&mut self, firmware: Firmware, video: Option<Video>, ram: &Ram, cpus: u32) {
        if firmware.flash.is_none() {
            self.init_bios_cmos(ram.len, ram.low_limit, cpus);
        }
        self.firmware = Some(firmware);
        self.pci.use_q35(video, ram, &*self.sink);
    }

    fn init_bios_cmos(&mut self, ram_len: usize, low_limit: usize, cpus: u32) {
        let low = ram_len.min(low_limit);
        let high = ram_len - low;
        let put16 = |rtc: &mut [u8; 128], at: usize, val: u16| {
            let [lo, hi] = val.to_le_bytes();
            rtc[at] = lo;
            rtc[at + 1] = hi;
        };
        put16(&mut self.rtc, 0x15, 640); // base memory in KiB
        let ext_kib = (low.saturating_sub(1 << 20) >> 10).min(0xffff) as u16;
        put16(&mut self.rtc, 0x17, ext_kib);
        put16(&mut self.rtc, 0x30, ext_kib);
        let ext2_64k = (low.saturating_sub(16 << 20) >> 16) as u16;
        put16(&mut self.rtc, 0x34, ext2_64k);
        let high_64k = high >> 16;
        self.rtc[0x5b] = high_64k as u8;
        self.rtc[0x5c] = (high_64k >> 8) as u8;
        self.rtc[0x5d] = (high_64k >> 16) as u8;
        self.rtc[0x5f] = cpus.saturating_sub(1) as u8;
    }

    /// The memory that the guest can see now, if that can change at all.
    pub fn mappings(&self) -> Option<Mappings> {
        self.firmware.as_ref().map(|firmware| Mappings {
            vars: firmware.flash.as_ref().is_some_and(Flash::is_readable),
            video: self.pci.video.as_ref().and_then(Video::address),
        })
    }

    /// Read several bytes at once from a port that supports it.
    pub fn read_string(&mut self, port: u16, data: &mut [u8]) -> bool {
        match &mut self.firmware {
            Some(firmware) if port == crate::fwcfg::DATA => {
                firmware.config.read(data);
                true
            }
            _ => false,
        }
    }

    /// The variables of the firmware and the TPM are in these files from now
    /// on.
    pub fn move_firmware(&mut self, vars: &Path, tpm: Option<&Path>) -> Result<()> {
        match &mut self.firmware {
            Some(firmware) => firmware.move_to(vars, tpm),
            None => Ok(()),
        }
    }

    /// Let guest time pass. A restored board starts paused.
    pub fn resume_time(&mut self) {
        self.clock.resume();
    }

    pub fn pause_time(&mut self) {
        self.clock.pause();
    }

    /// Finish everything the guest has asked for. All vCPUs must be stopped.
    pub fn quiesce(&mut self, ram: &Ram) -> Result<()> {
        self.pci.quiesce(ram, &*self.sink)?;
        self.sync_pci_intx();
        self.sync_firmware(ram)
    }

    fn sync_firmware(&mut self, ram: &Ram) -> Result<()> {
        match &mut self.firmware {
            Some(firmware) => firmware.sync(ram),
            None => Ok(()),
        }
    }

    /// The guest has stopped for good.
    pub fn close(mut self, ram: &Ram) -> Result<()> {
        let firmware = self.sync_firmware(ram);
        self.pci.close().context("close system disk")?;
        firmware
    }

    /// Everything but `Pci::blobs`. Quiesce the board first.
    pub fn save(&mut self) -> Result<SavedBoard> {
        Ok(SavedBoard {
            clock: self.clock.now(),
            fields: self.save_fields(),
            pci: self.pci.save()?,
            firmware: self.firmware.as_ref().map(Firmware::save),
            line: self.line.bytes().to_vec(),
        })
    }

    pub fn restore(&mut self, saved: SavedBoard, blobs: Vec<Vec<u8>>, ram: &Ram) -> Result<()> {
        self.clock = Clock::paused(saved.clock);
        self.load_fields(saved.fields);
        self.line = Line::restore(saved.line);
        restore(&mut self.firmware, saved.firmware, Firmware::restore)?;
        self.pci.restore(saved.pci, blobs, ram)
    }

    fn raise_ps2(&mut self, retrigger: bool) {
        if let Some(irq) = self.ps.irq_line() {
            if retrigger {
                self.ioapic.set_irq(irq, false, &*self.sink);
            }
            self.ioapic.set_irq(irq, true, &*self.sink);
            self.pics.raise(irq);
        } else {
            self.ioapic.set_irq(1, false, &*self.sink);
            self.ioapic.set_irq(12, false, &*self.sink);
        }
    }

    fn sync_sci(&mut self) {
        let active = (self.pm_enable & self.pm_status) != 0;
        self.ioapic.set_irq(9, active, &*self.sink);
        if active {
            self.pics.raise(9);
        }
    }

    pub fn input(&mut self, input: Input) {
        match input {
            Input::Shutdown => {
                self.pm_status |= 1 << 8;
                self.sync_sci();
            }
            // A power change that the guest already started wins. Suspending
            // cannot wait, because Windows may be signing out.
            Input::Suspend => match self.exit {
                None | Some(Exit::Snapshot | Exit::Trim) => self.exit = Some(Exit::Suspended),
                Some(_) => (),
            },
            Input::Snapshot => match self.exit {
                None | Some(Exit::Trim) => self.exit = Some(Exit::Snapshot),
                Some(_) => (),
            },
            Input::Force => self.exit = Some(Exit::Off),
            Input::Reclaim => match &mut self.pci.serial {
                Some(serial) => serial.trim(),
                None => {
                    self.reclaim_report = Some(crate::agent::Reclaim::Failed(
                        crate::agent::NOT_RUNNING.into(),
                    ));
                }
            },
            Input::ReclaimMemory => match &mut self.pci.memory {
                Some(memory) => memory.reclaim(),
                None => {
                    let reason = if self.pci.ide.is_some() {
                        "This VM does not have a memory balloon device"
                    } else {
                        "This works after the guest has restarted once"
                    };
                    self.memory_report = Some(MemoryReclaim::Failed(reason.into()));
                }
            },
            Input::Key(scan) => self.ps.send(false, &[scan]),
            Input::Mouse(x, y, buttons, wheel) => self.ps.motion(x, y, buttons, wheel),
            Input::Tablet {
                x,
                y,
                buttons,
                wheel,
            } => {
                if let Some(tablet) = &mut self.pci.tablet {
                    tablet.push(x, y, buttons, wheel);
                }
            }
            Input::Resize { width, height, dpi } => {
                if let Some(gpu) = self.pci.gpu.as_mut() {
                    gpu.request_resize(width, height, dpi, &*self.sink);
                    self.sync_pci_intx();
                }
            }
        }
        self.raise_ps2(false);
    }

    pub fn poll(&mut self, ram: &Ram) -> Option<u8> {
        if let Some(firmware) = &mut self.firmware
            && let Some(flash) = &mut firmware.flash
            && let Err(error) = flash.poll(ram)
        {
            tracing::warn!("{error:#}");
        }
        self.pci.poll(ram, &*self.sink);
        self.raise_ide_irqs();
        if let Some(memory) = &mut self.pci.memory {
            if memory.step(ram, &*self.sink) {
                self.exit.get_or_insert(Exit::Trim);
            }
            self.memory_report = memory.take_report().or(self.memory_report.take());
        }
        self.sync_pci_intx();
        let now = self.clock.now();
        if self.pit[0].expired(now) {
            self.ioapic.pulse(2, &*self.sink);
            self.pics.raise(0);
        }
        if let (Some(next), Some(period)) = (self.rtc_next, self.rtc_period())
            && now >= next
        {
            let steps =
                ((now.saturating_sub(next)).as_nanos() / period.as_nanos().max(1)) as u32 + 1;
            self.rtc_next = Some(next + period * steps);
            if self.rtc_irqs & 0x80 == 0 {
                self.rtc_irqs |= 0xc0;
                self.ioapic.pulse(8, &*self.sink);
                self.pics.raise(8);
            }
        }
        self.pics.next()
    }

    fn sync_pci_intx(&mut self) {
        let pic_irqs = self.pci.sync_intx(&mut self.ioapic, &*self.sink);
        let active = pic_irqs | self.pics.level_mask();
        for irq in 0..16u8 {
            if active & (1 << irq) != 0 {
                self.pics.set_level(irq, pic_irqs & (1 << irq) != 0);
            }
        }
    }

    fn raise_ide_irqs(&mut self) {
        let mut mask = self.pci.take_ide_irqs();
        while mask != 0 {
            let irq = mask.trailing_zeros() as u8;
            mask &= mask - 1;
            self.ioapic.pulse(irq, &*self.sink);
            self.pics.raise(irq);
        }
    }

    pub fn ack(&mut self, irq: u8) -> u8 {
        self.pics.ack(irq)
    }

    pub fn eoi(&mut self, vector: u32) {
        self.ioapic.eoi(vector, &*self.sink);
    }

    pub fn mmio(&mut self, ram: &Ram, gpa: u64, data: &mut [u8], write: bool) -> Result<()> {
        if IoApic::contains(gpa) {
            self.ioapic
                .mmio(gpa - ioapic::BASE, data, write, &*self.sink);
        } else if let Some(firmware) = &mut self.firmware
            && let Some(flash) = &mut firmware.flash
            && Flash::contains(gpa)
        {
            if write {
                flash.write(ram, gpa, data)?;
            } else {
                flash.read(data);
            }
        } else if let Some(firmware) = &mut self.firmware
            && let Some(tpm) = &mut firmware.tpm
            && Tpm::contains(gpa)
        {
            tpm.mmio(gpa, data, write);
        } else if self.pci.mmio(ram, gpa, data, write, &*self.sink) {
            self.sync_pci_intx();
        } else if !write {
            data.fill(0xff);
        }
        Ok(())
    }

    fn rtc_period(&self) -> Option<Duration> {
        if self.rtc[0xb] & 0x40 == 0 || matches!(self.rtc[0xa] & 0x70, 0x60 | 0x70) {
            return None;
        }
        let rs = match self.rtc[0xa] & 0x0f {
            0 => return None,
            1 => 8,
            2 => 9,
            r => r,
        };
        Some(Duration::from_nanos((1_000_000_000u64 << (rs - 1)) / 32768))
    }

    fn sync_rtc(&mut self) {
        if let Some(period) = self.rtc_period() {
            self.rtc_next = Some(self.clock.now() + period);
        } else {
            self.rtc_next = None;
            self.rtc_irqs = 0;
        }
    }

    fn rtc_read(&mut self) -> u8 {
        let mut now = windows_sys::Win32::Foundation::SYSTEMTIME::default();
        // SAFETY: both functions fill one writable SYSTEMTIME.
        unsafe {
            if self.local_time {
                GetLocalTime(&mut now);
            } else {
                GetSystemTime(&mut now);
            }
        }
        let v = match self.cmos {
            0 => now.wSecond,
            2 => now.wMinute,
            4 => now.wHour,
            6 => now.wDayOfWeek + 1,
            7 => now.wDay,
            8 => now.wMonth,
            9 => now.wYear % 100,
            0x32 => now.wYear / 100,
            // Nobody can change these on a real chip: no update is in progress,
            // no alarm is waiting, and the battery is good. UEFI firmware
            // writes to all of them, and does not tell the time without them.
            0xa => return self.rtc[0xa] & 0x7f,
            0xc => return std::mem::take(&mut self.rtc_irqs),
            0xd => return 0x80,
            n => return self.rtc[n as usize],
        } as u8;
        if self.rtc[0xb] & 4 == 0 {
            (v / 10) * 16 + v % 10
        } else {
            v
        }
    }

    pub fn io(&mut self, r: &Ram, port: u16, width: u8, write: Option<u32>) -> Result<u32> {
        let v = write.unwrap_or(0) as u8;
        let w = write.is_some();
        let val = match port {
            0x20 | 0x21 | 0xa0 | 0xa1 => {
                let pic = &mut self.pics.0[(port >= 0xa0) as usize];
                if w {
                    pic.write(port & 1 != 0, v)
                }
                pic.read(port & 1 != 0)
            }
            0x40..=0x42 => {
                let now = self.clock.now();
                let t = &mut self.pit[(port - 0x40) as usize];
                if w {
                    t.write(v, now);
                    0
                } else {
                    t.read(now)
                }
            }
            0x43 => {
                if w && v < 192 {
                    self.pit[(v >> 6) as usize].control(v, self.clock.now())
                }
                0
            }
            0x61 => {
                let now = self.clock.now();
                let output = if w {
                    self.speaker = v & 3;
                    false
                } else {
                    self.pit[2].output(now)
                };
                self.speaker | (u8::from(output) << 5) | (((now.as_micros() / 15) as u8 & 1) << 4)
            }
            0x70 => {
                if w {
                    self.cmos = v & 127
                }
                self.cmos
            }
            0x71 => {
                if w {
                    if !matches!(self.cmos, 0xc | 0xd) {
                        self.rtc[self.cmos as usize] = v;
                    }
                    if matches!(self.cmos, 0xa | 0xb) {
                        self.sync_rtc();
                    }
                    0
                } else {
                    self.rtc_read()
                }
            }
            0x64 => {
                if w {
                    if v == 0xfe {
                        self.exit = Some(Exit::Reboot)
                    } else {
                        self.ps.command(v)
                    }
                    self.raise_ps2(false);
                }
                0x14 | self
                    .ps
                    .q
                    .front()
                    .map(|q| if q.0 { 33 } else { 1 })
                    .unwrap_or(0)
            }
            0x60 => {
                if w {
                    self.ps.data(v);
                    self.raise_ps2(false);
                    0
                } else {
                    let b = self.ps.q.pop_front().map(|q| q.1).unwrap_or(0);
                    self.raise_ps2(true);
                    b
                }
            }
            0x3f8..=0x3ff => {
                let i = (port - 0x3f8) as usize;
                if i <= 1 && self.uart[3] & 0x80 != 0 {
                    if w {
                        self.divisor[i] = v
                    }
                    return Ok(self.divisor[i].into());
                }
                if w {
                    let notify = i == 0 || (i == 1 && self.uart[1] & 2 == 0);
                    if i == 0 {
                        self.serial.write_all(&[v])?;
                        self.line.write(v);
                    } else {
                        self.uart[i] = v;
                    }
                    if self.uart[1] & 2 == 0 {
                        self.thre = false;
                        self.ioapic.set_irq(4, false, &*self.sink);
                    } else if notify && !self.thre {
                        self.thre = true;
                        self.ioapic.set_irq(4, true, &*self.sink);
                        self.pics.raise(4);
                    }
                    return Ok(0);
                }
                match i {
                    2 => {
                        if std::mem::take(&mut self.thre) {
                            self.ioapic.set_irq(4, false, &*self.sink);
                            0xc2
                        } else {
                            0xc1
                        }
                    }
                    5 => 0x60,
                    6 => 0xb0,
                    _ => self.uart[i],
                }
            }
            0x600 => {
                if let Some(v) = write {
                    self.pm_status &= !(v as u16);
                    self.sync_sci();
                }
                return Ok(self.pm_status.into());
            }
            0x602 => {
                if let Some(v) = write {
                    self.pm_enable = v as u16;
                    self.sync_sci();
                }
                return Ok(self.pm_enable.into());
            }
            0x604 => {
                if write.is_some_and(|v| v & 0x2000 != 0) {
                    self.exit = Some(Exit::Off)
                }
                1
            }
            0x608 => {
                return Ok(
                    ((self.clock.now().as_nanos() * 3579545 / 1_000_000_000) as u32) & 0xffffff,
                );
            }
            0x92 => {
                if w && v & 1 != 0 {
                    self.exit = Some(Exit::Reboot);
                }
                2
            }
            0x402 if self.firmware.is_some() => {
                if w {
                    let _ = self.serial.write_all(&[v]);
                }
                0xe9
            }
            0x4d0 | 0x4d1 => {
                let idx = (port - 0x4d0) as usize;
                if w {
                    self.elcr[idx] = v;
                }
                self.elcr[idx]
            }
            0xcf9 if w && v & 4 != 0 => {
                self.exit = Some(Exit::Reboot);
                0
            }
            _ if FwCfg::contains(port)
                && let Some(firmware) = &mut self.firmware =>
            {
                return Ok(firmware.config.io(r, port, width, write));
            }
            _ if let Some(video) = &mut self.pci.video
                && let Some(value) = video.io(port, width, write) =>
            {
                return Ok(value);
            }
            _ if crate::ide::Ide::is_legacy_port(port)
                && let Some(value) = self.pci.ide_io(r, port, width, write) =>
            {
                self.raise_ide_irqs();
                return Ok(value);
            }
            _ => {
                let value = self.pci.access(r, port, width, write, &*self.sink)?;
                self.sync_pci_intx();
                self.raise_ide_irqs();
                return Ok(value);
            }
        };
        Ok(u32::from(val))
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    fn new_board(cpus: u32) -> Result<Board> {
        board_with(cpus, None)
    }

    fn board_with(cpus: u32, gpu: Option<crate::gpu::Gpu>) -> Result<Board> {
        let pci = Pci::new(
            bluevm_core::Disk::raw(tempfile::tempfile()?)?,
            crate::pci::Drives::Virtio(None),
            None,
            None,
            None,
            gpu,
            Some(crate::serial::Serial::new(None, Default::default())),
            cpus,
            Arc::new(|| {}),
        )?;
        let sink = Arc::new(crate::ioapic::TestSink::new());
        Ok(Board::new(pci, tempfile::tempfile()?, sink))
    }

    #[test]
    fn the_clock_chip_stays_valid() -> Result<()> {
        let ram = Ram::new(8 << 20)?;
        let mut board = new_board(1)?;
        for (register, value) in [(0xa, 0x26), (0xc, 0), (0xd, 0x80)] {
            board.io(&ram, 0x70, 1, Some(register))?;
            board.io(&ram, 0x71, 1, Some(value ^ 0x80))?;
            assert_eq!(board.io(&ram, 0x71, 1, None)?, value);
        }
        Ok(())
    }

    #[test]
    fn only_one_reason_to_stop_wins() -> Result<()> {
        use Input::{Force, Snapshot, Suspend};
        for (inputs, exit) in [
            (vec![Snapshot], Exit::Snapshot),
            (vec![Snapshot, Suspend], Exit::Suspended),
            (vec![Suspend, Snapshot], Exit::Suspended),
            (vec![Snapshot, Force], Exit::Off),
            (vec![Force, Snapshot], Exit::Off),
            (vec![Snapshot, Suspend, Force], Exit::Off),
            (vec![Snapshot, Force, Suspend], Exit::Off),
            (vec![Suspend, Snapshot, Force], Exit::Off),
            (vec![Suspend, Force, Snapshot], Exit::Off),
            (vec![Force, Snapshot, Suspend], Exit::Off),
            (vec![Force, Suspend, Snapshot], Exit::Off),
        ] {
            let mut board = new_board(1)?;
            for input in inputs {
                board.input(input);
            }
            assert_eq!(board.exit, Some(exit));
            // The guest reboots at the same time.
            board.exit = Some(Exit::Reboot);
            board.input(Snapshot);
            board.input(Suspend);
            assert_eq!(board.exit, Some(Exit::Reboot));
        }
        Ok(())
    }

    #[test]
    fn cascade() {
        let mut p = Pics::default();
        p.0[1].base = 40;
        p.raise(12);
        p.raise(0);
        assert_eq!(p.next(), Some(0));
        p.ack(0);
        assert_eq!(p.next(), None);
        p.0[0].write(false, 0x20);
        assert_eq!(p.next(), Some(12));
        assert_eq!(p.ack(12), 44);
    }
    #[test]
    fn mouse_packet() {
        let mut ps = Ps2 {
            mouse: true,
            ..Default::default()
        };
        ps.motion(-3, 7, 1, 0);
        assert_eq!(
            ps.q.into_iter().collect::<Vec<_>>(),
            [(true, 57), (true, 253), (true, 249)]
        );
    }
    #[test]
    fn ps2_intellimouse_wheel_protocol() {
        let mut ps = Ps2::default();
        let aux = |ps: &mut Ps2, byte: u8| {
            ps.command(0xd4);
            ps.data(byte);
        };
        // Default ID is 0 (standard 3-byte PS/2 mouse).
        aux(&mut ps, 0xf2);
        assert_eq!(ps.q.pop_back(), Some((true, 0)));
        ps.q.clear();

        // IntelliMouse magic sequence: Set Sample Rate 200, 100, 80.
        for rate in [200u8, 100, 80] {
            aux(&mut ps, 0xf3);
            aux(&mut ps, rate);
        }
        aux(&mut ps, 0xf2);
        assert_eq!(ps.q.pop_back(), Some((true, 3)));
        ps.q.clear();

        // Enable reporting and emit 4-byte wheel packets.
        aux(&mut ps, 0xf4);
        ps.q.clear();
        ps.motion(0, 0, 0, 1);
        assert_eq!(
            ps.q.drain(..).collect::<Vec<_>>(),
            [(true, 8), (true, 0), (true, 0), (true, 0xff)]
        );
        ps.motion(0, 0, 0, -2);
        assert_eq!(
            ps.q.drain(..).collect::<Vec<_>>(),
            [(true, 8), (true, 0), (true, 0), (true, 2)]
        );

        // Reset restores ID 0.
        aux(&mut ps, 0xff);
        ps.q.clear();
        aux(&mut ps, 0xf2);
        assert_eq!(ps.q.pop_back(), Some((true, 0)));
    }

    #[test]
    fn clock_can_be_older_than_the_host() {
        let year = Duration::from_secs(365 * 24 * 3600);
        let mut clock = Clock::paused(year);
        std::thread::sleep(Duration::from_millis(5));
        assert_eq!(clock.now(), year);
        clock.resume();
        std::thread::sleep(Duration::from_millis(5));
        clock.pause();
        let now = clock.now();
        assert!(now > year && now < year + Duration::from_secs(60));
        std::thread::sleep(Duration::from_millis(5));
        assert_eq!(clock.now(), now);
    }

    #[test]
    fn interruptions_never_shorten_a_clock_measurement() -> Result<()> {
        let ram = Ram::new(8 << 20)?;
        let mut board = new_board(1)?;
        let interrupt = || std::thread::sleep(Duration::from_millis(15));
        // Like Linux: count 10 ms on channel 2, and read the clock before the
        // first look and after each one that finds the output low.
        for interrupted in [None, Some(0), Some(1), Some(2)] {
            for (port, value) in [(0x61, 1), (0x43, 0xb0), (0x42, 0x9b), (0x42, 0x2e)] {
                board.io(&ram, port, 1, Some(value))?;
            }
            if interrupted == Some(0) {
                interrupt();
            }
            let start = board.clock.now();
            let mut end = start;
            for look in 1.. {
                if interrupted == Some(look) {
                    interrupt();
                }
                if board.io(&ram, 0x61, 1, None)? & 0x20 != 0 {
                    break;
                }
                end = board.clock.now();
            }
            assert!(
                end - start >= Duration::from_micros(9_999),
                "{interrupted:?}: {:?}",
                end - start
            );
            // The output stays high until the next start.
            assert_ne!(board.io(&ram, 0x61, 1, None)? & 0x20, 0);
        }
        Ok(())
    }

    #[test]
    fn board_survives_a_restore() -> Result<()> {
        let ram = Ram::new(8 << 20)?;
        let mut board = new_board(1)?;
        // PIC masks, a CMOS register and a periodic PIT channel 0.
        for (port, value) in [
            (0x21, 0xfa),
            (0xa1, 0xef),
            (0x70, 0x30),
            (0x71, 0x42),
            (0x43, 0x34),
            (0x40, 0x9c),
            (0x40, 0x2e),
        ] {
            board.io(&ram, port, 1, Some(value))?;
        }
        board.input(Input::Key(0x1e));
        board.pause_time();
        board.quiesce(&ram)?;
        let time = board.io(&ram, 0x608, 4, None)?;
        let saved = serde_json::to_vec(&board.save()?)?;

        let mut board = new_board(1)?;
        board.restore(serde_json::from_slice(&saved)?, Vec::new(), &ram)?;
        // No time has passed for the guest until the VM continues.
        assert_eq!(board.io(&ram, 0x608, 4, None)?, time);
        assert_eq!(board.io(&ram, 0x21, 1, None)?, 0xfa);
        assert_eq!(board.io(&ram, 0xa1, 1, None)?, 0xef);
        assert_eq!(board.io(&ram, 0x71, 1, None)?, 0x42);
        assert_eq!(board.io(&ram, 0x60, 1, None)?, 0x1e);
        board.resume_time();
        std::thread::sleep(Duration::from_millis(5));
        assert_ne!(board.io(&ram, 0x608, 4, None)?, time);

        // The number of disk queues follows the number of CPUs.
        assert!(
            new_board(2)?
                .restore(serde_json::from_slice(&saved)?, Vec::new(), &ram)
                .is_err()
        );
        Ok(())
    }

    /// A configuration register through port 0xcf8.
    fn register(board: &mut Board, ram: &Ram, slot: u32, at: u32, write: Option<u32>) -> u32 {
        let address = 0x8000_0000 | slot << 11 | at;
        board.io(ram, 0xcf8, 4, Some(address)).unwrap();
        board.io(ram, 0xcfc, 4, write).unwrap()
    }

    #[test]
    fn q35_devices_start_without_addresses() -> Result<()> {
        use crate::{firmware::prepare, q35::ECAM_BASE};
        let ram = Ram::new(1 << 20)?;
        let dir = tempfile::tempdir()?;
        let vars = dir.path().join("vars.fd");
        prepare(&vars)?;
        ram.put_flash(0, &std::fs::read(&vars)?)?;
        let uefi = || -> Result<Board> {
            let mut board = new_board(1)?;
            let firmware = Firmware::resume(&ram, &vars, None)?;
            let video = Some(Video::new(Default::default()));
            board.use_firmware(firmware, video, &ram, 1);
            Ok(board)
        };
        let mut board = uefi()?;
        // Other VMs show no chipset, and their devices keep their identity.
        let mut direct = new_board(1)?;
        assert_eq!(register(&mut direct, &ram, 0, 0, None), 0x1237_8086);
        assert_eq!(register(&mut direct, &ram, 31, 0, None), u32::MAX);
        assert_eq!(register(&mut direct, &ram, 1, 0x2c, None) >> 16, 2);
        assert_ne!(register(&mut direct, &ram, 1, 0x14, None), 0);
        assert!(direct.mappings().is_none());

        assert_eq!(register(&mut board, &ram, 0, 0, None), 0x29c0_8086);
        assert_eq!(register(&mut board, &ram, 31, 0, None), 0x2918_8086);
        assert_eq!(register(&mut board, &ram, 1, 0x2c, None) >> 16, 0x42);
        for at in [0x10, 0x14] {
            assert_eq!(register(&mut board, &ram, 1, at, None) & !15, 0);
        }
        assert_eq!(register(&mut board, &ram, 1, 4, None) & 7, 0);

        // The size of an address range, and then its place.
        register(&mut board, &ram, 1, 0x14, Some(u32::MAX));
        let size = !(register(&mut board, &ram, 1, 0x14, None) & !15) + 1;
        assert!(size.is_power_of_two() && size >= 4096, "{size:#x}");
        register(&mut board, &ram, 1, 0x14, Some(0xc000_0000));
        register(&mut board, &ram, 1, 4, Some(6));

        // The same registers in memory, once the firmware has enabled that.
        let at = |slot: u64, at: u64| ECAM_BASE + (slot << 15) + at;
        let mut value = [0; 4];
        board.mmio(&ram, at(1, 0x14), &mut value, false)?;
        assert_eq!(value, [0xff; 4]);
        register(&mut board, &ram, 0, 0x60, Some(ECAM_BASE as u32 | 1));
        for slot in 0..32 {
            for offset in (0..256).step_by(4) {
                board.mmio(&ram, at(slot, offset), &mut value, false)?;
                let expected = register(&mut board, &ram, slot as u32, offset as u32, None);
                assert_eq!(u32::from_le_bytes(value), expected, "{slot} {offset:#x}");
            }
        }
        let mut byte = [0];
        board.mmio(&ram, at(1, 0x17), &mut byte, false)?;
        assert_eq!(byte, [0xc0]);
        // Nothing is behind the 256 bytes, on other buses and other functions.
        for address in [at(1, 0x100), at(32, 0), at(1, 0) + 0x1000] {
            board.mmio(&ram, address, &mut value, false)?;
            assert_eq!(value, [0xff; 4], "{address:#x}");
        }

        // The power management registers stay where BlueVM has them.
        register(&mut board, &ram, 31, 0x40, Some(0xb001));
        assert_eq!(register(&mut board, &ram, 31, 0x40, None), 0x601);

        // Everything survives a suspend, also in the middle of a command.
        register(&mut board, &ram, 7, 0x10, Some(0xc100_0000));
        register(&mut board, &ram, 7, 4, Some(2));
        board.mmio(&ram, crate::flash::BASE, &mut [0x70], true)?;
        let mappings = board.mappings();
        let expected = Mappings {
            vars: false,
            video: Some(0xc100_0000),
        };
        assert_eq!(mappings, Some(expected));
        board.pause_time();
        board.quiesce(&ram)?;
        let saved = serde_json::to_vec(&board.save()?)?;
        let mut resumed = uefi()?;
        resumed.restore(serde_json::from_slice(&saved)?, Vec::new(), &ram)?;
        assert_eq!(resumed.mappings(), Some(expected));
        assert_eq!(register(&mut resumed, &ram, 1, 0x14, None), 0xc000_0000);
        resumed.mmio(&ram, at(0, 0), &mut value, false)?;
        assert_eq!(u32::from_le_bytes(value), 0x29c0_8086);
        // A VM keeps its kind of firmware.
        let saved = serde_json::from_slice(&saved)?;
        assert!(direct.restore(saved, Vec::new(), &ram).is_err());
        Ok(())
    }

    #[test]
    fn one_display_has_a_framebuffer_and_a_virtio_adapter() -> Result<()> {
        use crate::{firmware::prepare, gpu::Gpu};
        let ram = Ram::new(1 << 20)?;
        let dir = tempfile::tempdir()?;
        let vars = dir.path().join("vars.fd");
        prepare(&vars)?;
        ram.put_flash(0, &std::fs::read(&vars)?)?;
        let new = || -> Result<Board> {
            let gpu = Gpu::new(Default::default(), 96, false).with_framebuffer();
            let mut board = board_with(1, Some(gpu))?;
            let video = Some(Video::new(Default::default()));
            board.use_firmware(Firmware::resume(&ram, &vars, None)?, video, &ram, 1);
            Ok(board)
        };
        let mut board = new()?;
        let mut get = |at: u32| register(&mut board, &ram, 7, at, None);
        // A VGA adapter with the IDs of a virtio display.
        assert_eq!(get(0), 0x1050_1af4);
        assert_eq!(get(8) >> 8, 0x03_0000);
        assert_eq!(get(0x2c) & 0xffff, 0x1af4);
        // The virtio registers and MSI-X are in the fifth window.
        let mut at = get(0x34) & 0xff;
        let mut kinds = Vec::new();
        while at != 0 {
            let capability = get(at);
            match capability & 0xff {
                9 => {
                    kinds.push(capability >> 24);
                    assert_eq!(get(at + 4) & 0xff, 4);
                    assert_eq!(get(at + 8) & !0xff, 0x400);
                }
                0x11 => assert_eq!((get(at + 4) & 7, get(at + 8) & 7), (4, 4)),
                other => panic!("capability {other:#x}"),
            }
            at = capability >> 8 & 0xff;
        }
        kinds.sort();
        assert_eq!(kinds, [1, 2, 3, 4, 5]);

        // The sizes of the windows, and then their places.
        let windows = [
            (0x10, 0xff00_0008, 0xc100_0000),
            (0x14, 0, 0),
            (0x18, 0xffff_f000, 0xc200_0000),
            (0x1c, 0, 0),
            (0x20, 0xffff_f000, 0xc200_1000),
            (0x24, 0, 0),
        ];
        for (at, size, address) in windows {
            assert_eq!(register(&mut board, &ram, 7, at, None) & !15, 0, "{at:#x}");
            let probed = register(&mut board, &ram, 7, at, Some(u32::MAX));
            assert_eq!(probed, size, "{at:#x}");
            register(&mut board, &ram, 7, at, Some(address));
            let flags = size & 15;
            assert_eq!(register(&mut board, &ram, 7, at, None), address | flags);
        }
        assert!(board.mappings().unwrap().video.is_none());
        register(&mut board, &ram, 7, 4, Some(7));
        assert_eq!(register(&mut board, &ram, 7, 4, None) & 7, 7);
        assert_eq!(board.mappings().unwrap().video, Some(0xc100_0000));

        // Each window answers, and only as itself.
        let mut word = [0; 2];
        assert!(board.mmio(&ram, 0xc200_0500, &mut word, false).is_ok());
        assert_eq!(u16::from_le_bytes(word) & 0xfff0, 0xb0c0);
        board.mmio(&ram, 0xc200_1000, &mut 0xfee0_0000u32.to_le_bytes(), true)?;
        let mut entry = [0; 4];
        board.mmio(&ram, 0xc200_1000, &mut entry, false)?;
        assert_eq!(u32::from_le_bytes(entry), 0xfee0_0000);
        // The driver finds the display in the same window, and next to the
        // interrupts.
        board.mmio(&ram, 0xc200_1414, &mut [1], true)?;
        let status = |board: &mut Board| -> Result<u8> {
            let mut byte = [0];
            board.mmio(&ram, 0xc200_1414, &mut byte, false)?;
            Ok(byte[0])
        };
        assert_eq!(status(&mut board)?, 1);

        // Both halves survive a suspend.
        for (index, value) in [(1, 800u16), (2, 600), (3, 32), (4, 0x41)] {
            let at = 0xc200_0500 + 2 * index;
            board.mmio(&ram, at, &mut value.to_le_bytes(), true)?;
        }
        board.pause_time();
        board.quiesce(&ram)?;
        let saved = serde_json::to_vec(&board.save()?)?;
        let blobs = |board: &Board| board.pci.blobs().iter().map(|b| b.to_vec()).collect();
        let pixels: Vec<_> = blobs(&board);
        let mut board = new()?;
        board.restore(serde_json::from_slice(&saved)?, pixels.clone(), &ram)?;
        let picture = board.pci.video.as_ref().and_then(Video::picture).unwrap();
        assert_eq!((picture.width, picture.height), (800, 600));
        assert_eq!(board.mappings().unwrap().video, Some(0xc100_0000));
        assert_eq!(status(&mut board)?, 1);
        // A display without the framebuffer is another device.
        let mut other = board_with(1, Some(Gpu::new(Default::default(), 96, false)))?;
        other.use_firmware(Firmware::resume(&ram, &vars, None)?, None, &ram, 1);
        let saved = serde_json::from_slice(&saved)?;
        assert!(other.restore(saved, pixels, &ram).is_err());
        Ok(())
    }

    #[test]
    fn rtc_periodic_interrupt_fires_irq8() -> Result<()> {
        let ram = Ram::new(8 << 20)?;
        let mut board = new_board(1)?;
        // Program master & slave PICs and unmask cascade IRQ 2 + RTC IRQ 8.
        board.io(&ram, 0x20, 1, Some(0x11))?;
        board.io(&ram, 0x21, 1, Some(0x20))?;
        board.io(&ram, 0x21, 1, Some(0x04))?;
        board.io(&ram, 0x21, 1, Some(0x01))?;
        board.io(&ram, 0x21, 1, Some(!(1 << 2)))?;
        board.io(&ram, 0xa0, 1, Some(0x11))?;
        board.io(&ram, 0xa1, 1, Some(0x28))?;
        board.io(&ram, 0xa1, 1, Some(0x02))?;
        board.io(&ram, 0xa1, 1, Some(0x01))?;
        board.io(&ram, 0xa1, 1, Some(!1))?;

        // Enable 1024 Hz periodic RTC interrupt (Reg A = 0x26, Reg B = 0x42).
        board.io(&ram, 0x70, 1, Some(0x0a))?;
        board.io(&ram, 0x71, 1, Some(0x26))?;
        board.io(&ram, 0x70, 1, Some(0x0b))?;
        board.io(&ram, 0x71, 1, Some(0x42))?;

        std::thread::sleep(Duration::from_millis(5));
        assert_eq!(board.poll(&ram), Some(8));
        board.ack(8);
        board.io(&ram, 0x70, 1, Some(0x0c))?;
        assert_eq!(board.io(&ram, 0x71, 1, None)?, 0xc0);
        assert_eq!(board.io(&ram, 0x71, 1, None)?, 0x00);

        // Next tick fires again and EOIs cleanly.
        board.io(&ram, 0xa0, 1, Some(0x20))?;
        board.io(&ram, 0x20, 1, Some(0x20))?;
        std::thread::sleep(Duration::from_millis(5));
        assert_eq!(board.poll(&ram), Some(8));

        // Disabling PIE clears pending flags and stops firing.
        board.io(&ram, 0x70, 1, Some(0x0b))?;
        board.io(&ram, 0x71, 1, Some(0x02))?;
        board.ack(8);
        board.io(&ram, 0xa0, 1, Some(0x20))?;
        board.io(&ram, 0x20, 1, Some(0x20))?;
        std::thread::sleep(Duration::from_millis(5));
        assert_eq!(board.poll(&ram), None);
        board.io(&ram, 0x70, 1, Some(0x0c))?;
        assert_eq!(board.io(&ram, 0x71, 1, None)?, 0x00);
        Ok(())
    }

    #[test]
    fn pic_level_triggered_pci_intx() {
        let mut pics = Pics::default();
        // Program master & slave PICs, unmask cascade IRQ 2 and PCI IRQ 11.
        pics.0[0].write(false, 0x11);
        pics.0[0].write(true, 0x20);
        pics.0[0].write(true, 0x04);
        pics.0[0].write(true, 0x01);
        pics.0[0].write(true, !(1 << 2));
        pics.0[1].write(false, 0x11);
        pics.0[1].write(true, 0x28);
        pics.0[1].write(true, 0x02);
        pics.0[1].write(true, 0x01);
        pics.0[1].write(true, !(1 << 3));

        // Asserted level IRQ 11 delivers, and re-triggers after EOI while high.
        pics.set_level(11, true);
        assert_eq!(pics.next(), Some(11));
        assert_eq!(pics.ack(11), 0x2b);
        assert_eq!(pics.next(), None);
        pics.0[1].write(false, 0x20);
        pics.0[0].write(false, 0x20);
        assert_eq!(pics.next(), Some(11));

        // Deasserting IRQ 11 stops re-triggering after EOI.
        assert_eq!(pics.ack(11), 0x2b);
        pics.set_level(11, false);
        pics.0[1].write(false, 0x20);
        pics.0[0].write(false, 0x20);
        assert_eq!(pics.next(), None);

        // Edge-triggered IRQ 8 stays independent of level lines.
        pics.0[1].write(true, !((1 << 3) | 1));
        pics.raise(8);
        assert_eq!(pics.next(), Some(8));
        assert_eq!(pics.ack(8), 0x28);
        pics.0[1].write(false, 0x20);
        pics.0[0].write(false, 0x20);
        assert_eq!(pics.next(), None);
    }
}
