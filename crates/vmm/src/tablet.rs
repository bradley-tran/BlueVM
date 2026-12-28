//! Modern virtio-input tablet. All PCI capabilities use port I/O so that
//! device accesses follow the same CPU 0 serialization as the legacy bus.
use crate::{machine::Ram, pci::extract};
use anyhow::{Result, ensure};
use std::collections::VecDeque;

pub const IRQ: u8 = 7;
const VERSION_1: u64 = 1 << 32;
const FEATURES_OK: u8 = 8;
const DRIVER_OK: u8 = 4;
const NEEDS_RESET: u8 = 64;
const FAILED: u8 = 128;
const MAX_QUEUE: u16 = 64;
const NOTIFY: usize = 56;
const ISR: usize = 60;
const DEVICE: usize = 64;
const PCI_CFG: usize = 0x84;
const NAME: &[u8] = b"BlueVM Tablet";
const AXIS_MAX: u16 = 32767;

// Modern split queues have three independent 64-bit guest addresses. Validate
// each region before doing address arithmetic, even for a guest that never
// follows the normal initialization sequence.
#[derive(Clone, Copy)]
struct Ring {
    size: u16,
    enabled: bool,
    desc: u64,
    avail: u64,
    used: u64,
    last: u16,
}
impl Default for Ring {
    fn default() -> Self {
        Self {
            size: MAX_QUEUE,
            enabled: false,
            desc: 0,
            avail: 0,
            used: 0,
            last: 0,
        }
    }
}
impl Ring {
    fn enable(&mut self, ram: &Ram) -> Result<()> {
        ensure!(
            self.size.is_power_of_two() && self.size <= MAX_QUEUE,
            "invalid queue size"
        );
        let n = usize::from(self.size);
        for (base, align, len) in [
            (self.desc, 16, 16 * n),
            (self.avail, 2, 6 + 2 * n),
            (self.used, 4, 6 + 8 * n),
        ] {
            ensure!(base.is_multiple_of(align), "misaligned tablet ring");
            ram.check_range(base, len)?;
        }
        self.enabled = true;
        Ok(())
    }
    fn available(&self, ram: &Ram) -> Result<u16> {
        ensure!(self.enabled, "queue disabled");
        let n = ram.load_index(self.avail + 2)?.wrapping_sub(self.last);
        ensure!(n <= self.size, "tablet queue overflow");
        Ok(n)
    }
    fn slot(&self, i: u16) -> u64 {
        u64::from(self.last.wrapping_add(i) % self.size)
    }
    // Linux posts one 8-byte virtio_input_event per direct descriptor.
    fn buffer(&self, ram: &Ram, i: u16, writable: bool) -> Result<(u16, u64)> {
        let id = u16::from_le_bytes(ram.read(self.avail + 4 + 2 * self.slot(i))?);
        ensure!(id < self.size, "bad tablet descriptor id");
        let d = self.desc + 16 * u64::from(id);
        let addr = u64::from_le_bytes(ram.read(d)?);
        let len = u32::from_le_bytes(ram.read(d + 8)?);
        let flags = u16::from_le_bytes(ram.read(d + 12)?);
        ensure!(
            flags == if writable { 2 } else { 0 } && len == 8,
            "bad tablet event descriptor"
        );
        ram.check_range(addr, 8)?;
        Ok((id, addr))
    }
    fn complete(&mut self, ram: &Ram, id: u16, written: u32) -> Result<()> {
        let slot = self.used + 4 + 8 * self.slot(0);
        ram.put(slot, &u32::from(id).to_le_bytes())?;
        ram.put(slot + 4, &written.to_le_bytes())?;
        self.last = self.last.wrapping_add(1);
        Ok(())
    }
    fn publish(&self, ram: &Ram) -> Result<bool> {
        ram.store_index(self.used + 2, self.last)?;
        Ok(u16::from_le_bytes(ram.read(self.avail)?) & 1 == 0)
    }
}

#[derive(Clone, Copy)]
struct Report {
    x: u16,
    y: u16,
    buttons: u8,
    wheel: i16,
}
impl Report {
    fn events(self, previous: u8) -> ([[u8; 8]; 7], usize) {
        let mut events = [[0; 8]; 7];
        let mut count = 0;
        let mut add = |kind: u16, code: u16, value: i32| {
            let e = &mut events[count];
            e[..2].copy_from_slice(&kind.to_le_bytes());
            e[2..4].copy_from_slice(&code.to_le_bytes());
            e[4..].copy_from_slice(&value.to_le_bytes());
            count += 1;
        };
        add(3, 0, self.x.into());
        add(3, 1, self.y.into());
        for i in 0..3 {
            if (self.buttons ^ previous) & (1 << i) != 0 {
                add(1, 0x110 + i, i32::from((self.buttons >> i) & 1));
            }
        }
        if self.wheel != 0 {
            add(2, 8, self.wheel.into());
        }
        add(0, 0, 0); // SYN_REPORT
        (events, count)
    }
}

#[derive(Default)]
struct Transport {
    feature_select: u32,
    driver_select: u32,
    features: u64,
    status: u8,
    isr: u8,
    selected: u16,
    queues: [Ring; 2],
    select: u8,
    subsel: u8,
    buttons: u8,
    posted: bool,
    pending: VecDeque<Report>,
}
pub struct Tablet {
    config: [u8; 256],
    probing: bool,
    state: Transport,
}
impl Tablet {
    pub fn new() -> Self {
        let mut c = [0u8; 256];
        c[..4].copy_from_slice(&0x10521af4u32.to_le_bytes());
        c[4] = 5;
        c[6] = 0x10; // capability list
        c[8] = 1;
        c[10] = 2;
        c[11] = 9; // input controller, mouse
        c[16..20].copy_from_slice(&0x1301u32.to_le_bytes());
        c[44..48].copy_from_slice(&0x00121af4u32.to_le_bytes());
        c[52] = 0x40;
        c[60] = IRQ;
        c[61] = 1;
        for (pos, next, kind, offset, len) in [
            (0x40, 0x50, 1, 0, 56),
            (0x50, 0x64, 2, NOTIFY, 4),
            (0x64, 0x74, 3, ISR, 1),
            (0x74, PCI_CFG as u8, 4, DEVICE, 136),
            (PCI_CFG, 0, 5, 0, 0),
        ] {
            let size = if kind == 2 || kind == 5 { 20 } else { 16 };
            c[pos..pos + 4].copy_from_slice(&[9, next, size, kind]);
            c[pos + 8] = offset as u8;
            c[pos + 12] = len;
        }
        c[0x60] = 2; // queue_notify_off multiplier
        Self {
            config: c,
            probing: false,
            state: Transport::default(),
        }
    }
    pub fn offset(&self, port: u16) -> Option<usize> {
        (self.config[4] & 1 != 0 && self.config[17] >= 0x10 && (port >> 8) as u8 == self.config[17])
            .then_some(usize::from(port & 255))
    }
    pub fn pci(
        &mut self,
        ram: &Ram,
        off: usize,
        width: u8,
        write: Option<u32>,
    ) -> (u32, Option<u8>) {
        if off >= PCI_CFG + 16 && off + width as usize <= PCI_CFG + 20 {
            let bar = self.config[PCI_CFG + 4];
            let offset = extract(&self.config, PCI_CFG + 8, 4) as usize;
            let len = extract(&self.config, PCI_CFG + 12, 4) as usize;
            if bar != 0
                || !matches!(len, 1 | 2 | 4)
                || !offset.is_multiple_of(len)
                || offset + len > DEVICE + 136
            {
                return (u32::MAX, None);
            }
            if let Some(v) = write {
                self.config[off..off + width as usize]
                    .copy_from_slice(&v.to_le_bytes()[..width as usize]);
            }
            let data = write.map(|_| extract(&self.config, PCI_CFG + 16, len as u8));
            let (value, irq) = self.io(ram, offset, len as u8, data);
            if write.is_none() {
                self.config[PCI_CFG + 16..PCI_CFG + 20].copy_from_slice(&value.to_le_bytes());
            }
            return (extract(&self.config, off, width), irq);
        }
        if let Some(v) = write {
            match off {
                4 => self.config[4] = v as u8 & 5,
                16 if width == 4 => {
                    self.probing = v & !3 == 0xffff_fffc;
                    if !self.probing {
                        self.config[17] = (v >> 8) as u8;
                    }
                }
                _ if (off == PCI_CFG + 4 && width == 1)
                    || (off >= PCI_CFG + 8 && off + width as usize <= PCI_CFG + 16) =>
                {
                    self.config[off..off + width as usize]
                        .copy_from_slice(&v.to_le_bytes()[..width as usize]);
                }
                _ => (),
            }
        }
        if off == 16 && self.probing {
            return (0xffff_ff01, None);
        }
        (extract(&self.config, off, width), None)
    }
    pub fn ready(&self) -> bool {
        self.state.enabled() && self.state.posted
    }
    pub fn push(&mut self, x: u16, y: u16, buttons: u8, wheel: i16) {
        if !self.ready() {
            return;
        }
        let q = &mut self.state.pending;
        let report = Report {
            x: x.min(AXIS_MAX),
            y: y.min(AXIS_MAX),
            buttons: buttons & 7,
            wheel,
        };
        if let Some(last) = q.back_mut()
            && last.buttons == report.buttons
            && last.wheel == 0
            && wheel == 0
        {
            *last = report;
            return;
        }
        // Bound host memory on a stalled guest and always retain the final release.
        if q.len() == 128 {
            q.pop_front();
        }
        q.push_back(report);
    }
    fn finish(&mut self, old: u8, result: Result<u32>) -> (u32, Option<u8>) {
        let value = result.unwrap_or_else(|error| {
            tracing::warn!(%error,"disabling invalid tablet queue");
            self.state.status |= NEEDS_RESET;
            self.state.isr |= 2;
            self.state.pending.clear();
            0
        });
        (value, (old == 0 && self.state.isr != 0).then_some(IRQ))
    }
    pub fn poll(&mut self, ram: &Ram) -> Option<u8> {
        if self.state.pending.is_empty() {
            return None;
        }
        let old = self.state.isr;
        let result = self.state.process(ram, 0).map(|_| 0);
        self.finish(old, result).1
    }
    pub fn io(
        &mut self,
        ram: &Ram,
        off: usize,
        width: u8,
        write: Option<u32>,
    ) -> (u32, Option<u8>) {
        let old = self.state.isr;
        let result = self.state.access(ram, off, width, write);
        self.finish(old, result)
    }
}

impl Transport {
    fn enabled(&self) -> bool {
        self.status & (DRIVER_OK | FEATURES_OK | NEEDS_RESET | FAILED) == DRIVER_OK | FEATURES_OK
            && self.queues.iter().all(|q| q.enabled)
    }
    fn process(&mut self, ram: &Ram, index: usize) -> Result<()> {
        if !self.enabled() || index > 1 {
            return Ok(());
        }
        let q = &mut self.queues[index];
        let mut available = q.available(ram)?;
        if available == 0 {
            return Ok(());
        }
        let start = q.last;
        if index == 1 {
            // No LEDs or outputs advertised. Acknowledge valid status buffers.
            for _ in 0..available {
                let (id, _) = q.buffer(ram, 0, false)?;
                q.complete(ram, id, 0)?;
            }
        } else {
            self.posted = true;
            while let Some(report) = self.pending.front() {
                let (events, n) = report.events(self.buttons);
                if usize::from(available) < n {
                    break;
                }
                // Publish a whole synchronization frame together or wait for buffers.
                let mut buffers = [(0, 0); 7];
                for (i, buf) in buffers[..n].iter_mut().enumerate() {
                    *buf = q.buffer(ram, i as u16, true)?;
                }
                for ((id, addr), event) in buffers[..n].iter().zip(events) {
                    ram.put(*addr, &event)?;
                    q.complete(ram, *id, 8)?;
                }
                available -= n as u16;
                self.buttons = report.buttons;
                self.pending.pop_front();
            }
        }
        if q.last != start && q.publish(ram)? {
            self.isr |= 1;
        }
        Ok(())
    }
    fn device_config(&self) -> [u8; 136] {
        let mut config = [0; 136];
        config[0] = self.select;
        config[1] = self.subsel;
        let u = &mut config[8..];
        config[2] = match (self.select, self.subsel) {
            (1, 0) => {
                u[..NAME.len()].copy_from_slice(NAME);
                NAME.len() as u8
            }
            (3, 0) => {
                u[..8].copy_from_slice(&[6, 0, 0xf4, 0x1a, 0x52, 0x10, 1, 0]);
                8
            }
            (0x11, 1) => {
                u[0x110 / 8] = 7;
                35
            } // BTN_LEFT, BTN_RIGHT, BTN_MIDDLE
            (0x11, 2) => {
                u[1] = 1;
                2
            } // REL_WHEEL
            (0x11, 3) => {
                u[0] = 3;
                1
            } // ABS_X, ABS_Y
            (0x12, 0 | 1) => {
                u[4..6].copy_from_slice(&AXIS_MAX.to_le_bytes());
                20
            }
            _ => 0,
        };
        config
    }
    fn access(&mut self, ram: &Ram, off: usize, width: u8, write: Option<u32>) -> Result<u32> {
        if off >= DEVICE {
            match (off, width, write) {
                (DEVICE, 1, Some(v)) => self.select = v as u8,
                (65, 1, Some(v)) => self.subsel = v as u8,
                _ => (),
            }
            return Ok(extract(&self.device_config(), off - DEVICE, width));
        }
        if let Some(v) = write {
            match (off, width) {
                (0, 4) => self.feature_select = v,
                (8, 4) => self.driver_select = v,
                (12, 4) if self.driver_select < 2 && self.status & FEATURES_OK == 0 => {
                    let shift = 32 * self.driver_select;
                    self.features =
                        (self.features & !(0xffff_ffffu64 << shift)) | (u64::from(v) << shift);
                }
                (20, 1) if v == 0 => *self = Self::default(),
                (20, 1) => {
                    self.status = v as u8 | (self.status & NEEDS_RESET);
                    if self.features != VERSION_1 {
                        self.status &= !(FEATURES_OK | DRIVER_OK);
                    }
                }
                (22, 2) => self.selected = v as u16,
                (NOTIFY | 58, 2) => self.process(ram, v as usize)?,
                _ => {
                    if let Some(q) = self.queues.get_mut(self.selected as usize)
                        && !q.enabled
                    {
                        match (off, width) {
                            (24, 2) => q.size = v as u16,
                            (28, 2) if v == 1 => q.enable(ram)?,
                            (32 | 36 | 40 | 44 | 48 | 52, 4) => {
                                let addr = match off {
                                    32 | 36 => &mut q.desc,
                                    40 | 44 => &mut q.avail,
                                    _ => &mut q.used,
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
        let q = self.queues.get(self.selected as usize);
        Ok(match off {
            0 => self.feature_select,
            4 => u32::from(self.feature_select == 1),
            8 => self.driver_select,
            12 if self.driver_select < 2 => (self.features >> (32 * self.driver_select)) as u32,
            16 | 26 => 0xffff, // no MSI-X
            18 => 2,
            20 => self.status.into(),
            22 | 30 => self.selected.into(),
            24 => q.map_or(0, |q| q.size.into()),
            28 => q.map_or(0, |q| q.enabled.into()),
            32 | 36 | 40 | 44 | 48 | 52 => q.map_or(0, |q| {
                let addr = match off {
                    32 | 36 => q.desc,
                    40 | 44 => q.avail,
                    _ => q.used,
                };
                (addr >> (8 * (off % 8))) as u32
            }),
            ISR => std::mem::take(&mut self.isr).into(),
            _ => 0,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup(ram: &Ram) -> Result<Tablet> {
        let mut dev = Tablet::new();
        for (off, width, v) in [(20, 1, 3), (8, 4, 1), (12, 4, 1), (20, 1, 11)] {
            dev.io(ram, off, width, Some(v));
        }
        for index in 0..2 {
            let base = 0x1000 + index * 0x4000;
            for (off, width, v) in [
                (22, 2, index),
                (24, 2, 8),
                (32, 4, base),
                (40, 4, base + 0x1000),
                (48, 4, base + 0x2000),
                (28, 2, 1),
            ] {
                dev.io(ram, off, width, Some(v));
            }
            for i in 0..8u16 {
                let d = u64::from(base) + u64::from(i) * 16;
                let buf = u64::from(base) + 0x3000 + u64::from(i) * 8;
                ram.put(d, &buf.to_le_bytes())?;
                ram.put(d + 8, &8u32.to_le_bytes())?;
                ram.put(d + 12, &(if index == 0 { 2u16 } else { 0 }).to_le_bytes())?;
                ram.put(
                    u64::from(base) + 0x1004 + u64::from(i) * 2,
                    &i.to_le_bytes(),
                )?;
            }
        }
        dev.io(ram, 20, 1, Some(15));
        Ok(dev)
    }

    #[test]
    fn pci_capabilities_and_negotiation() -> Result<()> {
        let ram = Ram::new(8 << 20)?;
        let mut dev = Tablet::new();
        assert_eq!(dev.pci(&ram, 0, 4, None).0, 0x10521af4);
        dev.pci(&ram, 16, 4, Some(u32::MAX));
        assert_eq!(dev.pci(&ram, 16, 4, None).0, 0xffff_ff01);
        dev.pci(&ram, 16, 4, Some(0x1401));
        assert_eq!(dev.offset(0x1300), None);
        assert_eq!(dev.offset(0x14ff), Some(255));
        let mut cap = dev.pci(&ram, 52, 1, None).0 as usize;
        for kind in 1..=5 {
            assert_eq!(dev.pci(&ram, cap, 1, None).0, 9);
            assert_eq!(dev.pci(&ram, cap + 3, 1, None).0, kind);
            cap = dev.pci(&ram, cap + 1, 1, None).0 as usize;
        }
        assert_eq!(cap, 0);
        dev.io(&ram, 20, 1, Some(15));
        assert_eq!(dev.io(&ram, 20, 1, None).0, 3);
        dev.io(&ram, 0, 4, Some(1));
        dev.pci(&ram, PCI_CFG + 8, 4, Some(4));
        dev.pci(&ram, PCI_CFG + 12, 4, Some(4));
        assert_eq!(dev.pci(&ram, PCI_CFG + 16, 4, None).0, 1);
        dev.io(&ram, DEVICE, 1, Some(0x12));
        assert_eq!(dev.io(&ram, DEVICE + 12, 4, None).0, 32767);
        dev.io(&ram, DEVICE, 1, Some(0x11));
        dev.io(&ram, DEVICE + 1, 1, Some(1));
        assert_eq!(dev.io(&ram, DEVICE + 8 + 34, 1, None).0, 7);
        Ok(())
    }

    #[test]
    fn whole_reports_interrupt_replenish_and_reset() -> Result<()> {
        let ram = Ram::new(8 << 20)?;
        let mut dev = setup(&ram)?;
        assert!(!dev.ready());
        ram.store_index(0x2002, 6)?;
        dev.io(&ram, NOTIFY, 2, Some(0));
        assert!(dev.ready());
        dev.push(42, 65535, 7, -1);
        assert_eq!(dev.poll(&ram), None);
        assert_eq!(ram.load_index(0x3002)?, 0);
        ram.store_index(0x2002, 8)?;
        assert_eq!(dev.poll(&ram), Some(IRQ));
        assert_eq!(ram.load_index(0x3002)?, 7);
        assert_eq!(ram.read::<8>(0x4000)?, [3, 0, 0, 0, 42, 0, 0, 0]);
        assert_eq!(ram.read::<8>(0x4008)?, [3, 0, 1, 0, 255, 127, 0, 0]);
        for i in 0..3 {
            assert_eq!(
                ram.read::<8>(0x4010 + 8 * i)?,
                [1, 0, 16 + i as u8, 1, 1, 0, 0, 0]
            );
        }
        assert_eq!(ram.read::<8>(0x4028)?, [2, 0, 8, 0, 255, 255, 255, 255]);
        assert_eq!(ram.read::<8>(0x4030)?, [0; 8]);
        assert_eq!(dev.io(&ram, ISR, 1, None).0, 1);
        assert_eq!(dev.io(&ram, ISR, 1, None).0, 0);
        dev.push(42, 200, 0, 0);
        ram.store_index(0x2002, 15)?;
        assert_eq!(dev.io(&ram, NOTIFY, 2, Some(0)).1, Some(IRQ));
        assert_eq!(ram.load_index(0x3002)?, 13);
        assert_eq!(ram.read::<8>(0x4008)?, [1, 0, 16, 1, 0, 0, 0, 0]);
        ram.store_index(0x6002, 1)?;
        dev.io(&ram, NOTIFY + 2, 2, Some(1));
        assert_eq!(ram.load_index(0x7002)?, 1);
        dev.io(&ram, 20, 1, Some(0));
        assert!(!dev.ready());
        assert_eq!(dev.io(&ram, ISR, 1, None).0, 0);
        assert_eq!(dev.io(&ram, 28, 2, None).0, 0);
        Ok(())
    }

    #[test]
    fn invalid_queues_request_reset_without_partial_report() -> Result<()> {
        let ram = Ram::new(8 << 20)?;
        for (off, bad) in [
            (24, 0),
            (24, 3),
            (24, 128),
            (32, 17),
            (36, u32::MAX),
            (40, 3),
            (48, 2),
        ] {
            let mut dev = Tablet::new();
            dev.io(&ram, off, if off == 24 { 2 } else { 4 }, Some(bad));
            assert_eq!(dev.io(&ram, 28, 2, Some(1)).1, Some(IRQ));
            assert_eq!(dev.io(&ram, ISR, 1, None).0, 2);
            assert!(!dev.ready());
        }
        for (off, v) in [
            (0x100c, 3),
            (0x1018, 4),
            (0x2004, 8),
            (0x1020, u32::MAX),
            (0x2002, 9),
        ] {
            let mut dev = setup(&ram)?;
            ram.store_index(0x2002, 8)?;
            dev.io(&ram, NOTIFY, 2, Some(0));
            dev.push(0, 0, 1, 0);
            ram.put(off, &v.to_le_bytes())?;
            assert_eq!(dev.poll(&ram), Some(IRQ));
            assert_eq!(ram.load_index(0x3002)?, 0);
            assert_ne!(dev.state.status & NEEDS_RESET, 0);
            assert!(!dev.ready());
        }
        Ok(())
    }
}
