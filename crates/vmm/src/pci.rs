//! PCI bus and legacy virtio block/network transport. Fixed slots keep device identity stable
//! when the ISO or the network adapter is absent.
use super::{
    block::{Block, SEG_MAX, SIZE_MAX},
    fs::{self, Fs},
    gpu::{self, Gpu},
    machine::Ram,
    net::Nic,
    queue::{Q, Queue},
    serial::{self, Serial},
    sound::{self, Sound},
    tablet::{IRQ, Tablet},
};
use anyhow::Result;
use bluevm_core::Disk;
use std::fs::File;

const RO: u32 = 1 << 5;
const BLOCK_LIMITS: u32 = (1 << 1) | (1 << 2); // VIRTIO_BLK_F_SIZE_MAX and SEG_MAX
const FLUSH: u32 = 1 << 9;
const MAC: u32 = 1 << 5;
const DRIVER_OK: u8 = 4;
const NET_IRQ: u8 = 5;

pub struct Pci {
    address: u32,
    disk: Function,
    iso: Option<Function>,
    net: Option<Function>,
    pub tablet: Tablet,
    sound: Option<Sound>,
    fs: Option<Fs>,
    pub gpu: Option<Gpu>,
    pub serial: Option<Serial>,
}

enum Device {
    Block(Block),
    Net(Nic),
}

pub struct Function {
    device: Device,
    config: [u8; 256],
    probing: bool,
    queues: Vec<Queue>,
    selected: u16,
    status: u8,
    isr: u8,
    offered: u32,
    features: u32,
}

impl Pci {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        disk: Disk,
        iso: Option<File>,
        net: Option<Nic>,
        sound: Option<Sound>,
        fs: Option<Fs>,
        gpu: Option<Gpu>,
        serial: Option<Serial>,
    ) -> Result<Self> {
        Ok(Self {
            address: 0,
            disk: Function::block(disk, false),
            iso: iso
                .map(Disk::raw)
                .transpose()?
                .map(|d| Function::block(d, true)),
            net: net.map(Function::network),
            tablet: Tablet::new(),
            sound,
            fs,
            gpu,
            serial,
        })
    }

    pub fn close(self) -> Result<()> {
        if let Device::Block(block) = self.disk.device {
            block.disk.close()?;
        }
        Ok(())
    }

    pub fn elcr_low(&self) -> u8 {
        (1 << IRQ)
            | if self.net.is_some() { 1 << NET_IRQ } else { 0 }
            | if self.sound.is_some() {
                1 << sound::IRQ
            } else {
                0
            }
            | if self.serial.is_some() {
                1 << serial::IRQ
            } else {
                0
            }
    }

    pub fn elcr_high(&self) -> u8 {
        0x0e | if self.fs.is_some() {
            1 << (fs::IRQ - 8)
        } else {
            0
        } | if self.gpu.is_some() {
            1 << (gpu::IRQ - 8)
        } else {
            0
        }
    }

    pub fn poll_fs(&mut self, ram: &Ram) -> Option<u8> {
        self.fs.as_mut().and_then(|f| f.poll(ram))
    }

    pub fn poll_serial(&mut self, ram: &Ram) -> Option<u8> {
        self.serial.as_mut().and_then(|s| s.poll(ram))
    }

    pub fn sync_clipboard(&mut self, visible: bool) {
        if let Some(s) = self.serial.as_mut() {
            s.sync_active(visible);
        }
    }

    pub fn poll_sound(&mut self, ram: &Ram) -> Option<u8> {
        self.sound.as_mut().and_then(|s| s.poll(ram))
    }

    pub fn poll_network(&mut self, ram: &Ram) -> Result<Option<u8>> {
        let Some(f) = self.net.as_mut() else {
            return Ok(None);
        };
        if let Device::Net(nic) = &f.device
            && f.status & DRIVER_OK != 0
            && nic.has_rx()
            && f.queues[0].pfn != 0
        {
            let old = f.isr;
            f.process(ram, 0)?;
            if f.isr != old {
                return Ok(Some(f.config[60]));
            }
        }
        Ok(None)
    }

    pub fn access(
        &mut self,
        ram: &Ram,
        port: u16,
        width: u8,
        write: Option<u32>,
    ) -> Result<(u32, Option<u8>)> {
        if port == 0xcf8 {
            if let Some(v) = write {
                self.address = v
            }
            return Ok((self.address, None));
        }
        if (0xcfc..=0xcff).contains(&port) {
            let offset = ((self.address & 252) + u32::from(port - 0xcfc)) as usize;
            let dev = self.address >> 11 & 31;
            let data = if self.address & 0xffff0700 != 0x80000000 || offset + width as usize > 256 {
                u32::MAX
            } else if dev == 0 {
                let mut cfg = [0u8; 256];
                cfg[..4].copy_from_slice(&0x12378086u32.to_le_bytes());
                cfg[11] = 6;
                extract(&cfg, offset, width)
            } else {
                if dev == 4 {
                    return Ok(self.tablet.pci(ram, offset, width, write));
                }
                if dev == 5 {
                    return Ok(self
                        .sound
                        .as_mut()
                        .map_or((u32::MAX, None), |s| s.pci(ram, offset, width, write)));
                }
                if dev == 6 {
                    return Ok(self
                        .fs
                        .as_mut()
                        .map_or((u32::MAX, None), |f| f.pci(ram, offset, width, write)));
                }
                if dev == 7 {
                    return Ok(self
                        .gpu
                        .as_mut()
                        .map_or((u32::MAX, None), |g| g.pci(ram, offset, width, write)));
                }
                if dev == 8 {
                    return Ok(self
                        .serial
                        .as_mut()
                        .map_or((u32::MAX, None), |s| s.pci(ram, offset, width, write)));
                }
                let function = match dev {
                    1 => Some(&mut self.disk),
                    2 => self.iso.as_mut(),
                    3 => self.net.as_mut(),
                    _ => None,
                };
                function.map_or(u32::MAX, |f| f.pci(offset, width, write))
            };
            return Ok((data, None));
        }
        if let Some(off) = self.tablet.offset(port) {
            return Ok(self.tablet.io(ram, off, width, write));
        }
        if let Some(sound) = self.sound.as_mut()
            && let Some(off) = sound.offset(port)
        {
            return Ok(sound.io(ram, off, width, write));
        }
        if let Some(fs) = self.fs.as_mut()
            && let Some(off) = fs.offset(port)
        {
            return Ok(fs.io(ram, off, width, write));
        }
        if let Some(gpu) = self.gpu.as_mut()
            && let Some(off) = gpu.offset(port)
        {
            return Ok(gpu.io(ram, off, width, write));
        }
        if let Some(serial) = self.serial.as_mut()
            && let Some(off) = serial.offset(port)
        {
            return Ok(serial.io(ram, off, width, write));
        }
        for f in [Some(&mut self.disk), self.iso.as_mut(), self.net.as_mut()]
            .into_iter()
            .flatten()
        {
            let base = u16::from_le_bytes([f.config[16] & 0xc0, f.config[17]]);
            if base >= 0x1000 && port >= base && port - base < 64 {
                let old = f.isr;
                let ret = f.io(ram, port - base, width, write)?;
                return Ok((ret, (old == 0 && f.isr != 0).then_some(f.config[60])));
            }
        }
        Ok((u32::MAX, None))
    }
}

pub(super) fn extract(bytes: &[u8], off: usize, n: u8) -> u32 {
    let mut buf = [0; 4];
    if let Some(slice) = bytes.get(off..off + n as usize) {
        buf[..n as usize].copy_from_slice(slice);
    }
    u32::from_le_bytes(buf)
}

impl Function {
    pub fn block(disk: Disk, ro: bool) -> Self {
        let device = Device::Block(Block::new(disk, ro));
        Self::new(
            device,
            if ro { 0x11 } else { 0x10 },
            if ro { 11 } else { 10 },
        )
    }
    fn network(nic: Nic) -> Self {
        Self::new(Device::Net(nic), 0x12, NET_IRQ)
    }
    fn new(device: Device, bar_high: u8, irq: u8) -> Self {
        let (id, class, subsystem, count, offered) = match &device {
            Device::Block(b) => (
                0x1001u16,
                1,
                2,
                1,
                BLOCK_LIMITS | if b.ro { RO } else { FLUSH },
            ),
            Device::Net(_) => (0x1000, 2, 1, 2, MAC),
        };
        let mut c = [0; 256];
        c[..2].copy_from_slice(&0x1af4u16.to_le_bytes());
        c[2..4].copy_from_slice(&id.to_le_bytes());
        c[4] = 5;
        c[11] = class;
        c[16] = 1;
        c[17] = bar_high;
        c[44..46].copy_from_slice(&0x1af4u16.to_le_bytes());
        c[46] = subsystem;
        c[60] = irq;
        c[61] = 1;
        Self {
            device,
            config: c,
            probing: false,
            queues: vec![Queue::default(); count],
            selected: 0,
            status: 0,
            isr: 0,
            offered,
            features: 0,
        }
    }
    fn pci(&mut self, off: usize, n: u8, val: Option<u32>) -> u32 {
        if let Some(v) = val {
            match off {
                4 => self.config[4] = v as u8,
                16 if n == 4 => {
                    self.probing = v & !3 == 0xffff_fffc;
                    if !self.probing {
                        self.config[16..20].copy_from_slice(&((v & 0xffc0) | 1).to_le_bytes());
                    }
                }
                60 if (3..16).contains(&v) => self.config[60] = v as u8,
                _ => (),
            }
        }
        if self.probing && off == 16 {
            return 0xffff_ffc1;
        }
        extract(&self.config, off, n)
    }
    pub fn io(&mut self, ram: &Ram, port: u16, width: u8, val: Option<u32>) -> Result<u32> {
        let queue = self.queues.get_mut(usize::from(self.selected));
        if let Some(v) = val {
            match port {
                4 => self.features = v & self.offered,
                8 => {
                    if let Some(q) = queue {
                        *q = Queue { pfn: v, last: 0 };
                    }
                }
                14 => self.selected = v as u16,
                16 => self.process(ram, v as usize)?,
                18 => {
                    self.status = v as u8;
                    if self.status == 0 {
                        self.queues.fill(Queue::default());
                        self.isr = 0;
                        self.selected = 0;
                        self.features = 0;
                        if let Device::Net(nic) = &mut self.device {
                            nic.reset();
                        }
                    }
                }
                _ => (),
            }
            return Ok(0);
        }
        Ok(match port {
            0 => self.offered,
            4 => self.features,
            8 => queue.map_or(0, |q| q.pfn),
            12 if queue.is_some() => u32::from(Q),
            14 => u32::from(self.selected),
            18 => u32::from(self.status),
            19 => u32::from(std::mem::take(&mut self.isr)),
            20.. => {
                let off = usize::from(port - 20);
                match &self.device {
                    Device::Block(b) => {
                        let mut config = [0u8; 16];
                        config[..8].copy_from_slice(&b.capacity.to_le_bytes());
                        config[8..12].copy_from_slice(&SIZE_MAX.to_le_bytes());
                        config[12..].copy_from_slice(&SEG_MAX.to_le_bytes());
                        extract(&config, off, width)
                    }
                    Device::Net(n) => extract(&n.mac, off, width),
                }
            }
            _ => 0,
        })
    }
    fn process(&mut self, ram: &Ram, index: usize) -> Result<()> {
        let Some(queue) = self.queues.get_mut(index) else {
            return Ok(());
        };
        if queue.pfn == 0 {
            return Ok(());
        }
        let old = queue.last;
        match &mut self.device {
            Device::Block(b) => b.process(ram, queue)?,
            Device::Net(n) => {
                if self.status & DRIVER_OK == 0 {
                    return Ok(());
                }
                if let Err(e) = n.process(ram, queue, index) {
                    tracing::warn!(queue=index, error=%e, "disabling invalid network queue");
                    queue.pfn = 0;
                    self.status |= 64; // DEVICE_NEEDS_RESET
                    self.isr |= 2;
                }
            }
        }
        if queue.last != old {
            self.isr |= 1;
        }
        Ok(())
    }
}
