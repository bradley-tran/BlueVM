//! Legacy PC peripherals, I/O APIC, and PCI bus protected by `Mutex<Board>`.
use crate::{
    Exit, Input,
    ioapic::{self, InterruptSink, IoApic},
    machine::Ram,
    pci::{Pci, SavedPci},
    state::saved,
};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::{
    collections::VecDeque,
    fs::File,
    io::Write,
    sync::Arc,
    time::{Duration, Instant},
};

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
    init: u8,
    read_isr: bool,
}
impl Pic {
    fn write(&mut self, data: bool, v: u8) {
        if !data {
            if v & 0x10 != 0 {
                self.init = 1;
                self.irr = 0;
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
            self.start = Some(now)
        }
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
            return;
        }
        match (aux, v) {
            (true, 0xff) => {
                self.mouse = false;
                self.send(true, &[0xaa, 0])
            }
            (true, 0xf2) => self.send(true, &[0]),
            (true, 0xe9) => self.send(true, &[0, 2, 100]),
            (true, 0xf4) => self.mouse = true,
            (true, 0xf5 | 0xf6) => self.mouse = false,
            (false, 0xff) => self.send(false, &[0xaa]),
            (false, 0xf2) => self.send(false, &[0xab, 0x83]),
            (_, 0xf3 | 0xed | 0xe8 | 0xf0) => self.parameter = Some(aux),
            _ => (),
        }
    }
    fn motion(&mut self, dx: i16, dy: i16, buttons: u8) {
        if !self.mouse {
            return;
        }
        self.buttons = buttons & 7;
        let x = dx.clamp(-255, 255);
        let y = dy.saturating_neg().clamp(-255, 255);
        self.send(
            true,
            &[
                8 | self.buttons | if x < 0 { 16 } else { 0 } | if y < 0 { 32 } else { 0 },
                x as u8,
                y as u8,
            ],
        )
    }
}
pub struct Board {
    pub pci: Pci,
    serial: File,
    uart: [u8; 8],
    divisor: [u8; 2],
    thre: bool,
    cmos: u8,
    rtc: [u8; 128],
    pics: Pics,
    ioapic: IoApic,
    sink: Arc<dyn InterruptSink>,
    pit: [Pit; 3],
    speaker: u8,
    ps: Ps2,
    clock: Clock,
    pm_status: u16,
    pm_enable: u16,
    pub exit: Option<Exit>,
}
saved! {
    struct Fields of Board {
        uart: [u8; 8],
        divisor: [u8; 2],
        thre: bool,
        cmos: u8,
        #[serde(with = "crate::state::array")]
        rtc: [u8; 128],
        pics: Pics,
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
}
impl Board {
    pub fn new(pci: Pci, serial: File, sink: Arc<dyn InterruptSink>) -> Self {
        let mut rtc = [0; 128];
        rtc[0xa] = 0x26;
        rtc[0xb] = 2;
        rtc[0xd] = 128;
        rtc[0x14] = 2;
        Self {
            pci,
            serial,
            uart: [0; 8],
            divisor: [1, 0],
            thre: false,
            cmos: 0,
            rtc,
            pics: Pics::default(),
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
            pm_status: 0,
            pm_enable: 0,
            exit: None,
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
        self.pci.sync_intx(&mut self.ioapic, &*self.sink);
        Ok(())
    }

    /// Everything but `Pci::blobs`. Quiesce the board first.
    pub fn save(&mut self) -> Result<SavedBoard> {
        Ok(SavedBoard {
            clock: self.clock.now(),
            fields: self.save_fields(),
            pci: self.pci.save()?,
        })
    }

    pub fn restore(&mut self, saved: SavedBoard, blobs: Vec<Vec<u8>>, ram: &Ram) -> Result<()> {
        self.clock = Clock::paused(saved.clock);
        self.load_fields(saved.fields);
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
                None | Some(Exit::Snapshot) => self.exit = Some(Exit::Suspended),
                Some(_) => (),
            },
            Input::Snapshot => {
                self.exit.get_or_insert(Exit::Snapshot);
            }
            Input::Force => self.exit = Some(Exit::Off),
            Input::Reclaim => self.pci.serial.trim(),
            Input::Key(scan) => self.ps.send(false, &[scan]),
            Input::Mouse(x, y, buttons) => self.ps.motion(x, y, buttons),
            Input::Tablet {
                x,
                y,
                buttons,
                wheel,
            } => self.pci.tablet.push(x, y, buttons, wheel),
            Input::Resize { width, height, dpi } => {
                if let Some(gpu) = self.pci.gpu.as_mut() {
                    gpu.request_resize(width, height, dpi, &*self.sink);
                    self.pci.sync_intx(&mut self.ioapic, &*self.sink);
                }
            }
        }
        self.raise_ps2(false);
    }

    pub fn poll(&mut self, ram: &Ram) -> Option<u8> {
        self.pci.poll(ram, &*self.sink);
        self.pci.sync_intx(&mut self.ioapic, &*self.sink);
        if self.pit[0].expired(self.clock.now()) {
            self.ioapic.pulse(2, &*self.sink);
            self.pics.raise(0);
        }
        self.pics.next()
    }

    pub fn ack(&mut self, irq: u8) -> u8 {
        self.pics.ack(irq)
    }

    pub fn eoi(&mut self, vector: u32) {
        self.ioapic.eoi(vector, &*self.sink);
    }

    pub fn mmio(&mut self, gpa: u64, data: &mut [u8], write: bool) -> Result<()> {
        if IoApic::contains(gpa) {
            self.ioapic
                .mmio(gpa - ioapic::BASE, data, write, &*self.sink);
        } else if self.pci.mmio(gpa, data, write, &*self.sink) {
            self.pci.sync_intx(&mut self.ioapic, &*self.sink);
        } else if !write {
            data.fill(0xff);
        }
        Ok(())
    }

    fn rtc_read(&self) -> u8 {
        let mut now = windows_sys::Win32::Foundation::SYSTEMTIME::default();
        // SAFETY: GetSystemTime fills one writable SYSTEMTIME.
        unsafe { windows_sys::Win32::System::SystemInformation::GetSystemTime(&mut now) };
        let v = match self.cmos {
            0 => now.wSecond,
            2 => now.wMinute,
            4 => now.wHour,
            6 => now.wDayOfWeek + 1,
            7 => now.wDay,
            8 => now.wMonth,
            9 => now.wYear % 100,
            0x32 => now.wYear / 100,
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
                if w {
                    self.speaker = v & 3
                }
                self.speaker
                    | if self.pit[2].ticks(now) >= self.pit[2].count() {
                        32
                    } else {
                        0
                    }
                    | (((now.as_micros() / 15) as u8 & 1) << 4)
            }
            0x70 => {
                if w {
                    self.cmos = v & 127
                }
                self.cmos
            }
            0x71 => {
                if w {
                    self.rtc[self.cmos as usize] = v
                }
                self.rtc_read()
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
                        self.serial.write_all(&[v])?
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
            0x92 => 2,
            0x4d0 => 0x00,
            0x4d1 => 0x02, // IRQ 9 ACPI SCI level-triggered
            0xcf9 if w && v & 4 != 0 => {
                self.exit = Some(Exit::Reboot);
                0
            }
            _ => {
                let value = self.pci.access(r, port, width, write, &*self.sink)?;
                self.pci.sync_intx(&mut self.ioapic, &*self.sink);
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
        let pci = Pci::new(
            bluevm_core::Disk::raw(tempfile::tempfile()?)?,
            None,
            None,
            None,
            None,
            None,
            crate::serial::Serial::new(None, Default::default()),
            cpus,
            Arc::new(|| {}),
        )?;
        let sink = Arc::new(crate::ioapic::TestSink::new());
        Ok(Board::new(pci, tempfile::tempfile()?, sink))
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
        ps.motion(-3, 7, 1);
        assert_eq!(
            ps.q.into_iter().collect::<Vec<_>>(),
            [(true, 57), (true, 253), (true, 249)]
        );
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
}
