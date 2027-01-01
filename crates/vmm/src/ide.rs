//! Legacy Intel PIIX3 PCI-IDE controller (`8086:7010`) with two channels
//! (primary `0x1F0`/`0x3F6`/IRQ 14 for the ATA system disk, secondary
//! `0x170`/`0x376`/IRQ 15 for the ATAPI CD-ROM) and Bus Master DMA (BAR4).
//! Used only for legacy BIOS VMs that lack VirtIO or AHCI boot drivers (e.g.
//! ReactOS).
use crate::{
    cdrom::{self, Reply, Sense},
    disc::{self, Disc, DiscId, Link, Tray},
    machine::Ram,
    pci::extract,
    storage::FlushPolicy,
};
use anyhow::{Context, Result, ensure};
use bluevm_core::Disk;
use serde::{Deserialize, Serialize};
use std::{fs::File, os::windows::fs::FileExt, path::Path, sync::Arc};

const SECTOR: usize = 512;
const CD_SECTOR: usize = cdrom::SECTOR;
const PRIMARY_CMD: u16 = 0x1f0;
const PRIMARY_CTRL: u16 = 0x3f6;
const SECONDARY_CMD: u16 = 0x170;
const SECONDARY_CTRL: u16 = 0x376;
const IRQ_PRIMARY: u8 = 14;
const IRQ_SECONDARY: u8 = 15;

// ATA status register bits.
const SR_ERR: u8 = 0x01;
const SR_DRQ: u8 = 0x08;
const SR_DSC: u8 = 0x10;
const SR_DRDY: u8 = 0x40;
const SR_READY: u8 = SR_DRDY | SR_DSC; // 0x50

// ATA error register bits.
const ERR_ABRT: u8 = 0x04;

// Device control bits.
const DC_NIEN: u8 = 0x02;
const DC_SRST: u8 = 0x04;
const DC_HOB: u8 = 0x80;

// BMIDE status bits.
const BM_ST_ACTIVE: u8 = 0x01;
const BM_ST_ERROR: u8 = 0x02;
const BM_ST_IRQ: u8 = 0x04;
const BM_ST_DMA0_CAP: u8 = 0x20;

// Legacy CHS geometry reported for ATA IDENTIFY.
const CHS_HEADS: u64 = 16;
const CHS_SECTORS: u64 = 63;

// PCI command bits.
const PCI_CMD_IO: u16 = 0x0001;
const PCI_CMD_MASTER: u16 = 0x0004;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum Mode {
    Idle,
    PioRead,
    PioWrite,
    PacketCmd,
    DmaRead,
    DmaWrite,
}

#[derive(Clone, Default, Serialize, Deserialize)]
struct Regs {
    features: [u8; 2],
    sector_count: [u8; 2],
    lba_low: [u8; 2],
    lba_mid: [u8; 2],
    lba_high: [u8; 2],
    drive_head: u8,
    dev_ctrl: u8,
    status: u8,
    error: u8,
    mult_sectors: u8,
    mode: Option<Mode>,
    buf: Vec<u8>,
    pos: usize,
    chunk_size: usize,
    chunk_end: usize,
    write_lba: u64,
    packet_dma: bool,
    packet_limit: usize,
    bm_cmd: u8,
    bm_status: u8,
    bm_prdt: u32,
}

impl Regs {
    fn new(atapi: bool) -> Self {
        let mut r = Self {
            mult_sectors: 16,
            bm_status: BM_ST_DMA0_CAP,
            mode: Some(Mode::Idle),
            ..Self::default()
        };
        r.reset(atapi);
        r
    }

    fn mode(&self) -> Mode {
        self.mode.unwrap_or(Mode::Idle)
    }

    fn set_mode(&mut self, mode: Mode) {
        self.mode = Some(mode);
    }

    fn reset(&mut self, atapi: bool) {
        self.error = 0x01;
        self.sector_count = [0x01, 0];
        self.lba_low = [0x01, 0];
        if atapi {
            self.lba_mid = [0x14, 0];
            self.lba_high = [0xeb, 0];
            self.status = 0x00;
        } else {
            self.lba_mid = [0x00, 0];
            self.lba_high = [0x00, 0];
            self.status = SR_READY;
        }
        self.set_mode(Mode::Idle);
        self.buf.clear();
        self.pos = 0;
        self.chunk_size = 0;
        self.chunk_end = 0;
        self.packet_dma = false;
        self.packet_limit = 0;
        self.bm_status &= !BM_ST_ACTIVE;
    }

    fn push_fifo(slot: &mut [u8; 2], v: u8) {
        slot[1] = slot[0];
        slot[0] = v;
    }

    fn read_fifo(&self, slot: &[u8; 2]) -> u8 {
        if self.dev_ctrl & DC_HOB != 0 {
            slot[1]
        } else {
            slot[0]
        }
    }

    fn slave_selected(&self) -> bool {
        self.drive_head & 0x10 != 0
    }

    fn lba28(&self) -> u64 {
        if self.drive_head & 0x40 != 0 {
            u64::from(self.lba_low[0])
                | u64::from(self.lba_mid[0]) << 8
                | u64::from(self.lba_high[0]) << 16
                | u64::from(self.drive_head & 0x0f) << 24
        } else {
            let cyl = u64::from(self.lba_mid[0]) | u64::from(self.lba_high[0]) << 8;
            let head = u64::from(self.drive_head & 0x0f);
            let sec = u64::from(self.lba_low[0].max(1)) - 1;
            (cyl * CHS_HEADS + head) * CHS_SECTORS + sec
        }
    }

    fn count28(&self) -> u32 {
        match self.sector_count[0] {
            0 => 256,
            n => u32::from(n),
        }
    }

    fn lba48(&self) -> u64 {
        u64::from(self.lba_low[0])
            | u64::from(self.lba_mid[0]) << 8
            | u64::from(self.lba_high[0]) << 16
            | u64::from(self.lba_low[1]) << 24
            | u64::from(self.lba_mid[1]) << 32
            | u64::from(self.lba_high[1]) << 40
    }

    fn count48(&self) -> u32 {
        let n = u32::from(self.sector_count[0]) | u32::from(self.sector_count[1]) << 8;
        if n == 0 { 65536 } else { n }
    }

    fn abort(&mut self, atapi: bool) {
        self.error = ERR_ABRT;
        self.status = SR_READY | SR_ERR;
        if atapi {
            self.lba_mid[0] = 0x14;
            self.lba_high[0] = 0xeb;
        }
        self.set_mode(Mode::Idle);
        self.buf.clear();
        self.pos = 0;
        self.chunk_end = 0;
    }

    fn set_signature(&mut self, atapi: bool) {
        self.lba_mid[0] = if atapi { 0x14 } else { 0x00 };
        self.lba_high[0] = if atapi { 0xeb } else { 0x00 };
    }
}

struct Cdrom {
    file: Option<File>,
    sectors: u32,
    sense: Sense,
    tray: cdrom::Tray,
    link: Option<Link>,
    disc: Option<(DiscId, u64)>,
}

impl Cdrom {
    fn open_file(file: File) -> Result<(u32, File)> {
        let len = file.metadata()?.len();
        let sectors = u32::try_from(len / CD_SECTOR as u64).context("ISO too large")?;
        Ok((sectors, file))
    }

    fn new_fixed(file: Option<File>) -> Result<Self> {
        let (sectors, file) = match file {
            Some(f) => {
                let (s, f) = Self::open_file(f)?;
                (s, Some(f))
            }
            None => (0, None),
        };
        Ok(Self {
            file,
            sectors,
            sense: Sense::default(),
            tray: cdrom::Tray::default(),
            link: None,
            disc: None,
        })
    }

    fn with_tray(tray: Tray) -> Result<Self> {
        let mut cd = Self::new_fixed(None)?;
        if let Some(disc) = tray.disc {
            let (sectors, file) = Self::open_file(disc.file)?;
            cd.sectors = sectors;
            cd.file = Some(file);
            cd.disc = Some((disc.id, disc.number));
        }
        cd.link = Some(tray.link);
        Ok(cd)
    }

    fn read_sectors(&self, sector: u32, count: u32) -> Result<Vec<u8>> {
        let file = self.file.as_ref().context("no disc in drive")?;
        let len = usize::try_from(u64::from(count) * CD_SECTOR as u64)?;
        let offset = u64::from(sector) * CD_SECTOR as u64;
        let mut buf = vec![0u8; len];
        let mut read = 0;
        while read < len {
            let n = file.seek_read(&mut buf[read..], offset + read as u64)?;
            ensure!(n > 0, "unexpected EOF reading CD-ROM sector {sector}");
            read += n;
        }
        Ok(buf)
    }
}

impl disc::Drive for Cdrom {
    fn tray(&mut self) -> &mut cdrom::Tray {
        &mut self.tray
    }

    fn has_disc(&self) -> bool {
        self.file.is_some()
    }

    fn load(&mut self, disc: Disc, _wake: Arc<dyn Fn() + Send + Sync>) -> Result<()> {
        ensure!(self.file.is_none(), "there is another disc in the drive");
        let (sectors, file) = Self::open_file(disc.file)?;
        self.sectors = sectors;
        self.file = Some(file);
        self.disc = Some((disc.id, disc.number));
        Ok(())
    }

    fn remove(&mut self, _ram: &Ram) -> Result<()> {
        self.file = None;
        self.disc = None;
        self.sectors = 0;
        self.tray.remove();
        Ok(())
    }
}

#[derive(Serialize, Deserialize)]
pub struct SavedIde {
    #[serde(with = "crate::state::array")]
    config: [u8; 256],
    #[serde(default)]
    probing_bar4: bool,
    primary: Regs,
    secondary: Regs,
    disk_sectors: u64,
    cd_sectors: u32,
    sense: Sense,
    #[serde(default)]
    cd_tray: cdrom::Tray,
    /// `Some(disc)` when the secondary drive has an ejectable tray.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tray: Option<Option<DiscId>>,
}

impl SavedIde {
    pub fn has_tray(&self) -> bool {
        self.tray.is_some()
    }
}

pub struct Ide {
    config: [u8; 256],
    probing_bar4: bool,
    primary: Regs,
    secondary: Regs,
    disk: Option<Disk>,
    disk_sectors: u64,
    flush: FlushPolicy,
    dirty: bool,
    cd: Cdrom,
    raised_irqs: u16,
}

impl Ide {
    pub fn new(
        disk: Disk,
        tray: Option<Tray>,
        iso: Option<(&Path, File)>,
        flush: FlushPolicy,
    ) -> Result<Self> {
        let disk_sectors = disk.capacity() / SECTOR as u64;
        let cd = match (tray, iso) {
            (Some(tray), _) => Cdrom::with_tray(tray)?,
            (None, Some((_, file))) => Cdrom::new_fixed(Some(file))?,
            (None, None) => Cdrom::new_fixed(None)?,
        };
        let mut config = [0u8; 256];
        // Intel 82371SB PIIX3 IDE controller.
        config[0..4].copy_from_slice(&0x7010_8086u32.to_le_bytes());
        config[4..6].copy_from_slice(&(PCI_CMD_IO | PCI_CMD_MASTER).to_le_bytes());
        // Prog-IF 0x80: legacy compatibility mode + Bus Master DMA capable.
        config[9..12].copy_from_slice(&[0x80, 0x01, 0x01]);
        // BAR4: 16-byte Bus Master IDE I/O window.
        config[0x20] = 0x01;
        config[44..48].copy_from_slice(&0x1100_1af4u32.to_le_bytes());
        // PIIX3 IDETIM: enable primary (0x41 bit 7) and secondary (0x43 bit 7).
        config[0x41] = 0x80;
        config[0x43] = 0x80;
        Ok(Self {
            config,
            probing_bar4: false,
            primary: Regs::new(false),
            secondary: Regs::new(true),
            disk: Some(disk),
            disk_sectors,
            flush,
            dirty: false,
            cd,
            raised_irqs: 0,
        })
    }

    pub fn config(&mut self, offset: usize, width: u8, write: Option<u32>) -> u32 {
        if let Some(value) = write {
            let bytes = value.to_le_bytes();
            let w = usize::from(width);
            if offset == 0x20 && width == 4 {
                self.probing_bar4 = value & !0x0f == 0xffff_fff0;
                if !self.probing_bar4 {
                    let bar = (value & 0xfff0) | 1;
                    self.config[0x20..0x24].copy_from_slice(&bar.to_le_bytes());
                }
            } else {
                for (i, &b) in bytes.iter().enumerate().take(w) {
                    let at = offset + i;
                    if at >= 256 {
                        break;
                    }
                    let mask = match at {
                        4 => (PCI_CMD_IO | PCI_CMD_MASTER) as u8,
                        0x20..=0x23 => 0,
                        0x40..=0x47 => 0xff,
                        _ => 0,
                    };
                    if mask != 0 {
                        self.config[at] = (self.config[at] & !mask) | (b & mask);
                    }
                }
            }
        }
        if self.probing_bar4 && offset == 0x20 && width == 4 {
            return 0xffff_fff1;
        }
        extract(&self.config, offset, width)
    }

    fn io_enabled(&self) -> bool {
        extract(&self.config, 4, 2) & u32::from(PCI_CMD_IO) != 0
    }

    fn bm_base(&self) -> u16 {
        (extract(&self.config, 0x20, 4) & 0xfff0) as u16
    }

    pub fn bm_offset(&self, port: u16) -> Option<usize> {
        let base = self.bm_base();
        (self.io_enabled() && base != 0 && (base..base.saturating_add(16)).contains(&port))
            .then(|| usize::from(port - base))
    }

    pub fn is_legacy_port(port: u16) -> bool {
        matches!(
            port,
            PRIMARY_CMD..=0x1f7 | PRIMARY_CTRL | SECONDARY_CMD..=0x177 | SECONDARY_CTRL
        )
    }

    pub fn take_irqs(&mut self) -> u16 {
        std::mem::take(&mut self.raised_irqs)
    }

    fn raise_irq(&mut self, secondary: bool) {
        let regs = if secondary {
            &mut self.secondary
        } else {
            &mut self.primary
        };
        regs.bm_status |= BM_ST_IRQ;
        if regs.dev_ctrl & DC_NIEN == 0 {
            let irq = if secondary {
                IRQ_SECONDARY
            } else {
                IRQ_PRIMARY
            };
            self.raised_irqs |= 1 << irq;
        }
    }

    pub fn io(&mut self, ram: &Ram, port: u16, width: u8, write: Option<u32>) -> Option<u32> {
        if let Some(off) = self.bm_offset(port) {
            return Some(self.bm_io(ram, off, width, write));
        }
        let (secondary, is_ctrl, off) = match port {
            PRIMARY_CMD..=0x1f7 => (false, false, port - PRIMARY_CMD),
            PRIMARY_CTRL => (false, true, 0),
            SECONDARY_CMD..=0x177 => (true, false, port - SECONDARY_CMD),
            SECONDARY_CTRL => (true, true, 0),
            _ => return None,
        };
        if is_ctrl {
            if let Some(v) = write {
                self.write_ctrl(secondary, v as u8);
                return Some(0);
            }
            let regs = self.regs(secondary);
            return Some(if regs.slave_selected() {
                0
            } else {
                u32::from(regs.status)
            });
        }
        if off == 0 {
            return Some(if let Some(v) = write {
                self.write_data(ram, secondary, width, v);
                0
            } else {
                self.read_data(secondary, width)
            });
        }
        if let Some(v) = write {
            self.write_reg(ram, secondary, off, v as u8);
            return Some(0);
        }
        Some(u32::from(self.read_reg(secondary, off)))
    }

    pub fn poll(&mut self, ram: &Ram) {
        if self.cd.link.is_some()
            && let Err(error) = disc::handle(&mut self.cd, |cd| cd.link.as_ref().unwrap(), ram)
        {
            tracing::warn!("IDE DVD drive command failed: {error:#}");
        }
    }

    pub fn sync(&mut self) -> Result<()> {
        if let Some(disk) = &self.disk
            && self.dirty
        {
            disk.flush()?;
            self.dirty = false;
        }
        Ok(())
    }

    pub fn detach(&mut self) -> Result<()> {
        self.sync()?;
        self.disk.take().context("IDE disk already detached")?;
        Ok(())
    }

    pub fn attach(&mut self, disk: Disk, flush: FlushPolicy) -> Result<()> {
        ensure!(
            self.disk.is_none() && disk.capacity() / SECTOR as u64 == self.disk_sectors,
            "IDE disk mismatch"
        );
        self.disk = Some(disk);
        self.flush = flush;
        Ok(())
    }

    pub fn close(mut self) -> Result<()> {
        self.sync()?;
        if let Some(disk) = self.disk {
            disk.close()?;
        }
        Ok(())
    }

    pub fn save(&self) -> SavedIde {
        SavedIde {
            config: self.config,
            probing_bar4: self.probing_bar4,
            primary: self.primary.clone(),
            secondary: self.secondary.clone(),
            disk_sectors: self.disk_sectors,
            cd_sectors: self.cd.sectors,
            sense: self.cd.sense,
            cd_tray: self.cd.tray.clone(),
            tray: self
                .cd
                .link
                .as_ref()
                .map(|_| self.cd.disc.as_ref().map(|(id, _)| id.clone())),
        }
    }

    pub fn restore(&mut self, saved: SavedIde) -> Result<()> {
        let has_tray = self.cd.link.is_some();
        ensure!(
            saved.disk_sectors == self.disk_sectors
                && saved.has_tray() == has_tray
                && (has_tray || saved.cd_sectors == self.cd.sectors),
            "saved IDE disk mismatch"
        );
        self.config = saved.config;
        self.probing_bar4 = saved.probing_bar4;
        self.primary = saved.primary;
        self.secondary = saved.secondary;
        self.cd.sense = saved.sense;
        self.cd.tray = saved.cd_tray;
        if let Some(before) = saved.tray {
            let now = self.cd.disc.as_ref().map(|(id, _)| id);
            self.cd.tray.compare(before.as_ref(), now);
        }
        Ok(())
    }

    fn regs(&self, secondary: bool) -> &Regs {
        if secondary {
            &self.secondary
        } else {
            &self.primary
        }
    }

    fn regs_mut(&mut self, secondary: bool) -> &mut Regs {
        if secondary {
            &mut self.secondary
        } else {
            &mut self.primary
        }
    }

    fn write_ctrl(&mut self, secondary: bool, v: u8) {
        let regs = self.regs_mut(secondary);
        let was_reset = regs.dev_ctrl & DC_SRST != 0;
        regs.dev_ctrl = v;
        if was_reset && v & DC_SRST == 0 {
            regs.reset(secondary);
        }
    }

    fn read_reg(&mut self, secondary: bool, off: u16) -> u8 {
        let regs = self.regs(secondary);
        if regs.slave_selected() {
            return match off {
                6 => regs.drive_head,
                _ => 0x00,
            };
        }
        match off {
            1 => regs.error,
            2 => regs.read_fifo(&regs.sector_count),
            3 => regs.read_fifo(&regs.lba_low),
            4 => regs.read_fifo(&regs.lba_mid),
            5 => regs.read_fifo(&regs.lba_high),
            6 => regs.drive_head,
            7 => {
                // Reading Status acknowledges legacy IRQ line.
                let status = regs.status;
                let irq = if secondary {
                    IRQ_SECONDARY
                } else {
                    IRQ_PRIMARY
                };
                self.raised_irqs &= !(1 << irq);
                status
            }
            _ => 0,
        }
    }

    fn write_reg(&mut self, ram: &Ram, secondary: bool, off: u16, v: u8) {
        let regs = self.regs_mut(secondary);
        match off {
            1 => Regs::push_fifo(&mut regs.features, v),
            2 => Regs::push_fifo(&mut regs.sector_count, v),
            3 => Regs::push_fifo(&mut regs.lba_low, v),
            4 => Regs::push_fifo(&mut regs.lba_mid, v),
            5 => Regs::push_fifo(&mut regs.lba_high, v),
            6 => regs.drive_head = v,
            7 if !regs.slave_selected() => {
                if secondary {
                    self.cmd_atapi(ram, v);
                } else {
                    self.cmd_ata(ram, v);
                }
            }
            _ => (),
        }
    }

    fn start_pio_read(&mut self, secondary: bool, data: Vec<u8>, chunk: usize) {
        let regs = self.regs_mut(secondary);
        let chunk = chunk.max(2).min(data.len());
        regs.buf = data;
        regs.pos = 0;
        regs.chunk_size = chunk;
        regs.chunk_end = chunk;
        regs.status = SR_READY | SR_DRQ;
        regs.error = 0;
        regs.set_mode(Mode::PioRead);
        if secondary {
            let [lo, hi] = (chunk as u16).to_le_bytes();
            regs.lba_mid[0] = lo;
            regs.lba_high[0] = hi;
            regs.sector_count[0] = 0x02; // CoD=0, IO=1
        }
        self.raise_irq(secondary);
    }

    fn start_pio_write(&mut self, secondary: bool, lba: u64, total_bytes: usize, chunk: usize) {
        let regs = self.regs_mut(secondary);
        regs.buf = vec![0u8; total_bytes];
        regs.pos = 0;
        regs.chunk_size = chunk.max(SECTOR).min(total_bytes);
        regs.chunk_end = regs.chunk_size;
        regs.write_lba = lba;
        regs.status = SR_READY | SR_DRQ;
        regs.error = 0;
        regs.set_mode(Mode::PioWrite);
    }

    fn cmd_ata(&mut self, ram: &Ram, cmd: u8) {
        let sectors = self.disk_sectors;
        let (lba28, count28, lba48, count48, feat, sc0, mult) = {
            let r = &self.primary;
            (
                r.lba28(),
                r.count28(),
                r.lba48(),
                r.count48(),
                r.features[0],
                r.sector_count[0],
                usize::from(r.mult_sectors.max(1)),
            )
        };
        match cmd {
            0xec => {
                let id = identify_disk(sectors);
                self.start_pio_read(false, id.to_vec(), SECTOR);
            }
            0xa1 => {
                self.primary.abort(false);
                self.primary.set_signature(false);
                self.raise_irq(false);
            }
            0x20 | 0x21 | 0xc4 | 0x24 | 0x29 => {
                let (lba, count) = if matches!(cmd, 0x24 | 0x29) {
                    (lba48, count48)
                } else {
                    (lba28, count28)
                };
                let chunk = if matches!(cmd, 0xc4 | 0x29) {
                    mult * SECTOR
                } else {
                    SECTOR
                };
                match self.read_disk(lba, count) {
                    Ok(data) => self.start_pio_read(false, data, chunk),
                    Err(_) => {
                        self.primary.abort(false);
                        self.raise_irq(false);
                    }
                }
            }
            0x30 | 0x31 | 0xc5 | 0x34 | 0x39 => {
                let (lba, count) = if matches!(cmd, 0x34 | 0x39) {
                    (lba48, count48)
                } else {
                    (lba28, count28)
                };
                let chunk = if matches!(cmd, 0xc5 | 0x39) {
                    mult * SECTOR
                } else {
                    SECTOR
                };
                if lba.saturating_add(u64::from(count)) > sectors {
                    self.primary.abort(false);
                    self.raise_irq(false);
                } else {
                    self.start_pio_write(false, lba, count as usize * SECTOR, chunk);
                }
            }
            0xc8 | 0xc9 | 0x25 => {
                let (lba, count) = if cmd == 0x25 {
                    (lba48, count48)
                } else {
                    (lba28, count28)
                };
                match self.read_disk(lba, count) {
                    Ok(data) => {
                        self.primary.buf = data;
                        self.primary.pos = 0;
                        self.primary.status = SR_READY | SR_DRQ;
                        self.primary.error = 0;
                        self.primary.set_mode(Mode::DmaRead);
                        self.try_run_dma(false, ram);
                    }
                    Err(_) => {
                        self.primary.abort(false);
                        self.raise_irq(false);
                    }
                }
            }
            0xca | 0xcb | 0x35 => {
                let (lba, count) = if cmd == 0x35 {
                    (lba48, count48)
                } else {
                    (lba28, count28)
                };
                if lba.saturating_add(u64::from(count)) > sectors {
                    self.primary.abort(false);
                    self.raise_irq(false);
                } else {
                    self.primary.buf = vec![0u8; count as usize * SECTOR];
                    self.primary.pos = 0;
                    self.primary.write_lba = lba;
                    self.primary.status = SR_READY | SR_DRQ;
                    self.primary.error = 0;
                    self.primary.set_mode(Mode::DmaWrite);
                    self.try_run_dma(false, ram);
                }
            }
            0xc6 => {
                if sc0 == 0 || (sc0.is_power_of_two() && sc0 <= 16) {
                    self.primary.mult_sectors = sc0.max(1);
                    self.primary.error = 0;
                    self.primary.status = SR_READY;
                } else {
                    self.primary.abort(false);
                }
                self.raise_irq(false);
            }
            0xe7 | 0xea => {
                let ok = if self.flush == FlushPolicy::Deferred {
                    self.dirty = true;
                    true
                } else if let Some(disk) = &self.disk {
                    let res = disk.flush().is_ok();
                    if res {
                        self.dirty = false;
                    }
                    res
                } else {
                    false
                };
                if ok {
                    self.primary.error = 0;
                    self.primary.status = SR_READY;
                } else {
                    self.primary.abort(false);
                }
                self.raise_irq(false);
            }
            0xef => {
                if matches!(feat, 0x02 | 0x03 | 0x55 | 0x82 | 0xaa) {
                    self.primary.error = 0;
                    self.primary.status = SR_READY;
                } else {
                    self.primary.abort(false);
                }
                self.raise_irq(false);
            }
            0x90 => {
                self.primary.error = 0x01;
                self.primary.set_signature(false);
                self.primary.status = SR_READY;
                self.raise_irq(false);
            }
            0x91 | 0x40 | 0x42 | 0xe0 | 0xe1 | 0xe6 => {
                self.primary.error = 0;
                self.primary.status = SR_READY;
                self.raise_irq(false);
            }
            0xe5 => {
                self.primary.sector_count[0] = 0xff;
                self.primary.error = 0;
                self.primary.status = SR_READY;
                self.raise_irq(false);
            }
            0xf8 => {
                let max = sectors.saturating_sub(1).min(0x0fff_ffff);
                self.primary.lba_low[0] = max as u8;
                self.primary.lba_mid[0] = (max >> 8) as u8;
                self.primary.lba_high[0] = (max >> 16) as u8;
                self.primary.drive_head =
                    (self.primary.drive_head & 0xf0) | ((max >> 24) as u8 & 0x0f);
                self.primary.error = 0;
                self.primary.status = SR_READY;
                self.raise_irq(false);
            }
            0x27 => {
                let max = sectors.saturating_sub(1);
                self.primary.lba_low = [max as u8, (max >> 24) as u8];
                self.primary.lba_mid = [(max >> 8) as u8, (max >> 32) as u8];
                self.primary.lba_high = [(max >> 16) as u8, (max >> 40) as u8];
                self.primary.error = 0;
                self.primary.status = SR_READY;
                self.raise_irq(false);
            }
            _ => {
                tracing::debug!(cmd = format!("{cmd:#x}"), "unsupported ATA command");
                self.primary.abort(false);
                self.raise_irq(false);
            }
        }
    }

    fn cmd_atapi(&mut self, _ram: &Ram, cmd: u8) {
        let feat = self.secondary.features[0];
        let limit = u16::from_le_bytes([self.secondary.lba_mid[0], self.secondary.lba_high[0]]);
        match cmd {
            0xec => {
                self.secondary.abort(true);
                self.raise_irq(true);
            }
            0xa1 => {
                let id = identify_dvd();
                self.start_pio_read(true, id.to_vec(), SECTOR);
            }
            0x08 => {
                self.secondary.reset(true);
            }
            0xa0 => {
                let dma = feat & 0x01 != 0;
                let byte_limit = if limit == 0 {
                    0xfffe
                } else {
                    usize::from(limit & !1).max(2)
                };
                self.secondary.packet_dma = dma;
                self.secondary.packet_limit = byte_limit;
                self.secondary.buf.clear();
                self.secondary.pos = 0;
                self.secondary.sector_count[0] = 0x01; // CoD=1, IO=0
                self.secondary.status = SR_READY | SR_DRQ;
                self.secondary.error = 0;
                self.secondary.set_mode(Mode::PacketCmd);
            }
            0xef => {
                if matches!(feat, 0x02 | 0x03 | 0x55 | 0x82 | 0xaa) {
                    self.secondary.error = 0;
                    self.secondary.status = SR_READY;
                } else {
                    self.secondary.abort(true);
                }
                self.raise_irq(true);
            }
            0x90 => {
                self.secondary.error = 0x01;
                self.secondary.set_signature(true);
                self.secondary.status = SR_READY;
                self.raise_irq(true);
            }
            0xe0 | 0xe1 | 0xe6 => {
                self.secondary.error = 0;
                self.secondary.status = SR_READY;
                self.raise_irq(true);
            }
            0xe5 => {
                self.secondary.sector_count[0] = 0xff;
                self.secondary.error = 0;
                self.secondary.status = SR_READY;
                self.raise_irq(true);
            }
            _ => {
                tracing::debug!(cmd = format!("{cmd:#x}"), "unsupported ATAPI command");
                self.secondary.abort(true);
                self.raise_irq(true);
            }
        }
    }

    fn execute_packet(&mut self, ram: &Ram) {
        let mut cdb = [0u8; 16];
        let n = self.secondary.buf.len().min(12);
        cdb[..n].copy_from_slice(&self.secondary.buf[..n]);
        self.secondary.buf.clear();
        let dma = self.secondary.packet_dma;
        let limit = self.secondary.packet_limit;
        let reply = cdrom::command(&cdb, self.cd.sectors, &mut self.cd.sense, &mut self.cd.tray);
        if std::mem::take(&mut self.cd.tray.eject)
            && let Some(link) = &self.cd.link
        {
            if let Some((_, num)) = self.cd.disc.take() {
                let _ = link.ejected.send(num);
            }
            self.cd.file = None;
            self.cd.sectors = 0;
            self.cd.tray.remove();
        }
        let data = match reply {
            Reply::Data(d) => d,
            Reply::Read { sector, count } => match self.cd.read_sectors(sector, count) {
                Ok(d) => d,
                Err(_) => {
                    self.cd.sense = cdrom::UNREADABLE;
                    self.secondary.error = (cdrom::UNREADABLE.0 << 4) | ERR_ABRT;
                    self.secondary.sector_count[0] = 0x03;
                    self.secondary.status = SR_READY | SR_ERR;
                    self.secondary.set_mode(Mode::Idle);
                    self.raise_irq(true);
                    return;
                }
            },
            Reply::Error(sense) => {
                self.secondary.error = (sense.0 << 4) | ERR_ABRT;
                self.secondary.sector_count[0] = 0x03;
                self.secondary.status = SR_READY | SR_ERR;
                self.secondary.set_mode(Mode::Idle);
                self.raise_irq(true);
                return;
            }
        };
        if data.is_empty() {
            self.secondary.error = 0;
            self.secondary.sector_count[0] = 0x03;
            self.secondary.status = SR_READY;
            self.secondary.set_mode(Mode::Idle);
            self.raise_irq(true);
            return;
        }
        if dma {
            self.secondary.buf = data;
            self.secondary.pos = 0;
            self.secondary.sector_count[0] = 0x02;
            self.secondary.status = SR_READY | SR_DRQ;
            self.secondary.error = 0;
            self.secondary.set_mode(Mode::DmaRead);
            self.try_run_dma(true, ram);
        } else {
            self.start_pio_read(true, data, limit);
        }
    }

    fn read_disk(&self, lba: u64, count: u32) -> Result<Vec<u8>> {
        ensure!(
            lba.saturating_add(u64::from(count)) <= self.disk_sectors,
            "ATA read past end of disk: {lba} + {count}"
        );
        let disk = self.disk.as_ref().context("IDE disk detached")?;
        let mut buf = vec![0u8; count as usize * SECTOR];
        disk.read_at(lba * SECTOR as u64, &mut buf)?;
        Ok(buf)
    }

    fn write_disk(&mut self, lba: u64, data: &[u8]) -> Result<()> {
        let count = (data.len() / SECTOR) as u64;
        ensure!(
            lba.saturating_add(count) <= self.disk_sectors,
            "ATA write past end of disk: {lba} + {count}"
        );
        let disk = self.disk.as_ref().context("IDE disk detached")?;
        disk.write_at(lba * SECTOR as u64, data)?;
        self.dirty = true;
        Ok(())
    }

    fn read_data(&mut self, secondary: bool, width: u8) -> u32 {
        let w = usize::from(width).min(4);
        let regs = self.regs_mut(secondary);
        if regs.mode() != Mode::PioRead {
            return 0;
        }
        let mut out = [0u8; 4];
        for slot in out.iter_mut().take(w) {
            if regs.pos < regs.buf.len() {
                *slot = regs.buf[regs.pos];
                regs.pos += 1;
            }
        }
        let mut need_irq = false;
        if regs.pos >= regs.chunk_end {
            if regs.pos >= regs.buf.len() {
                regs.buf.clear();
                regs.pos = 0;
                regs.chunk_end = 0;
                regs.status = SR_READY;
                regs.error = 0;
                regs.set_mode(Mode::Idle);
                if secondary {
                    regs.sector_count[0] = 0x03; // CoD=1, IO=1
                    need_irq = true;
                }
            } else {
                let rem = regs.buf.len() - regs.pos;
                let next = rem.min(regs.chunk_size);
                regs.chunk_end = regs.pos + next;
                regs.status = SR_READY | SR_DRQ;
                if secondary {
                    let [lo, hi] = (next as u16).to_le_bytes();
                    regs.lba_mid[0] = lo;
                    regs.lba_high[0] = hi;
                    regs.sector_count[0] = 0x02;
                }
                need_irq = true;
            }
        }
        if need_irq {
            self.raise_irq(secondary);
        }
        u32::from_le_bytes(out)
    }

    fn write_data(&mut self, ram: &Ram, secondary: bool, width: u8, value: u32) {
        let w = usize::from(width).min(4);
        let bytes = value.to_le_bytes();
        let mode = self.regs(secondary).mode();
        match mode {
            Mode::PacketCmd if secondary => {
                self.secondary.buf.extend_from_slice(&bytes[..w]);
                if self.secondary.buf.len() >= 12 {
                    self.execute_packet(ram);
                }
            }
            Mode::PioWrite if !secondary => {
                let done_chunk;
                let done_all;
                {
                    let r = &mut self.primary;
                    for &b in bytes.iter().take(w) {
                        if r.pos < r.buf.len() {
                            r.buf[r.pos] = b;
                            r.pos += 1;
                        }
                    }
                    done_chunk = r.pos >= r.chunk_end;
                    done_all = r.pos >= r.buf.len();
                }
                if done_all {
                    let lba = self.primary.write_lba;
                    let data = std::mem::take(&mut self.primary.buf);
                    self.primary.pos = 0;
                    self.primary.chunk_end = 0;
                    self.primary.set_mode(Mode::Idle);
                    if self.write_disk(lba, &data).is_ok() {
                        self.primary.error = 0;
                        self.primary.status = SR_READY;
                    } else {
                        self.primary.abort(false);
                    }
                    self.raise_irq(false);
                } else if done_chunk {
                    let rem = self.primary.buf.len() - self.primary.pos;
                    let next = rem.min(self.primary.chunk_size);
                    self.primary.chunk_end = self.primary.pos + next;
                    self.primary.status = SR_READY | SR_DRQ;
                    self.raise_irq(false);
                }
            }
            _ => (),
        }
    }

    fn bm_io(&mut self, ram: &Ram, off: usize, width: u8, write: Option<u32>) -> u32 {
        let w = usize::from(width).min(4);
        if let Some(value) = write {
            let bytes = value.to_le_bytes();
            for (i, &b) in bytes.iter().enumerate().take(w) {
                let a = off + i;
                if a >= 16 {
                    break;
                }
                let secondary = a >= 8;
                let reg = a & 7;
                match reg {
                    0 => {
                        let regs = self.regs_mut(secondary);
                        regs.bm_cmd = b & 0x09;
                        if b & 0x01 != 0 {
                            regs.bm_status |= BM_ST_ACTIVE;
                            self.try_run_dma(secondary, ram);
                        } else {
                            regs.bm_status &= !BM_ST_ACTIVE;
                        }
                    }
                    2 => {
                        let regs = self.regs_mut(secondary);
                        // Bits 1 (Error) and 2 (IRQ) are write-1-to-clear.
                        regs.bm_status &= !(b & (BM_ST_ERROR | BM_ST_IRQ));
                        // Bits 5..=6 are DMA capable indicators.
                        regs.bm_status = (regs.bm_status & !0x60) | (b & 0x60) | BM_ST_DMA0_CAP;
                    }
                    4..=7 => {
                        let regs = self.regs_mut(secondary);
                        let mut prdt = regs.bm_prdt.to_le_bytes();
                        prdt[reg - 4] = b;
                        regs.bm_prdt = u32::from_le_bytes(prdt) & !3;
                    }
                    _ => (),
                }
            }
            return 0;
        }
        let mut out = [0u8; 4];
        for (i, slot) in out.iter_mut().enumerate().take(w) {
            let a = off + i;
            if a >= 16 {
                break;
            }
            let regs = self.regs(a >= 8);
            *slot = match a & 7 {
                0 => regs.bm_cmd,
                2 => regs.bm_status,
                4..=7 => regs.bm_prdt.to_le_bytes()[(a & 7) - 4],
                _ => 0,
            };
        }
        u32::from_le_bytes(out)
    }

    fn try_run_dma(&mut self, secondary: bool, ram: &Ram) {
        let (active, mode, prdt_base) = {
            let r = self.regs(secondary);
            (r.bm_cmd & 0x01 != 0, r.mode(), u64::from(r.bm_prdt))
        };
        if !active || !matches!(mode, Mode::DmaRead | Mode::DmaWrite) {
            return;
        }
        let mut buf = std::mem::take(&mut self.regs_mut(secondary).buf);
        let mut pos = 0usize;
        let mut err = false;
        // Walk up to 256 PRD entries to guard against malformed loops.
        for i in 0..256u64 {
            let Ok(entry) = ram.read::<8>(prdt_base + i * 8) else {
                err = true;
                break;
            };
            let addr = u64::from(u32::from_le_bytes(entry[0..4].try_into().unwrap()));
            let raw_len = u16::from_le_bytes([entry[4], entry[5]]);
            let flags = u16::from_le_bytes([entry[6], entry[7]]);
            let seg_len = if raw_len == 0 {
                65536
            } else {
                usize::from(raw_len)
            };
            let take = seg_len.min(buf.len().saturating_sub(pos));
            if take > 0 {
                let res = match mode {
                    Mode::DmaRead => ram.put(addr, &buf[pos..pos + take]),
                    Mode::DmaWrite => ram.get(addr, &mut buf[pos..pos + take]),
                    _ => unreachable!(),
                };
                if res.is_err() {
                    err = true;
                    break;
                }
                pos += take;
            }
            if flags & 0x8000 != 0 || pos >= buf.len() {
                break;
            }
        }
        if !err && mode == Mode::DmaWrite {
            let lba = self.primary.write_lba;
            if self.write_disk(lba, &buf).is_err() {
                err = true;
            }
        }
        let r = self.regs_mut(secondary);
        r.pos = 0;
        r.bm_status &= !BM_ST_ACTIVE;
        r.set_mode(Mode::Idle);
        if err {
            r.bm_status |= BM_ST_ERROR;
            r.abort(secondary);
        } else {
            r.error = 0;
            r.status = SR_READY;
            if secondary {
                r.sector_count[0] = 0x03; // CoD=1, IO=1
            }
        }
        self.raise_irq(secondary);
    }
}

fn identify_disk(sectors: u64) -> [u8; SECTOR] {
    let mut words = [0u16; 256];
    describe(&mut words, "BlueVM system disk");
    let short = sectors.min(0x0fff_ffff) as u32;
    let cyls = (sectors / (CHS_HEADS * CHS_SECTORS)).clamp(1, 16383) as u16;
    for (at, value) in [
        (0, 0x0040),
        (1, cyls),
        (3, CHS_HEADS as u16),
        (6, CHS_SECTORS as u16),
        (47, 0x8010),
        (49, 0x0f00), // LBA + DMA supported
        (50, 0x4000),
        (53, 0x0007), // words 54-58, 64-70, 88 valid
        (54, cyls),
        (55, CHS_HEADS as u16),
        (56, CHS_SECTORS as u16),
        (57, short as u16),
        (58, (short >> 16) as u16),
        (59, 0x0110),
        (60, short as u16),
        (61, (short >> 16) as u16),
        (63, 0x0407), // MWDMA2 selected
        (64, 0x0003), // PIO3/4 supported
        (65, 120),
        (66, 120),
        (67, 120),
        (68, 120),
        (80, 0x01f0), // ATA/ATAPI-4..8
        (82, 0x4020),
        (83, 0x7400),
        (85, 0x4020),
        (86, 0xb400),
        (88, 0x407f), // UDMA6 selected
        (100, sectors as u16),
        (101, (sectors >> 16) as u16),
        (102, (sectors >> 32) as u16),
        (103, (sectors >> 48) as u16),
    ] {
        words[at] = value;
    }
    to_bytes(&words)
}

fn identify_dvd() -> [u8; SECTOR] {
    let mut words = [0u16; 256];
    describe(&mut words, "BlueVM DVD-ROM");
    for (at, value) in [
        (0, 0x85c0),  // ATAPI, CD-ROM, removable, 12-byte packets
        (49, 0x0f00), // LBA + DMA supported
        (50, 0x4000),
        (53, 0x0007),
        (63, 0x0407), // MWDMA2 selected
        (64, 0x0003), // PIO3/4 supported
        (65, 120),
        (66, 120),
        (67, 120),
        (68, 120),
        (80, 0x01f0),
        (82, 0x4010),
        (83, 0x4000),
        (85, 0x4010),
        (86, 0x4000),
        (88, 0x407f),
    ] {
        words[at] = value;
    }
    to_bytes(&words)
}

fn describe(words: &mut [u16; 256], model: &str) {
    let mut text = |at: usize, len: usize, s: &str| {
        let padded = format!("{s:<width$}", width = len * 2);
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
}

fn to_bytes(words: &[u16; 256]) -> [u8; SECTOR] {
    let mut data = [0u8; SECTOR];
    for (to, word) in data.as_chunks_mut::<2>().0.iter_mut().zip(words) {
        *to = word.to_le_bytes();
    }
    data
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn test_ide() -> Result<(Ide, Ram)> {
        let disk_file = tempfile::tempfile()?;
        disk_file.set_len(2 << 20)?;
        let disk = Disk::raw(disk_file)?;

        let mut iso_file = tempfile::tempfile()?;
        let mut iso_data = vec![0u8; 4 * CD_SECTOR];
        for s in 0..4u32 {
            let start = s as usize * CD_SECTOR;
            iso_data[start..start + 4].copy_from_slice(&s.to_le_bytes());
        }
        iso_file.write_all(&iso_data)?;
        iso_file.sync_all()?;

        let ram = Ram::new(8 << 20)?;
        let mut ide = Ide::new(
            disk,
            None,
            Some((Path::new("test.iso"), iso_file)),
            FlushPolicy::Durable,
        )?;
        ide.config(0x20, 4, Some(0xc000));
        Ok((ide, ram))
    }

    #[test]
    fn pci_config_matches_piix3() -> Result<()> {
        let (mut ide, _) = test_ide()?;
        assert_eq!(ide.config(0, 4, None), 0x7010_8086);
        assert_eq!(ide.config(8, 4, None) >> 8, 0x01_01_80);
        assert_eq!(ide.config(0x41, 1, None), 0x80);
        assert_eq!(ide.config(0x43, 1, None), 0x80);
        assert_eq!(ide.config(0x20, 4, Some(u32::MAX)), 0xffff_fff1);
        ide.config(0x20, 4, Some(0xc000));
        assert_eq!(ide.bm_offset(0xc000), Some(0));
        assert_eq!(ide.bm_offset(0xc00f), Some(15));
        assert_eq!(ide.bm_offset(0xc010), None);
        Ok(())
    }

    #[test]
    fn ata_identify_pio_and_dma_roundtrip() -> Result<()> {
        let (mut ide, ram) = test_ide()?;
        // Absent slave returns 0x00.
        ide.io(&ram, 0x1f6, 1, Some(0xb0));
        assert_eq!(ide.io(&ram, 0x1f7, 1, None), Some(0x00));
        assert_eq!(ide.io(&ram, 0x3f6, 1, None), Some(0x00));

        // Select master, IDENTIFY.
        ide.io(&ram, 0x1f6, 1, Some(0xe0));
        ide.io(&ram, 0x1f7, 1, Some(0xec));
        assert_ne!(ide.take_irqs() & (1 << 14), 0);
        let mut id = [0u8; 512];
        for chunk in id.as_chunks_mut::<2>().0 {
            *chunk = (ide.io(&ram, 0x1f0, 2, None).unwrap() as u16).to_le_bytes();
        }
        assert_eq!(u16::from_le_bytes([id[0], id[1]]), 0x0040);

        // PIO write 1 sector at LBA 2.
        ide.io(&ram, 0x1f2, 1, Some(1));
        ide.io(&ram, 0x1f3, 1, Some(2));
        ide.io(&ram, 0x1f4, 1, Some(0));
        ide.io(&ram, 0x1f5, 1, Some(0));
        ide.io(&ram, 0x1f6, 1, Some(0xe0));
        ide.io(&ram, 0x1f7, 1, Some(0x30));
        for i in 0..256u16 {
            ide.io(&ram, 0x1f0, 2, Some(u32::from(i.wrapping_mul(3) ^ 0x5a5a)));
        }
        assert_ne!(ide.take_irqs() & (1 << 14), 0);

        // Read back via CHS (sector 3 -> LBA 2).
        ide.io(&ram, 0x1f2, 1, Some(1));
        ide.io(&ram, 0x1f3, 1, Some(3));
        ide.io(&ram, 0x1f4, 1, Some(0));
        ide.io(&ram, 0x1f5, 1, Some(0));
        ide.io(&ram, 0x1f6, 1, Some(0xa0));
        ide.io(&ram, 0x1f7, 1, Some(0x20));
        assert_eq!(ide.io(&ram, 0x1f0, 2, None).unwrap() as u16, 0x5a5a);
        for _ in 1..256 {
            ide.io(&ram, 0x1f0, 2, None);
        }

        // BMIDE DMA read of LBA 2 into RAM 0x2000 via PRDT at 0x1000.
        let mut prdt = [0u8; 8];
        prdt[0..4].copy_from_slice(&0x2000u32.to_le_bytes());
        prdt[4..6].copy_from_slice(&512u16.to_le_bytes());
        prdt[6..8].copy_from_slice(&0x8000u16.to_le_bytes());
        ram.put(0x1000, &prdt)?;
        ide.io(&ram, 0xc004, 4, Some(0x1000));
        ide.io(&ram, 0x1f2, 1, Some(1));
        ide.io(&ram, 0x1f3, 1, Some(2));
        ide.io(&ram, 0x1f6, 1, Some(0xe0));
        ide.io(&ram, 0x1f7, 1, Some(0xc8));
        ide.io(&ram, 0xc000, 1, Some(0x09));
        assert_ne!(ide.take_irqs() & (1 << 14), 0);
        let word = ram.read::<2>(0x2000)?;
        assert_eq!(u16::from_le_bytes(word), 0x5a5a);
        Ok(())
    }

    #[test]
    fn atapi_packet_pio_and_dma() -> Result<()> {
        let (mut ide, ram) = test_ide()?;
        // Soft reset yields ATAPI signature with status 0x00.
        ide.io(&ram, 0x376, 1, Some(u32::from(DC_SRST)));
        ide.io(&ram, 0x376, 1, Some(0));
        assert_eq!(ide.io(&ram, 0x174, 1, None), Some(0x14));
        assert_eq!(ide.io(&ram, 0x175, 1, None), Some(0xeb));
        assert_eq!(ide.io(&ram, 0x177, 1, None), Some(0x00));

        // READ(10) sector 2, count 1 via PIO.
        ide.io(&ram, 0x171, 1, Some(0)); // PIO
        ide.io(&ram, 0x174, 1, Some(0x00));
        ide.io(&ram, 0x175, 1, Some(0x08)); // 2048 byte limit
        ide.io(&ram, 0x177, 1, Some(0xa0));
        let cdb = [0x28u8, 0, 0, 0, 0, 2, 0, 0, 1, 0, 0, 0];
        for pair in cdb.chunks(2) {
            ide.io(
                &ram,
                0x170,
                2,
                Some(u32::from(u16::from_le_bytes([pair[0], pair[1]]))),
            );
        }
        assert_ne!(ide.take_irqs() & (1 << 15), 0);
        let first = ide.io(&ram, 0x170, 4, None).unwrap();
        assert_eq!(first, 2);
        for _ in 0..(CD_SECTOR / 4 - 1) {
            ide.io(&ram, 0x170, 4, None);
        }
        assert_ne!(ide.take_irqs() & (1 << 15), 0);

        // READ(10) sector 3, count 1 via BMIDE DMA.
        let mut prdt = [0u8; 8];
        prdt[0..4].copy_from_slice(&0x4000u32.to_le_bytes());
        prdt[4..6].copy_from_slice(&(CD_SECTOR as u16).to_le_bytes());
        prdt[6..8].copy_from_slice(&0x8000u16.to_le_bytes());
        ram.put(0x3000, &prdt)?;
        ide.io(&ram, 0xc00c, 4, Some(0x3000));
        ide.io(&ram, 0x171, 1, Some(1)); // DMA
        ide.io(&ram, 0x177, 1, Some(0xa0));
        let cdb = [0x28u8, 0, 0, 0, 0, 3, 0, 0, 1, 0, 0, 0];
        for pair in cdb.chunks(2) {
            ide.io(
                &ram,
                0x170,
                2,
                Some(u32::from(u16::from_le_bytes([pair[0], pair[1]]))),
            );
        }
        ide.io(&ram, 0xc008, 1, Some(0x09));
        assert_ne!(ide.take_irqs() & (1 << 15), 0);
        assert_eq!(u32::from_le_bytes(ram.read::<4>(0x4000)?), 3);

        // Save/restore round-trip.
        let saved = serde_json::to_vec(&ide.save())?;
        let (mut ide2, _) = test_ide()?;
        ide2.restore(serde_json::from_slice(&saved)?)?;
        assert_eq!(ide2.config(0, 4, None), 0x7010_8086);
        Ok(())
    }

    #[test]
    fn pci_ide_omits_unsupported_virtio_devices() -> Result<()> {
        use crate::{
            ioapic::TestSink,
            pci::{Drives, Pci},
        };
        let make_pci = || -> Result<Pci> {
            let disk_file = tempfile::tempfile()?;
            disk_file.set_len(2 << 20)?;
            Pci::new(
                Disk::raw(disk_file)?,
                Drives::Ide {
                    tray: None,
                    iso: None,
                    installing: false,
                },
                None,
                None,
                None,
                None,
                None,
                1,
                Arc::new(|| {}),
            )
        };
        let ram = Ram::new(8 << 20)?;
        let sink = TestSink::new();
        let mut pci = make_pci()?;
        let read_id = |pci: &mut Pci, slot: u32| -> Result<u32> {
            pci.access(&ram, 0xcf8, 4, Some(0x8000_0000 | (slot << 11)), &sink)?;
            pci.access(&ram, 0xcfc, 4, None, &sink)
        };
        assert_eq!(read_id(&mut pci, 1)?, 0x7010_8086);
        for omitted in [4u32, 6, 8, 9, 10] {
            assert_eq!(
                read_id(&mut pci, omitted)?,
                u32::MAX,
                "slot {omitted} should be absent in IDE mode"
            );
        }
        let saved = serde_json::to_vec(&pci.save()?)?;
        let mut pci2 = make_pci()?;
        pci2.restore(serde_json::from_slice(&saved)?, Vec::new(), &ram)?;
        assert_eq!(read_id(&mut pci2, 1)?, 0x7010_8086);
        for omitted in [4u32, 6, 8, 9, 10] {
            assert_eq!(read_id(&mut pci2, omitted)?, u32::MAX);
        }
        Ok(())
    }
}
