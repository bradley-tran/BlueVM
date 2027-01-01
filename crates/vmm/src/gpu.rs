//! Modern virtio-gpu 2D PCI device (`1af4:1050`) with MSI-X and level INTx
//! fallback. Supports 2D scanout, synthesized EDID 1.4 with dynamic resize
//! events, and a hardware cursor plane.
use crate::{
    CursorShape, CursorUpdate,
    ioapic::InterruptSink,
    machine::Ram,
    pci::extract,
    state::saved,
    virtio::{DeviceSpec, NO_VECTOR, PciCore, PciStep},
};
use anyhow::{Result, ensure};
use bluevm_core::Resolution;
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

pub const SLOT: u8 = 7;

const VERSION_1: u64 = 1 << 32;
const INDIRECT_DESC: u64 = 1 << 28;
const VIRTIO_GPU_F_EDID: u64 = 1 << 1;
const OFFERED: u64 = VERSION_1 | INDIRECT_DESC | VIRTIO_GPU_F_EDID;

const FEATURES_OK: u8 = 8;
const DRIVER_OK: u8 = 4;
const NEEDS_RESET: u8 = 64;
const FAILED: u8 = 128;

const NUM_QUEUES: usize = 2;
const CONTROLQ: usize = 0;
const CURSORQ: usize = 1;
const CONTROLQ_MAX: u16 = 256;
const CURSORQ_MAX: u16 = 64;
const MAX_INDIRECT: usize = 512;

const MAX_READ: usize = 4 << 20;
const MAX_WRITE: usize = 64 << 10;

const NOTIFY: usize = 56;
const ISR: usize = 64;
const DEVICE: usize = 68;
const DEVICE_LEN: usize = 16;

const VIRTIO_GPU_EVENT_DISPLAY: u32 = 1;
const VIRTIO_GPU_FLAG_FENCE: u32 = 1;

const CMD_GET_DISPLAY_INFO: u32 = 0x0100;
const CMD_RESOURCE_CREATE_2D: u32 = 0x0101;
const CMD_RESOURCE_UNREF: u32 = 0x0102;
const CMD_SET_SCANOUT: u32 = 0x0103;
const CMD_RESOURCE_FLUSH: u32 = 0x0104;
const CMD_TRANSFER_TO_HOST_2D: u32 = 0x0105;
const CMD_RESOURCE_ATTACH_BACKING: u32 = 0x0106;
const CMD_RESOURCE_DETACH_BACKING: u32 = 0x0107;
const CMD_GET_EDID: u32 = 0x010a;
const CMD_UPDATE_CURSOR: u32 = 0x0300;
const CMD_MOVE_CURSOR: u32 = 0x0301;

const RESP_OK_NODATA: u32 = 0x1100;
const RESP_OK_DISPLAY_INFO: u32 = 0x1101;
const RESP_OK_EDID: u32 = 0x1104;
const RESP_ERR_UNSPEC: u32 = 0x1200;
const RESP_ERR_OUT_OF_MEMORY: u32 = 0x1201;
const RESP_ERR_INVALID_SCANOUT_ID: u32 = 0x1202;
const RESP_ERR_INVALID_RESOURCE_ID: u32 = 0x1203;
const RESP_ERR_INVALID_PARAMETER: u32 = 0x1205;

const MAX_RESOURCES: usize = 256;
const MAX_DIM: u32 = 8192;
const MAX_RESOURCE_BYTES: usize = 64 << 20;
const MAX_TOTAL_BYTES: usize = 256 << 20;
const MAX_BACKING_ENTRIES: usize = 32_768;

const MIN_WIDTH: u32 = 640;
const MAX_WIDTH: u32 = 3840;
const MIN_HEIGHT: u32 = 480;
const MAX_HEIGHT: u32 = 2160;

/// How long the screen stays off before the monitor is connected again. Changing
/// the mode also turns it off, but only for a moment.
const UNPLUG_TIME: Duration = Duration::from_millis(100);
/// A guest that never turns the screen off gets its monitor back after this time.
/// A busy KDE Plasma can take a few seconds to react.
const UNPLUG_LIMIT: Duration = Duration::from_secs(10);

const HDR_LEN: usize = 24;
const MAX_SCANOUTS: usize = 16;
const DISPLAY_INFO_LEN: usize = HDR_LEN + MAX_SCANOUTS * 24;
const EDID_RESP_LEN: usize = HDR_LEN + 8 + 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum PixelFormat {
    B8G8R8A8,
    B8G8R8X8,
    A8R8G8B8,
    X8R8G8B8,
    R8G8B8A8,
    X8B8G8R8,
    A8B8G8R8,
    R8G8B8X8,
}

impl PixelFormat {
    fn from_virtio(code: u32) -> Option<Self> {
        Some(match code {
            1 => Self::B8G8R8A8,
            2 => Self::B8G8R8X8,
            3 => Self::A8R8G8B8,
            4 => Self::X8R8G8B8,
            67 => Self::R8G8B8A8,
            68 => Self::X8B8G8R8,
            121 => Self::A8B8G8R8,
            134 => Self::R8G8B8X8,
            _ => return None,
        })
    }

    // Linux allocates XRGB dumb buffers even for ARGB cursor images. Keep
    // the X byte until the plane is known. take_frame makes scanout opaque.
    fn convert_to_rgba(self, row: &mut [u8]) {
        let pixels = row.as_chunks_mut::<4>().0;
        match self {
            Self::B8G8R8A8 | Self::B8G8R8X8 => {
                for px in pixels {
                    px.swap(0, 2);
                }
            }
            Self::A8R8G8B8 | Self::X8R8G8B8 => {
                for px in pixels {
                    *px = [px[1], px[2], px[3], px[0]];
                }
            }
            Self::R8G8B8A8 | Self::R8G8B8X8 => {}
            Self::A8B8G8R8 | Self::X8B8G8R8 => {
                for px in pixels {
                    px.reverse();
                }
            }
        }
    }
}

/// A part of a picture, in pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

impl Rect {
    /// A whole picture of this size.
    pub fn full(width: u32, height: u32) -> Self {
        Self {
            x: 0,
            y: 0,
            width,
            height,
        }
    }

    /// The smallest part that covers both.
    pub fn union(self, other: Self) -> Self {
        let (x, y) = (self.x.min(other.x), self.y.min(other.y));
        Self {
            x,
            y,
            width: (self.x + self.width).max(other.x + other.width) - x,
            height: (self.y + self.height).max(other.y + other.height) - y,
        }
    }

    /// The part of `self` inside `window`, as seen from the corner of `window`.
    fn seen_through(self, window: Self) -> Option<Self> {
        let (x, y) = (self.x.max(window.x), self.y.max(window.y));
        let width = (self.x + self.width).min(window.x + window.width);
        let height = (self.y + self.height).min(window.y + window.height);
        (width > x && height > y).then(|| Self {
            x: x - window.x,
            y: y - window.y,
            width: width - x,
            height: height - y,
        })
    }

    fn read(bytes: &[u8]) -> Self {
        Self {
            x: u32_at(bytes, 0),
            y: u32_at(bytes, 4),
            width: u32_at(bytes, 8),
            height: u32_at(bytes, 12),
        }
    }

    fn fits_in(self, w: u32, h: u32) -> bool {
        self.x
            .checked_add(self.width)
            .is_some_and(|x_end| x_end <= w)
            && self
                .y
                .checked_add(self.height)
                .is_some_and(|y_end| y_end <= h)
    }
}

#[derive(Clone, Copy, Serialize, Deserialize)]
struct BackingSeg {
    offset: u64,
    addr: u64,
    len: usize,
}

struct Resource {
    format: PixelFormat,
    width: u32,
    height: u32,
    pixels: Vec<u8>,
    backing: Vec<BackingSeg>,
    backing_len: u64,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
struct Scanout {
    resource_id: u32,
    rect: Rect,
}

#[derive(Clone, Default, Serialize, Deserialize)]
struct CursorState {
    visible: bool,
    x: i32,
    y: i32,
    resource_id: u32,
    width: u32,
    height: u32,
    generation: u64,
    // Saved as a blob.
    #[serde(skip)]
    rgba: Vec<u8>,
    dirty: bool,
    shape_dirty: bool,
}

fn u32_at(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes(b[off..off + 4].try_into().unwrap())
}

fn u64_at(b: &[u8], off: usize) -> u64 {
    u64::from_le_bytes(b[off..off + 8].try_into().unwrap())
}

fn unpremultiply_rgba(src: &[u8]) -> Vec<u8> {
    let mut out = vec![0u8; src.len()];
    for (dst, px) in out
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .zip(src.as_chunks::<4>().0)
    {
        let [r, g, b, a] = *px;
        *dst = if a == 0 || a == 255 {
            [r, g, b, a]
        } else {
            let a16 = u16::from(a);
            [
                ((u16::from(r) * 255 + a16 / 2) / a16).min(255) as u8,
                ((u16::from(g) * 255 + a16 / 2) / a16).min(255) as u8,
                ((u16::from(b) * 255 + a16 / 2) / a16).min(255) as u8,
                a,
            ]
        };
    }
    out
}

/// Screen size in millimeters. KDE Plasma computes its scale from this and
/// expects 96 DPI at 100%. It takes a screen higher than 50 cm for a television
/// and enlarges everything, so a very large guest gets a slightly smaller one.
fn size_mm(width: u32, height: u32, dpi: u32) -> (u32, u32) {
    let dpi = dpi.max((height * 254).div_ceil(5000));
    (width * 254 / (dpi * 10), height * 254 / (dpi * 10))
}

/// KDE Plasma keeps the first scale of a monitor for good, and that is 100% at
/// the size of a starting guest, because it never leaves less than 800 pixels.
/// It knows a monitor by its week of manufacture, among others, so each scale
/// that it can choose gets its own week. GNOME ignores the week.
fn week(width: u32, height: u32, dpi: u32) -> u8 {
    let permille = (dpi * 1000 / 96)
        .min(width.min(height) * 1000 / 800)
        .min(3000);
    // KDE rounds to steps of 5% and does not go below 120%.
    if permille < 1175 {
        1
    } else {
        1 + ((permille - 1000 + 25) / 50) as u8
    }
}

/// Screen size in centimeters. Linux passes on this one, and GNOME computes its
/// scale from it, but expects 135 DPI at 100% below 20 inches and 110 DPI above.
/// Name the size that leads GNOME to the scale of the host.
fn size_cm(width: u32, height: u32, dpi: u32) -> (u32, u32) {
    if dpi <= 96 {
        return (width * 254 / 9600, height * 254 / 9600);
    }
    let scale = dpi as f32 / 96.;
    let diagonal = (width as f32).hypot(height as f32);
    let mut best = (f32::MAX, (0, 0));
    for target in [135., 110.] {
        let cm = |pixels: u32| (pixels as f32 * 2.54 / (scale * target)) as u32;
        let (w, h) = (cm(width), cm(height));
        for size in [(w, h), (w + 1, h), (w, h + 1), (w + 1, h + 1)] {
            // GNOME takes these for an aspect ratio and does not scale.
            if matches!(size, (16, 9 | 10) | (160, 90 | 100)) {
                continue;
            }
            let inches = (size.0 as f32).hypot(size.1 as f32) / 2.54;
            let target = if inches < 20. { 135. } else { 110. };
            let error = (diagonal / inches / target - scale).abs();
            if error < best.0 {
                best = (error, size);
            }
        }
    }
    best.1
}

pub(crate) fn build_edid(width: u32, height: u32, dpi: u32) -> [u8; 128] {
    let mut edid = [0u8; 128];
    // Header
    edid[..8].copy_from_slice(&[0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00]);
    // Manufacturer "BVM" (B=2, V=22, M=13) packed big-endian
    let mfg: u16 = (2 << 10) | (22 << 5) | 13;
    edid[8..10].copy_from_slice(&mfg.to_be_bytes());
    // Constant product code and serial so desktop environments keep display identity.
    edid[10..12].copy_from_slice(&0x0001u16.to_le_bytes());
    edid[12..16].copy_from_slice(&1u32.to_le_bytes());
    // Year 2026 (1990 + 36)
    edid[16] = week(width, height, dpi);
    edid[17] = 36;
    // EDID 1.4
    edid[18] = 1;
    edid[19] = 4;
    // Digital input, 8 bits per primary color
    edid[20] = 0xa5;
    let (w_cm, h_cm) = size_cm(width, height, dpi);
    edid[21] = w_cm.clamp(1, 255) as u8;
    edid[22] = h_cm.clamp(1, 255) as u8;
    // Gamma 2.2
    edid[23] = 120;
    // Features: preferred timing in DTD #1, continuous frequency
    edid[24] = 0x06;
    // Standard sRGB chromaticity
    edid[25..35].copy_from_slice(&[0xee, 0x91, 0xa3, 0x54, 0x4c, 0x99, 0x26, 0x0f, 0x50, 0x54]);
    // Established timings: 800x600@60 and 1024x768@60
    edid[35] = 0x01;
    edid[36] = 0x08;
    edid[37] = 0x00;
    // Standard timings (8 entries @ 60 Hz)
    const STD: [(u8, u8); 8] = [
        (129, 0xc0), // 1280x720  16:9
        (169, 0xc0), // 1600x900  16:9
        (209, 0xc0), // 1920x1080 16:9
        (129, 0x00), // 1280x800  16:10
        (149, 0x00), // 1440x900  16:10
        (179, 0x00), // 1680x1050 16:10
        (129, 0x80), // 1280x1024 5:4
        (169, 0x40), // 1600x1200 4:3
    ];
    for (i, (w, f)) in STD.into_iter().enumerate() {
        edid[38 + i * 2] = w;
        edid[38 + i * 2 + 1] = f;
    }
    // Descriptor 1: Preferred Detailed Timing (CVT-RB @ 60 Hz)
    let hblank = 160u32;
    let hsync_off = 48u32;
    let hsync_w = 32u32;
    let vblank = 40u32;
    let vsync_off = 3u32;
    let vsync_w = 5u32;
    let pclk_10khz =
        ((u64::from(width) + u64::from(hblank)) * (u64::from(height) + u64::from(vblank)) * 60
            / 10_000)
            .clamp(1, u64::from(u16::MAX)) as u16;
    let (h_mm, v_mm) = size_mm(width, height, dpi);
    let (h_mm, v_mm) = (h_mm.clamp(1, 4095), v_mm.clamp(1, 4095));
    let dtd = &mut edid[54..72];
    dtd[0..2].copy_from_slice(&pclk_10khz.to_le_bytes());
    dtd[2] = width as u8;
    dtd[3] = hblank as u8;
    dtd[4] = ((((width >> 8) & 0x0f) << 4) | ((hblank >> 8) & 0x0f)) as u8;
    dtd[5] = height as u8;
    dtd[6] = vblank as u8;
    dtd[7] = ((((height >> 8) & 0x0f) << 4) | ((vblank >> 8) & 0x0f)) as u8;
    dtd[8] = hsync_off as u8;
    dtd[9] = hsync_w as u8;
    dtd[10] = (((vsync_off & 0x0f) << 4) | (vsync_w & 0x0f)) as u8;
    dtd[11] = ((((hsync_off >> 8) & 0x03) << 6)
        | (((hsync_w >> 8) & 0x03) << 4)
        | (((vsync_off >> 4) & 0x03) << 2)
        | ((vsync_w >> 4) & 0x03)) as u8;
    dtd[12] = h_mm as u8;
    dtd[13] = v_mm as u8;
    dtd[14] = ((((h_mm >> 8) & 0x0f) << 4) | ((v_mm >> 8) & 0x0f)) as u8;
    dtd[15] = 0;
    dtd[16] = 0;
    dtd[17] = 0x1e; // digital separate sync
    // Descriptor 2: Display range limits (50–75 Hz, 20–160 kHz, 600 MHz max)
    edid[72..90].copy_from_slice(&[
        0x00, 0x00, 0x00, 0xfd, 0x00, 50, 75, 20, 160, 60, 0x00, 0x0a, 0x20, 0x20, 0x20, 0x20,
        0x20, 0x20,
    ]);
    // Descriptor 3: Monitor name (strictly 13 bytes payload)
    edid[90..95].copy_from_slice(&[0x00, 0x00, 0x00, 0xfc, 0x00]);
    edid[95..108].copy_from_slice(b"BlueVM GPU\n  ");
    // Descriptor 4: Dummy descriptor
    edid[108..113].copy_from_slice(&[0x00, 0x00, 0x00, 0x10, 0x00]);
    // Extension block count = 0
    edid[126] = 0;
    // Checksum
    let sum = edid[..127].iter().fold(0u8, |a, &b| a.wrapping_add(b));
    edid[127] = sum.wrapping_neg();
    edid
}

pub fn normalize_size(width: u32, height: u32) -> (u32, u32) {
    let w = width.clamp(MIN_WIDTH, MAX_WIDTH) & !7;
    let h = height.clamp(MIN_HEIGHT, MAX_HEIGHT) & !1;
    (w, h)
}

struct Chain {
    read: Vec<u8>,
    write: Vec<(u64, usize)>,
}

impl Chain {
    fn write_len(&self) -> usize {
        self.write.iter().map(|(_, n)| *n).sum()
    }
}

fn write_out(ram: &Ram, segs: &[(u64, usize)], data: &[u8]) -> Result<usize> {
    let mut written = 0;
    for &(addr, len) in segs {
        if written >= data.len() {
            break;
        }
        let n = len.min(data.len() - written);
        ram.put(addr, &data[written..written + n])?;
        written += n;
    }
    Ok(written)
}

fn resp_header(resp_type: u32, req_flags: u32, req_fence_id: u64) -> [u8; HDR_LEN] {
    let mut hdr = [0u8; HDR_LEN];
    hdr[0..4].copy_from_slice(&resp_type.to_le_bytes());
    if req_flags & VIRTIO_GPU_FLAG_FENCE != 0 {
        hdr[4..8].copy_from_slice(&VIRTIO_GPU_FLAG_FENCE.to_le_bytes());
        hdr[8..16].copy_from_slice(&req_fence_id.to_le_bytes());
    }
    hdr
}

#[derive(Clone, Copy, Serialize, Deserialize)]
struct Ring {
    max_size: u16,
    size: u16,
    enabled: bool,
    desc: u64,
    avail: u64,
    used: u64,
    last: u16,
}

impl Ring {
    fn new(max_size: u16) -> Self {
        Self {
            max_size,
            size: max_size,
            enabled: false,
            desc: 0,
            avail: 0,
            used: 0,
            last: 0,
        }
    }

    fn reset(&mut self) {
        *self = Self::new(self.max_size);
    }

    fn enable(&mut self, ram: &Ram) -> Result<()> {
        ensure!(
            self.size.is_power_of_two() && (1..=self.max_size).contains(&self.size),
            "invalid virtio-gpu queue size"
        );
        let n = usize::from(self.size);
        for (base, align, len) in [
            (self.desc, 16, 16 * n),
            (self.avail, 2, 6 + 2 * n),
            (self.used, 4, 6 + 8 * n),
        ] {
            ensure!(base.is_multiple_of(align), "misaligned virtio-gpu ring");
            ram.check_range(base, len)?;
        }
        self.enabled = true;
        Ok(())
    }

    fn available(&self, ram: &Ram) -> Result<u16> {
        ensure!(self.enabled, "virtio-gpu queue disabled");
        let n = ram.load_index(self.avail + 2)?.wrapping_sub(self.last);
        ensure!(n <= self.size, "virtio-gpu queue overflow");
        Ok(n)
    }

    fn walk_table(
        ram: &Ram,
        table_base: u64,
        table_len: usize,
        start_index: u16,
        max_read: usize,
        max_write: usize,
    ) -> Result<Chain> {
        let mut index = start_index;
        let mut count = 0usize;
        let mut seen_write = false;
        let mut read = Vec::new();
        let mut write = Vec::new();
        let mut write_total = 0usize;
        loop {
            ensure!(
                usize::from(index) < table_len && count < table_len,
                "invalid virtio-gpu descriptor chain"
            );
            count += 1;
            let d = table_base + 16 * u64::from(index);
            let addr = u64::from_le_bytes(ram.read(d)?);
            let len = u32::from_le_bytes(ram.read(d + 8)?) as usize;
            let flags = u16::from_le_bytes(ram.read(d + 12)?);
            ensure!(flags & !3 == 0, "unsupported virtio-gpu descriptor flags");
            ram.check_range(addr, len)?;
            if flags & 2 != 0 {
                seen_write = true;
                write_total = write_total
                    .checked_add(len)
                    .filter(|&n| n <= max_write)
                    .ok_or_else(|| anyhow::anyhow!("oversized virtio-gpu write chain"))?;
                write.push((addr, len));
            } else {
                ensure!(!seen_write, "readable descriptor after writable");
                let start = read.len();
                let end = start
                    .checked_add(len)
                    .filter(|&n| n <= max_read)
                    .ok_or_else(|| anyhow::anyhow!("oversized virtio-gpu read chain"))?;
                read.resize(end, 0);
                ram.get_aligned(addr, &mut read[start..end])?;
            }
            if flags & 1 == 0 {
                return Ok(Chain { read, write });
            }
            index = u16::from_le_bytes(ram.read(d + 14)?);
        }
    }

    fn chain(&self, ram: &Ram, head: u16, allow_indirect: bool) -> Result<Chain> {
        ensure!(head < self.size, "bad virtio-gpu descriptor head");
        let d = self.desc + 16 * u64::from(head);
        let addr = u64::from_le_bytes(ram.read(d)?);
        let len = u32::from_le_bytes(ram.read(d + 8)?) as usize;
        let flags = u16::from_le_bytes(ram.read(d + 12)?);
        if flags & 4 != 0 {
            ensure!(
                allow_indirect && flags == 4,
                "unsupported indirect descriptor flags"
            );
            ensure!(
                len >= 16 && len.is_multiple_of(16),
                "invalid indirect descriptor table length"
            );
            let table_len = len / 16;
            ensure!(
                table_len <= MAX_INDIRECT,
                "indirect descriptor table too large"
            );
            ram.check_range(addr, len)?;
            Self::walk_table(ram, addr, table_len, 0, MAX_READ, MAX_WRITE)
        } else {
            Self::walk_table(
                ram,
                self.desc,
                usize::from(self.size),
                head,
                MAX_READ,
                MAX_WRITE,
            )
        }
    }

    fn complete(&mut self, ram: &Ram, id: u16, written: u32) -> Result<()> {
        let slot = self.used + 4 + 8 * u64::from(self.last % self.size);
        ram.put(slot, &u32::from(id).to_le_bytes())?;
        ram.put(slot + 4, &written.to_le_bytes())?;
        self.last = self.last.wrapping_add(1);
        Ok(())
    }

    fn publish(&self, ram: &Ram) -> Result<bool> {
        crate::virtio::publish(ram, self.used, self.avail, self.last)
    }
}

struct Transport {
    feature_select: u32,
    driver_select: u32,
    features: u64,
    status: u8,
    isr: u8,
    config_generation: u8,
    events_read: u32,
    selected: u16,
    queues: [Ring; NUM_QUEUES],
    preferred: (u32, u32),
    /// DPI of the host's monitor. Not saved, because a VM can resume on another.
    dpi: u32,
    /// The guest only takes a new scale from a monitor that was just connected.
    replug: bool,
    /// The monitor is disconnected until this time at the latest.
    unplugged: Option<Instant>,
    /// When the guest turned the screen off.
    blank: Option<Instant>,
    resources: HashMap<u32, Resource>,
    total_bytes: usize,
    scanout: Option<Scanout>,
    activated: bool,
    /// The part of the picture that has changed since the last frame.
    changed: Option<Rect>,
    size_changed: bool,
    last_frame_size: (u32, u32),
    cursor: CursorState,
}

saved! {
    struct Fields of Transport {
        feature_select: u32,
        driver_select: u32,
        features: u64,
        status: u8,
        isr: u8,
        selected: u16,
        config_generation: u8,
        events_read: u32,
        queues: [Ring; NUM_QUEUES],
        preferred: (u32, u32),
        scanout: Option<Scanout>,
        activated: bool,
        last_frame_size: (u32, u32),
        cursor: CursorState,
    }
}

#[derive(Serialize, Deserialize)]
struct SavedResource {
    id: u32,
    format: PixelFormat,
    width: u32,
    height: u32,
    backing: Vec<BackingSeg>,
}

/// Pixels travel separately, in the order that `Gpu::blobs` returns them.
#[derive(Serialize, Deserialize)]
pub struct SavedGpu {
    pci: PciCore,
    fields: Fields,
    resources: Vec<SavedResource>,
}

impl Transport {
    fn sorted(&self) -> Vec<(&u32, &Resource)> {
        let mut resources: Vec<_> = self.resources.iter().collect();
        resources.sort_unstable_by_key(|(id, _)| **id);
        resources
    }

    fn new(initial: Resolution, dpi: u32, replug: bool) -> Self {
        let (w, h) = initial.dimensions();
        Self {
            feature_select: 0,
            driver_select: 0,
            features: 0,
            status: 0,
            isr: 0,
            config_generation: 0,
            events_read: 0,
            selected: 0,
            queues: [Ring::new(CONTROLQ_MAX), Ring::new(CURSORQ_MAX)],
            preferred: normalize_size(w as u32, h as u32),
            dpi: dpi.max(96),
            replug,
            unplugged: None,
            blank: None,
            resources: HashMap::new(),
            total_bytes: 0,
            scanout: None,
            activated: false,
            changed: None,
            size_changed: false,
            last_frame_size: (0, 0),
            cursor: CursorState::default(),
        }
    }

    fn reset(&mut self) {
        self.feature_select = 0;
        self.driver_select = 0;
        self.features = 0;
        self.status = 0;
        self.isr = 0;
        self.events_read = 0;
        self.selected = 0;
        for q in &mut self.queues {
            q.reset();
        }
        self.resources.clear();
        self.total_bytes = 0;
        self.unplugged = None;
        self.blank = None;
        self.scanout = None;
        self.activated = false;
        self.changed = None;
        self.size_changed = false;
        self.last_frame_size = (0, 0);
        if self.cursor.visible {
            self.cursor.visible = false;
            self.cursor.resource_id = 0;
            self.cursor.dirty = true;
            self.cursor.shape_dirty = false;
        }
    }

    fn enabled(&self) -> bool {
        self.status & (DRIVER_OK | FEATURES_OK | NEEDS_RESET | FAILED) == DRIVER_OK | FEATURES_OK
    }

    fn device_config(&self) -> [u8; DEVICE_LEN] {
        let mut cfg = [0u8; DEVICE_LEN];
        cfg[0..4].copy_from_slice(&self.events_read.to_le_bytes());
        // events_clear reads as 0
        cfg[8..12].copy_from_slice(&1u32.to_le_bytes()); // num_scanouts
        cfg[12..16].copy_from_slice(&0u32.to_le_bytes()); // num_capsets
        cfg
    }

    fn handle_control(&mut self, ram: &Ram, req: &[u8]) -> Vec<u8> {
        if req.len() < HDR_LEN {
            return resp_header(RESP_ERR_INVALID_PARAMETER, 0, 0).to_vec();
        }
        let cmd_type = u32_at(req, 0);
        let req_flags = u32_at(req, 4);
        let req_fence_id = u64_at(req, 8);
        let err = |code| resp_header(code, req_flags, req_fence_id).to_vec();
        let ok = || resp_header(RESP_OK_NODATA, req_flags, req_fence_id).to_vec();

        match cmd_type {
            CMD_GET_DISPLAY_INFO => {
                let mut resp = vec![0u8; DISPLAY_INFO_LEN];
                resp[..HDR_LEN].copy_from_slice(&resp_header(
                    RESP_OK_DISPLAY_INFO,
                    req_flags,
                    req_fence_id,
                ));
                let pmode = &mut resp[HDR_LEN..HDR_LEN + 24];
                pmode[8..12].copy_from_slice(&self.preferred.0.to_le_bytes());
                pmode[12..16].copy_from_slice(&self.preferred.1.to_le_bytes());
                let enabled = u32::from(self.unplugged.is_none());
                pmode[16..20].copy_from_slice(&enabled.to_le_bytes());
                resp
            }
            CMD_GET_EDID => {
                if req.len() < HDR_LEN + 8 {
                    return err(RESP_ERR_INVALID_PARAMETER);
                }
                let scanout = u32_at(req, HDR_LEN);
                if scanout != 0 {
                    return err(RESP_ERR_INVALID_SCANOUT_ID);
                }
                let mut resp = vec![0u8; EDID_RESP_LEN];
                resp[..HDR_LEN].copy_from_slice(&resp_header(
                    RESP_OK_EDID,
                    req_flags,
                    req_fence_id,
                ));
                resp[HDR_LEN..HDR_LEN + 4].copy_from_slice(&128u32.to_le_bytes());
                let edid = build_edid(self.preferred.0, self.preferred.1, self.dpi);
                resp[HDR_LEN + 8..HDR_LEN + 8 + 128].copy_from_slice(&edid);
                resp
            }
            CMD_RESOURCE_CREATE_2D => {
                if req.len() < HDR_LEN + 16 {
                    return err(RESP_ERR_INVALID_PARAMETER);
                }
                let resource_id = u32_at(req, HDR_LEN);
                let format_code = u32_at(req, HDR_LEN + 4);
                let width = u32_at(req, HDR_LEN + 8);
                let height = u32_at(req, HDR_LEN + 12);
                let Some(format) = PixelFormat::from_virtio(format_code) else {
                    return err(RESP_ERR_INVALID_PARAMETER);
                };
                if resource_id == 0
                    || width == 0
                    || height == 0
                    || width > MAX_DIM
                    || height > MAX_DIM
                    || self.resources.contains_key(&resource_id)
                {
                    return err(RESP_ERR_INVALID_PARAMETER);
                }
                if self.resources.len() >= MAX_RESOURCES {
                    return err(RESP_ERR_OUT_OF_MEMORY);
                }
                let Some(bytes) = usize::try_from(width)
                    .ok()
                    .and_then(|w| usize::try_from(height).ok().and_then(|h| w.checked_mul(h)))
                    .and_then(|px| px.checked_mul(4))
                else {
                    return err(RESP_ERR_OUT_OF_MEMORY);
                };
                if bytes > MAX_RESOURCE_BYTES
                    || self.total_bytes.saturating_add(bytes) > MAX_TOTAL_BYTES
                {
                    return err(RESP_ERR_OUT_OF_MEMORY);
                }
                self.total_bytes += bytes;
                self.resources.insert(
                    resource_id,
                    Resource {
                        format,
                        width,
                        height,
                        pixels: vec![0u8; bytes],
                        backing: Vec::new(),
                        backing_len: 0,
                    },
                );
                ok()
            }
            CMD_RESOURCE_UNREF => {
                if req.len() < HDR_LEN + 8 {
                    return err(RESP_ERR_INVALID_PARAMETER);
                }
                let resource_id = u32_at(req, HDR_LEN);
                let Some(res) = self.resources.remove(&resource_id) else {
                    return err(RESP_ERR_INVALID_RESOURCE_ID);
                };
                self.total_bytes = self.total_bytes.saturating_sub(res.pixels.len());
                if self.scanout.is_some_and(|s| s.resource_id == resource_id) {
                    self.scanout = None;
                }
                if self.cursor.resource_id == resource_id {
                    self.cursor.resource_id = 0;
                    if self.cursor.visible {
                        self.cursor.visible = false;
                        self.cursor.dirty = true;
                        self.cursor.shape_dirty = false;
                    }
                }
                ok()
            }
            CMD_RESOURCE_ATTACH_BACKING => {
                if req.len() < HDR_LEN + 8 {
                    return err(RESP_ERR_INVALID_PARAMETER);
                }
                let resource_id = u32_at(req, HDR_LEN);
                let nr_entries = u32_at(req, HDR_LEN + 4) as usize;
                if nr_entries > MAX_BACKING_ENTRIES {
                    return err(RESP_ERR_INVALID_PARAMETER);
                }
                let expected = match nr_entries
                    .checked_mul(16)
                    .and_then(|n| (HDR_LEN + 8).checked_add(n))
                {
                    Some(n) => n,
                    None => return err(RESP_ERR_INVALID_PARAMETER),
                };
                if req.len() < expected {
                    return err(RESP_ERR_INVALID_PARAMETER);
                }
                if !self.resources.contains_key(&resource_id) {
                    return err(RESP_ERR_INVALID_RESOURCE_ID);
                }
                let mut segs = Vec::with_capacity(nr_entries);
                let mut offset = 0u64;
                for i in 0..nr_entries {
                    let base = HDR_LEN + 8 + i * 16;
                    let addr = u64_at(req, base);
                    let len = u32_at(req, base + 8) as usize;
                    if len == 0 {
                        continue;
                    }
                    if ram.check_range(addr, len).is_err() {
                        return err(RESP_ERR_INVALID_PARAMETER);
                    }
                    let Some(next) = offset.checked_add(len as u64) else {
                        return err(RESP_ERR_INVALID_PARAMETER);
                    };
                    segs.push(BackingSeg { offset, addr, len });
                    offset = next;
                }
                let res = self.resources.get_mut(&resource_id).unwrap();
                res.backing = segs;
                res.backing_len = offset;
                ok()
            }
            CMD_RESOURCE_DETACH_BACKING => {
                if req.len() < HDR_LEN + 8 {
                    return err(RESP_ERR_INVALID_PARAMETER);
                }
                let resource_id = u32_at(req, HDR_LEN);
                let Some(res) = self.resources.get_mut(&resource_id) else {
                    return err(RESP_ERR_INVALID_RESOURCE_ID);
                };
                res.backing.clear();
                res.backing_len = 0;
                ok()
            }
            CMD_SET_SCANOUT => {
                if req.len() < HDR_LEN + 24 {
                    return err(RESP_ERR_INVALID_PARAMETER);
                }
                let rect = Rect::read(&req[HDR_LEN..HDR_LEN + 16]);
                let scanout_id = u32_at(req, HDR_LEN + 16);
                let resource_id = u32_at(req, HDR_LEN + 20);
                if scanout_id != 0 {
                    return err(RESP_ERR_INVALID_SCANOUT_ID);
                }
                if resource_id == 0 {
                    // Keep `activated` set so modeset transitions never flash stale boot console.
                    self.scanout = None;
                    self.blank.get_or_insert_with(Instant::now);
                    return ok();
                }
                let Some(res) = self.resources.get(&resource_id) else {
                    return err(RESP_ERR_INVALID_RESOURCE_ID);
                };
                if rect.width == 0 || rect.height == 0 || !rect.fits_in(res.width, res.height) {
                    return err(RESP_ERR_INVALID_PARAMETER);
                }
                if (rect.width, rect.height) != self.last_frame_size {
                    self.size_changed = true;
                }
                self.scanout = Some(Scanout { resource_id, rect });
                self.blank = None;
                self.activated = true;
                self.changed = Some(Rect::full(rect.width, rect.height));
                ok()
            }
            CMD_TRANSFER_TO_HOST_2D => {
                if req.len() < HDR_LEN + 32 {
                    return err(RESP_ERR_INVALID_PARAMETER);
                }
                let rect = Rect::read(&req[HDR_LEN..HDR_LEN + 16]);
                let offset = u64_at(req, HDR_LEN + 16);
                let resource_id = u32_at(req, HDR_LEN + 24);
                let Some(res) = self.resources.get_mut(&resource_id) else {
                    return err(RESP_ERR_INVALID_RESOURCE_ID);
                };
                if rect.width == 0 || rect.height == 0 {
                    return ok();
                }
                if !rect.fits_in(res.width, res.height) {
                    return err(RESP_ERR_INVALID_PARAMETER);
                }
                let row_stride = u64::from(res.width) * 4;
                let copy_bytes = u64::from(rect.width) * 4;
                let last_end = (|| {
                    let row_span = u64::from(rect.height - 1).checked_mul(row_stride)?;
                    offset.checked_add(row_span)?.checked_add(copy_bytes)
                })();
                let Some(last_end) = last_end else {
                    return err(RESP_ERR_INVALID_PARAMETER);
                };
                if last_end > res.backing_len {
                    return err(RESP_ERR_INVALID_PARAMETER);
                }
                // The board lock also guards disk completions. Read straight
                // into the resource and select the conversion once per row.
                let res_stride = res.width as usize * 4;
                let x_byte = rect.x as usize * 4;
                for row in 0..rect.height {
                    let src_off = offset + u64::from(row) * row_stride;
                    let dst_start = (rect.y as usize + row as usize) * res_stride + x_byte;
                    let dst = &mut res.pixels[dst_start..dst_start + copy_bytes as usize];
                    if read_backing(ram, &res.backing, src_off, dst).is_err() {
                        return err(RESP_ERR_UNSPEC);
                    }
                    res.format.convert_to_rgba(dst);
                }
                ok()
            }
            CMD_RESOURCE_FLUSH => {
                if req.len() < HDR_LEN + 24 {
                    return err(RESP_ERR_INVALID_PARAMETER);
                }
                let rect = Rect::read(&req[HDR_LEN..HDR_LEN + 16]);
                let resource_id = u32_at(req, HDR_LEN + 16);
                let Some(res) = self.resources.get(&resource_id) else {
                    return err(RESP_ERR_INVALID_RESOURCE_ID);
                };
                if !rect.fits_in(res.width, res.height) {
                    return err(RESP_ERR_INVALID_PARAMETER);
                }
                if let Some(scanout) = self.scanout
                    && scanout.resource_id == resource_id
                    && let Some(part) = rect.seen_through(scanout.rect)
                {
                    self.changed = Some(self.changed.map_or(part, |c| c.union(part)));
                }
                ok()
            }
            _ => err(RESP_ERR_UNSPEC),
        }
    }

    fn handle_cursor(&mut self, req: &[u8]) -> [u8; HDR_LEN] {
        if req.len() < HDR_LEN + 32 {
            return resp_header(RESP_ERR_INVALID_PARAMETER, 0, 0);
        }
        let cmd_type = u32_at(req, 0);
        let req_flags = u32_at(req, 4);
        let req_fence_id = u64_at(req, 8);
        let scanout_id = u32_at(req, HDR_LEN);
        if scanout_id != 0 {
            return resp_header(RESP_ERR_INVALID_SCANOUT_ID, req_flags, req_fence_id);
        }
        let x = u32_at(req, HDR_LEN + 4) as i32;
        let y = u32_at(req, HDR_LEN + 8) as i32;
        let resource_id = u32_at(req, HDR_LEN + 16);
        match cmd_type {
            CMD_MOVE_CURSOR => {
                if self.cursor.x != x || self.cursor.y != y {
                    self.cursor.x = x;
                    self.cursor.y = y;
                    self.cursor.dirty = true;
                }
                resp_header(RESP_OK_NODATA, req_flags, req_fence_id)
            }
            CMD_UPDATE_CURSOR => {
                self.cursor.x = x;
                self.cursor.y = y;
                if resource_id == 0 {
                    self.cursor.resource_id = 0;
                    self.cursor.visible = false;
                    self.cursor.dirty = true;
                    self.cursor.shape_dirty = false;
                    return resp_header(RESP_OK_NODATA, req_flags, req_fence_id);
                }
                let Some(res) = self.resources.get(&resource_id) else {
                    return resp_header(RESP_ERR_INVALID_RESOURCE_ID, req_flags, req_fence_id);
                };
                self.cursor.resource_id = resource_id;
                self.cursor.width = res.width;
                self.cursor.height = res.height;
                self.cursor.rgba = unpremultiply_rgba(&res.pixels);
                self.cursor.generation = self.cursor.generation.wrapping_add(1);
                self.cursor.visible = true;
                self.cursor.dirty = true;
                self.cursor.shape_dirty = true;
                resp_header(RESP_OK_NODATA, req_flags, req_fence_id)
            }
            _ => resp_header(RESP_ERR_UNSPEC, req_flags, req_fence_id),
        }
    }

    fn process(
        &mut self,
        pci: &mut PciCore,
        ram: &Ram,
        index: usize,
        sink: &dyn InterruptSink,
    ) -> Result<()> {
        if !self.enabled() || index >= NUM_QUEUES || !self.queues[index].enabled {
            return Ok(());
        }
        let avail = self.queues[index].available(ram)?;
        if avail == 0 {
            return Ok(());
        }
        let allow_indirect = self.features & INDIRECT_DESC != 0;
        let mut completed = false;
        for _ in 0..avail {
            let q = self.queues[index];
            let slot = u64::from(q.last % q.size);
            let head = u16::from_le_bytes(ram.read(q.avail + 4 + 2 * slot)?);
            let chain = q.chain(ram, head, allow_indirect)?;
            let written = match index {
                CONTROLQ => {
                    let resp = self.handle_control(ram, &chain.read);
                    if chain.write_len() >= HDR_LEN {
                        write_out(ram, &chain.write, &resp)? as u32
                    } else {
                        0
                    }
                }
                CURSORQ => {
                    let resp = self.handle_cursor(&chain.read);
                    if chain.write_len() >= HDR_LEN {
                        write_out(ram, &chain.write, &resp)? as u32
                    } else {
                        0
                    }
                }
                _ => 0,
            };
            self.queues[index].complete(ram, head, written)?;
            completed = true;
        }
        if completed && self.queues[index].publish(ram)? {
            pci.signal_queue(index, &mut self.isr, sink);
        }
        Ok(())
    }

    fn write_events_clear(&mut self, off: usize, width: u8, v: u32) {
        let mut bytes = [0u8; 4];
        let v_bytes = v.to_le_bytes();
        for (i, &b) in v_bytes.iter().enumerate().take(width as usize) {
            let lane = off + i;
            if (4..8).contains(&lane) {
                bytes[lane - 4] = b;
            }
        }
        self.events_read &= !u32::from_le_bytes(bytes);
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
        if off >= DEVICE {
            let dev_off = off - DEVICE;
            if let Some(v) = write {
                if dev_off < 8 && dev_off + width as usize > 4 {
                    self.write_events_clear(dev_off, width, v);
                }
                return Ok(0);
            }
            return Ok(extract(&self.device_config(), dev_off, width));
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
                (16, 2) => {
                    pci.set_config_vector(v as u16);
                }
                (20, 1) if v == 0 => {
                    self.reset();
                    pci.reset_vectors();
                }
                (20, 1) => {
                    self.status = v as u8 | (self.status & NEEDS_RESET);
                    if self.features & !OFFERED != 0 || self.features & VERSION_1 == 0 {
                        self.status &= !(FEATURES_OK | DRIVER_OK);
                    }
                }
                (22, 2) => self.selected = v as u16,
                (26, 2) if usize::from(self.selected) < NUM_QUEUES => {
                    pci.set_queue_vector(usize::from(self.selected), v as u16);
                }
                (NOTIFY..ISR, 2) => self.process(pci, ram, v as usize, sink)?,
                _ => {
                    if let Some(q) = self.queues.get_mut(usize::from(self.selected))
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
        let q = self.queues.get(usize::from(self.selected));
        Ok(match off {
            0 => self.feature_select,
            4 => match self.feature_select {
                0 => (OFFERED & 0xffff_ffff) as u32,
                1 => (OFFERED >> 32) as u32,
                _ => 0,
            },
            8 => self.driver_select,
            12 if self.driver_select < 2 => (self.features >> (32 * self.driver_select)) as u32,
            16 => u32::from(pci.config_vector),
            18 => NUM_QUEUES as u32,
            20 => self.status.into(),
            21 => self.config_generation.into(),
            22 => self.selected.into(),
            24 => q.map_or(0, |q| q.size.into()),
            26 => pci
                .queue_vectors
                .get(usize::from(self.selected))
                .copied()
                .map_or(u32::from(NO_VECTOR), u32::from),
            28 => q.map_or(0, |q| q.enabled.into()),
            30 => self.selected.into(),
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

fn read_backing(ram: &Ram, segs: &[BackingSeg], start: u64, dst: &mut [u8]) -> Result<()> {
    if dst.is_empty() {
        return Ok(());
    }
    let mut idx = segs.partition_point(|s| s.offset + s.len as u64 <= start);
    let mut pos = start;
    let mut written = 0usize;
    while written < dst.len() {
        let seg = segs
            .get(idx)
            .ok_or_else(|| anyhow::anyhow!("backing read out of bounds"))?;
        let in_seg = (pos - seg.offset) as usize;
        let avail = seg.len - in_seg;
        let take = avail.min(dst.len() - written);
        ram.get_aligned(seg.addr + in_seg as u64, &mut dst[written..written + take])?;
        written += take;
        pos += take as u64;
        idx += 1;
    }
    Ok(())
}

pub struct Gpu {
    pci: PciCore,
    state: Transport,
}

impl Gpu {
    pub fn new(initial: Resolution, dpi: u32, replug: bool) -> Self {
        Self {
            pci: PciCore::new(Self::spec(0x80)),
            state: Transport::new(initial, dpi, replug),
        }
    }

    /// Leave room for the windows of `Video` in the same device, and look like
    /// a VGA adapter, as QEMU's `virtio-vga` does. Firmware and Windows Setup
    /// use the framebuffer, and the virtio driver takes over from it. The one
    /// for Windows does not look at I/O windows.
    pub fn with_framebuffer(self) -> Self {
        Self {
            pci: PciCore::in_memory(Self::spec(0), 4),
            ..self
        }
    }

    fn spec(subclass: u8) -> DeviceSpec {
        DeviceSpec {
            slot: SLOT,
            device_id: 0x1050,
            subsystem_id: 0x0010,
            class: 3,
            subclass,
            notify_off: NOTIFY,
            notify_len: 4,
            isr_off: ISR,
            device_off: DEVICE,
            device_len: DEVICE_LEN as u8,
            num_queues: NUM_QUEUES,
            num_vectors: 1 + NUM_QUEUES,
        }
    }

    pub fn save(&self) -> SavedGpu {
        SavedGpu {
            pci: self.pci.clone(),
            fields: self.state.save_fields(),
            resources: self
                .state
                .sorted()
                .into_iter()
                .map(|(&id, r)| SavedResource {
                    id,
                    format: r.format,
                    width: r.width,
                    height: r.height,
                    backing: r.backing.clone(),
                })
                .collect(),
        }
    }

    /// The pixels of every resource, then those of the cursor.
    pub fn blobs(&self) -> Vec<&[u8]> {
        let resources = self.state.sorted();
        resources
            .into_iter()
            .map(|(_, r)| r.pixels.as_slice())
            .chain([self.state.cursor.rgba.as_slice()])
            .collect()
    }

    pub fn restore(&mut self, mut saved: SavedGpu, blobs: Vec<Vec<u8>>, ram: &Ram) -> Result<()> {
        ensure!(
            blobs.len() == saved.resources.len() + 1,
            "saved GPU resource mismatch"
        );
        for q in saved.fields.queues.iter_mut().filter(|q| q.enabled) {
            q.enable(ram)?;
        }
        self.pci.restore(saved.pci)?;
        let state = &mut self.state;
        state.load_fields(saved.fields);
        let mut blobs = blobs.into_iter();
        for (r, pixels) in saved.resources.into_iter().zip(&mut blobs) {
            ensure!(
                pixels.len() == r.width as usize * r.height as usize * 4,
                "saved GPU resource mismatch"
            );
            for seg in &r.backing {
                ram.check_range(seg.addr, seg.len)?;
            }
            state.total_bytes += pixels.len();
            let resource = Resource {
                format: r.format,
                width: r.width,
                height: r.height,
                pixels,
                backing_len: r.backing.last().map_or(0, |s| s.offset + s.len as u64),
                backing: r.backing,
            };
            state.resources.insert(r.id, resource);
        }
        if let Some(scanout) = state.scanout {
            ensure!(
                state
                    .resources
                    .get(&scanout.resource_id)
                    .is_some_and(|r| scanout.rect.fits_in(r.width, r.height)),
                "saved GPU scanout mismatch"
            );
        }
        // The console is new and has not seen anything yet.
        state.cursor.rgba = blobs.next().unwrap_or_default();
        state.cursor.dirty = true;
        state.cursor.shape_dirty = state.cursor.visible;
        state.changed = state
            .scanout
            .map(|s| Rect::full(s.rect.width, s.rect.height));
        state.size_changed = true;
        // The guest may be on another monitor now, or miss the one that was
        // disconnected when it was suspended. Make it look again at once.
        state.unplugged = Some(Instant::now());
        Ok(())
    }

    pub fn activated(&self) -> bool {
        self.state.activated
    }

    pub fn is_dirty(&self) -> bool {
        self.state.changed.is_some()
    }

    pub fn size_changed(&self) -> bool {
        self.state.size_changed
    }

    pub fn request_resize(&mut self, width: u32, height: u32, dpi: u32, sink: &dyn InterruptSink) {
        let next = (normalize_size(width, height), dpi.max(96));
        if next == (self.state.preferred, self.state.dpi) {
            return;
        }
        let state = &mut self.state;
        let week = |s: &Transport| week(s.preferred.0, s.preferred.1, s.dpi);
        let before = week(state);
        (state.preferred, state.dpi) = next;
        if state.replug && state.activated && week(state) != before && state.unplugged.is_none() {
            state.unplugged = Some(Instant::now() + UNPLUG_LIMIT);
            state.blank = None;
        }
        self.announce(sink);
    }

    /// Tell the guest that its monitor has changed.
    fn announce(&mut self, sink: &dyn InterruptSink) {
        self.state.events_read |= VIRTIO_GPU_EVENT_DISPLAY;
        self.state.config_generation = self.state.config_generation.wrapping_add(1);
        if self.state.enabled() {
            self.pci.signal_config(&mut self.state.isr, sink);
        }
    }

    /// Connect the monitor again once the guest has noticed that it is gone.
    pub fn poll(&mut self, sink: &dyn InterruptSink) {
        if let Some(limit) = self.state.unplugged
            && (Instant::now() >= limit
                || self.state.blank.is_some_and(|t| t.elapsed() >= UNPLUG_TIME))
        {
            self.state.unplugged = None;
            self.announce(sink);
        }
    }

    /// Copy the picture. Returns its size and the part that has changed since
    /// the last call.
    pub fn take_frame(&mut self, out: &mut Vec<u8>) -> Option<(u32, u32, Rect)> {
        let scanout = self.state.scanout?;
        let res = self.state.resources.get(&scanout.resource_id)?;
        let rect = scanout.rect;
        let w = rect.width as usize;
        let h = rect.height as usize;
        let res_stride = res.width as usize * 4;
        let x_byte = rect.x as usize * 4;
        out.resize(w * h * 4, 0);
        for row in 0..h {
            let src_start = (rect.y as usize + row) * res_stride + x_byte;
            let dst_start = row * w * 4;
            let dst_row = &mut out[dst_start..dst_start + w * 4];
            dst_row.copy_from_slice(&res.pixels[src_start..src_start + w * 4]);
            for px in dst_row.as_chunks_mut::<4>().0.iter_mut() {
                px[3] = 255;
            }
        }
        let full = Rect::full(rect.width, rect.height);
        let changed = self.state.changed.take().unwrap_or(full);
        self.state.size_changed = false;
        self.state.last_frame_size = (rect.width, rect.height);
        Some((rect.width, rect.height, changed))
    }

    pub fn take_cursor(&mut self) -> Option<CursorUpdate> {
        if !self.state.cursor.dirty {
            return None;
        }
        self.state.cursor.dirty = false;
        let shape = if self.state.cursor.shape_dirty && self.state.cursor.visible {
            self.state.cursor.shape_dirty = false;
            Some(CursorShape {
                generation: self.state.cursor.generation,
                width: self.state.cursor.width,
                height: self.state.cursor.height,
                rgba: self.state.cursor.rgba.clone(),
            })
        } else {
            None
        };
        Some(CursorUpdate {
            visible: self.state.cursor.visible,
            x: self.state.cursor.x,
            y: self.state.cursor.y,
            shape,
        })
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

    pub fn mmio(
        &mut self,
        ram: &Ram,
        offset: u64,
        data: &mut [u8],
        write: bool,
        sink: &dyn InterruptSink,
    ) {
        let Some(first) = self.pci.register(offset) else {
            return self.pci.mmio(offset, data, write, sink);
        };
        for (i, part) in data.chunks_mut(4).enumerate() {
            let mut value = [0; 4];
            value[..part.len()].copy_from_slice(part);
            let write = write.then_some(u32::from_le_bytes(value));
            let value = self.access(ram, first + 4 * i, part.len() as u8, write, sink);
            if write.is_none() {
                part.copy_from_slice(&value.to_le_bytes()[..part.len()]);
            }
        }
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
                let value = self.access(ram, offset, len, data, sink);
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
        if !self.pci.io_enabled() {
            return u32::MAX;
        }
        self.access(ram, off, width, write, sink)
    }

    fn access(
        &mut self,
        ram: &Ram,
        off: usize,
        width: u8,
        write: Option<u32>,
        sink: &dyn InterruptSink,
    ) -> u32 {
        match self
            .state
            .access(&mut self.pci, ram, off, width, write, sink)
        {
            Ok(v) => v,
            Err(e) => {
                tracing::warn!(offset = off, error = %e, "disabling invalid virtio-gpu device");
                self.state.status |= NEEDS_RESET;
                self.pci.signal_config(&mut self.state.isr, sink);
                0
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CTRL_DESC: u64 = 0x10000;
    const CTRL_AVAIL: u64 = 0x12000;
    const CTRL_USED: u64 = 0x13000;
    const CUR_DESC: u64 = 0x14000;
    const CUR_AVAIL: u64 = 0x15000;
    const CUR_USED: u64 = 0x16000;
    const REQ_BUF: u64 = 0x20000;
    const RESP_BUF: u64 = 0x30000;
    const PIX_BUF: u64 = 0x40000;

    fn write_desc(ram: &Ram, base: u64, i: u16, addr: u64, len: u32, flags: u16, next: u16) {
        let d = base + u64::from(i) * 16;
        ram.put(d, &addr.to_le_bytes()).unwrap();
        ram.put(d + 8, &len.to_le_bytes()).unwrap();
        ram.put(d + 12, &flags.to_le_bytes()).unwrap();
        ram.put(d + 14, &next.to_le_bytes()).unwrap();
    }

    fn setup_gpu(ram: &Ram, features: u64) -> Gpu {
        let sink = crate::ioapic::TestSink::new();
        let mut gpu = Gpu::new(Resolution::Hd, 96, true);
        // Acknowledge features
        gpu.io(ram, 20, 1, Some(3), &sink); // ACK | DRIVER
        gpu.io(ram, 8, 4, Some(0), &sink);
        gpu.io(ram, 12, 4, Some((features & 0xffff_ffff) as u32), &sink);
        gpu.io(ram, 8, 4, Some(1), &sink);
        gpu.io(ram, 12, 4, Some((features >> 32) as u32), &sink);
        gpu.io(ram, 20, 1, Some(11), &sink); // + FEATURES_OK
        assert_eq!(
            gpu.io(ram, 20, 1, None, &sink) & u32::from(FEATURES_OK),
            u32::from(FEATURES_OK)
        );
        for (idx, size, desc, avail, used) in [
            (0u32, 16u32, CTRL_DESC, CTRL_AVAIL, CTRL_USED),
            (1u32, 16u32, CUR_DESC, CUR_AVAIL, CUR_USED),
        ] {
            gpu.io(ram, 22, 2, Some(idx), &sink);
            gpu.io(ram, 24, 2, Some(size), &sink);
            gpu.io(ram, 32, 4, Some(desc as u32), &sink);
            gpu.io(ram, 36, 4, Some((desc >> 32) as u32), &sink);
            gpu.io(ram, 40, 4, Some(avail as u32), &sink);
            gpu.io(ram, 44, 4, Some((avail >> 32) as u32), &sink);
            gpu.io(ram, 48, 4, Some(used as u32), &sink);
            gpu.io(ram, 52, 4, Some((used >> 32) as u32), &sink);
            gpu.io(ram, 28, 2, Some(1), &sink);
        }
        gpu.io(ram, 20, 1, Some(15), &sink); // + DRIVER_OK
        gpu
    }

    fn send_cmd(gpu: &mut Gpu, ram: &Ram, queue: usize, req: &[u8], resp_len: usize) -> Vec<u8> {
        let sink = crate::ioapic::TestSink::new();
        let (desc, avail, used) = if queue == CONTROLQ {
            (CTRL_DESC, CTRL_AVAIL, CTRL_USED)
        } else {
            (CUR_DESC, CUR_AVAIL, CUR_USED)
        };
        let idx = ram.load_index(avail + 2).unwrap();
        ram.put(REQ_BUF, req).unwrap();
        if resp_len > 0 {
            ram.put(RESP_BUF, &vec![0u8; resp_len]).unwrap();
            write_desc(ram, desc, 0, REQ_BUF, req.len() as u32, 1, 1);
            write_desc(ram, desc, 1, RESP_BUF, resp_len as u32, 2, 0);
        } else {
            write_desc(ram, desc, 0, REQ_BUF, req.len() as u32, 0, 0);
        }
        ram.put(avail + 4 + u64::from(idx % 16) * 2, &0u16.to_le_bytes())
            .unwrap();
        ram.store_index(avail + 2, idx.wrapping_add(1)).unwrap();
        gpu.io(ram, NOTIFY, 2, Some(queue as u32), &sink);
        assert!(gpu.intx_asserted());
        assert_eq!(gpu.io(ram, ISR, 1, None, &sink), 1);
        assert_eq!(ram.load_index(used + 2).unwrap(), idx.wrapping_add(1));
        if resp_len > 0 {
            let mut out = vec![0u8; resp_len];
            ram.get(RESP_BUF, &mut out).unwrap();
            out
        } else {
            Vec::new()
        }
    }

    fn send_indirect_cmd(gpu: &mut Gpu, ram: &Ram, req: &[u8], resp_len: usize) -> Vec<u8> {
        let sink = crate::ioapic::TestSink::new();
        let ind = 0x18000u64;
        let idx = ram.load_index(CTRL_AVAIL + 2).unwrap();
        ram.put(REQ_BUF, req).unwrap();
        ram.put(RESP_BUF, &vec![0u8; resp_len]).unwrap();
        write_desc(ram, ind, 0, REQ_BUF, req.len() as u32, 1, 1);
        write_desc(ram, ind, 1, RESP_BUF, resp_len as u32, 2, 0);
        write_desc(ram, CTRL_DESC, 0, ind, 32, 4, 0);
        ram.put(
            CTRL_AVAIL + 4 + u64::from(idx % 16) * 2,
            &0u16.to_le_bytes(),
        )
        .unwrap();
        ram.store_index(CTRL_AVAIL + 2, idx.wrapping_add(1))
            .unwrap();
        gpu.io(ram, NOTIFY, 2, Some(CONTROLQ as u32), &sink);
        gpu.io(ram, ISR, 1, None, &sink);
        let mut out = vec![0u8; resp_len];
        ram.get(RESP_BUF, &mut out).unwrap();
        out
    }

    fn cmd_hdr(cmd: u32, flags: u32, fence_id: u64) -> Vec<u8> {
        let mut b = vec![0u8; HDR_LEN];
        b[0..4].copy_from_slice(&cmd.to_le_bytes());
        b[4..8].copy_from_slice(&flags.to_le_bytes());
        b[8..16].copy_from_slice(&fence_id.to_le_bytes());
        b
    }

    #[test]
    fn edid_checksum_identity_and_4k_timing() {
        for (w, h) in [
            (640, 480),
            (1280, 720),
            (1360, 768),
            (1920, 1080),
            (2560, 1440),
            (3840, 2160),
        ] {
            let (nw, nh) = normalize_size(w, h);
            let edid = build_edid(nw, nh, 96);
            assert_eq!(edid.iter().fold(0u8, |a, &b| a.wrapping_add(b)), 0);
            assert_eq!(&edid[..8], &[0, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0]);
            assert_eq!(&edid[8..10], &[0x0a, 0xcd]); // BVM
            assert_eq!(&edid[18..20], &[1, 4]); // EDID 1.4
            assert_eq!(&edid[95..108], b"BlueVM GPU\n  ");
            let dtd = &edid[54..72];
            let pclk = u16::from_le_bytes([dtd[0], dtd[1]]);
            assert!(pclk > 0);
            let parsed_w = u32::from(dtd[2]) | (u32::from(dtd[4] >> 4) << 8);
            let parsed_h = u32::from(dtd[5]) | (u32::from(dtd[7] >> 4) << 8);
            assert_eq!((parsed_w, parsed_h), (nw, nh));
        }
        assert_eq!(normalize_size(100, 100), (640, 480));
        assert_eq!(normalize_size(1366, 769), (1360, 768));
        assert_eq!(normalize_size(9999, 9999), (3840, 2160));
    }

    /// The scale that GNOME (Mutter 51) chooses for a new monitor.
    fn gnome_scale(edid: &[u8; 128], width: u32, height: u32) -> f32 {
        let (w, h) = (f32::from(edid[21]) * 10., f32::from(edid[22]) * 10.);
        if matches!((edid[21], edid[22]), (16, 9 | 10) | (160, 90 | 100)) {
            return 1.;
        }
        let inches = w.hypot(h) / 25.4;
        let target = if inches < 20. { 135. } else { 110. };
        let perfect = (width as f32).hypot(height as f32) / inches / target;
        let mut scales = vec![];
        for q in 1..=4 {
            for p in q..=4 * q {
                let fits = (width * q).is_multiple_of(p) && (height * q).is_multiple_of(p);
                if fits && (width * q / p) * (height * q / p) >= 800 * 480 {
                    scales.push(p as f32 / q as f32);
                }
            }
        }
        let error = |scale: &f32| (scale - perfect).abs();
        scales
            .into_iter()
            .min_by(|a, b| error(a).total_cmp(&error(b)))
            .unwrap()
    }

    /// The scale that KDE Plasma (KWin 6.8) chooses for a new monitor.
    fn kde_scale(edid: &[u8; 128], width: u32, height: u32) -> f32 {
        let w = u32::from(edid[66]) | (u32::from(edid[68] >> 4) << 8);
        let h = u32::from(edid[67]) | (u32::from(edid[68] & 15) << 8);
        let target = if h > 500 { 30.5 } else { 96. };
        let scale = |pixels: u32, mm: u32| {
            let pixels = pixels as f32;
            let limit = (pixels / 800.).clamp(1., 3.);
            (pixels * 25.4 / mm as f32 / target).clamp(1., limit)
        };
        let scale = (scale(width, w).min(scale(height, h)) * 20.).round() / 20.;
        if scale < 1.2 {
            1.
        } else if (scale - scale.round()).abs() < 0.06 {
            scale.round()
        } else {
            scale
        }
    }

    #[test]
    fn desktops_choose_the_scale_of_the_host() {
        for percent in [100, 125, 150, 175, 200, 225, 250, 300] {
            let expected = percent as f32 / 100.;
            let dpi = percent * 96 / 100;
            // Every size in steps that suit all of these scales.
            for width in (1680..=3840).step_by(120) {
                for height in (900..=2160).step_by(90) {
                    let edid = build_edid(width, height, dpi);
                    let context = format!("{width}x{height} at {percent}%");
                    let divides = (width * 100).is_multiple_of(percent)
                        && (height * 100).is_multiple_of(percent);
                    let area = (width * 100 / percent) * (height * 100 / percent);
                    if divides && area >= 800 * 480 {
                        assert_eq!(gnome_scale(&edid, width, height), expected, "{context}");
                    }
                    if width.min(height) * 100 / percent >= 800 {
                        assert_eq!(kde_scale(&edid, width, height), expected, "{context}");
                    }
                }
            }
        }
        // KDE must see another monitor whenever it should choose another scale.
        let mut weeks = HashMap::new();
        for dpi in [96, 120, 144, 168, 192, 288] {
            for height in (480..=2160).step_by(2) {
                let edid = build_edid(3840, height, dpi);
                let scale = kde_scale(&edid, 3840, height);
                let known = *weeks.entry(edid[16]).or_insert(scale);
                assert!((known - scale).abs() < 0.06, "{height} at {dpi}: {scale}");
                assert!((1..=53).contains(&edid[16]));
                assert_eq!(edid[16] == 1, scale == 1., "{height} at {dpi}");
            }
        }
        // The default size at 150% would measure 16 x 9 cm.
        let edid = build_edid(1280, 720, 144);
        assert_ne!((edid[21], edid[22]), (16, 9));
        // 1.5 does not divide it, so GNOME takes the closest scale that does.
        assert_eq!(gnome_scale(&edid, 1280, 720), 4. / 3.);
        assert_eq!(gnome_scale(&build_edid(1280, 720, 120), 1280, 720), 1.25);
    }

    #[test]
    fn pci_config_capabilities_and_events() {
        let ram = Ram::new(8 << 20).unwrap();
        let sink = crate::ioapic::TestSink::new();
        let mut gpu = Gpu::new(Resolution::Hd, 96, false);
        assert_eq!(gpu.pci(&ram, 0, 4, None, &sink), 0x1050_1af4);
        assert_eq!(gpu.pci(&ram, 44, 4, None, &sink), 0x0010_1af4);
        assert_eq!(gpu.pci(&ram, 60, 1, None, &sink), 22); // GSI 16 + (7-1)
        gpu.pci(&ram, 16, 4, Some(u32::MAX), &sink);
        assert_eq!(gpu.pci(&ram, 16, 4, None, &sink), 0xffff_ff01);
        gpu.pci(&ram, 16, 4, Some(0x1601), &sink);
        assert_eq!(gpu.offset(0x1600), Some(0));
        assert_eq!(gpu.offset(0x16ff), Some(255));
        assert_eq!(gpu.offset(0x1700), None);
        // Resize before DRIVER_OK updates config_generation & events_read without IRQ.
        gpu.request_resize(1600, 900, 96, &sink);
        assert!(!gpu.intx_asserted());
        assert_eq!(gpu.io(&ram, 21, 1, None, &sink), 1);
        assert_eq!(
            gpu.io(&ram, DEVICE, 4, None, &sink),
            VIRTIO_GPU_EVENT_DISPLAY
        );
        // Clear via byte write at offset DEVICE + 4.
        gpu.io(&ram, DEVICE + 4, 1, Some(1), &sink);
        assert_eq!(gpu.io(&ram, DEVICE, 4, None, &sink), 0);
        // No-op resize is ignored.
        gpu.request_resize(1600, 900, 96, &sink);
        assert_eq!(gpu.io(&ram, 21, 1, None, &sink), 1);
    }

    #[test]
    fn control_commands_fences_indirect_and_formats() {
        let ram = Ram::new(8 << 20).unwrap();
        let mut gpu = setup_gpu(&ram, OFFERED);

        // GET_DISPLAY_INFO with fence
        let resp = send_cmd(
            &mut gpu,
            &ram,
            CONTROLQ,
            &cmd_hdr(CMD_GET_DISPLAY_INFO, VIRTIO_GPU_FLAG_FENCE, 42),
            DISPLAY_INFO_LEN,
        );
        assert_eq!(u32_at(&resp, 0), RESP_OK_DISPLAY_INFO);
        assert_eq!(u32_at(&resp, 4), VIRTIO_GPU_FLAG_FENCE);
        assert_eq!(u64_at(&resp, 8), 42);
        assert_eq!(u32_at(&resp, HDR_LEN + 8), 1280);
        assert_eq!(u32_at(&resp, HDR_LEN + 12), 720);
        assert_eq!(u32_at(&resp, HDR_LEN + 16), 1);

        // GET_EDID via indirect descriptor
        let mut req = cmd_hdr(CMD_GET_EDID, 0, 0);
        req.extend_from_slice(&0u32.to_le_bytes());
        req.extend_from_slice(&0u32.to_le_bytes());
        let resp = send_indirect_cmd(&mut gpu, &ram, &req, EDID_RESP_LEN);
        assert_eq!(u32_at(&resp, 0), RESP_OK_EDID);
        assert_eq!(u32_at(&resp, HDR_LEN), 128);
        assert_eq!(
            resp[HDR_LEN + 8..HDR_LEN + 8 + 128]
                .iter()
                .fold(0u8, |a, &b| a.wrapping_add(b)),
            0
        );

        // Invalid scanout rejected
        let mut bad_edid = cmd_hdr(CMD_GET_EDID, 0, 0);
        bad_edid.extend_from_slice(&1u32.to_le_bytes());
        bad_edid.extend_from_slice(&0u32.to_le_bytes());
        assert_eq!(
            u32_at(&send_cmd(&mut gpu, &ram, CONTROLQ, &bad_edid, HDR_LEN), 0),
            RESP_ERR_INVALID_SCANOUT_ID
        );

        // Create 4x2 B8G8R8X8 resource, attach split backing, transfer dirty rect, scanout, flush
        let mut create = cmd_hdr(CMD_RESOURCE_CREATE_2D, 0, 0);
        for v in [1u32, 2, 4, 2] {
            create.extend_from_slice(&v.to_le_bytes());
        }
        assert_eq!(
            u32_at(&send_cmd(&mut gpu, &ram, CONTROLQ, &create, HDR_LEN), 0),
            RESP_OK_NODATA
        );
        // Guest pixels: B, G, R, X
        let mut src = [0u8; 32];
        for i in 0..8 {
            src[i * 4..i * 4 + 4].copy_from_slice(&[10 + i as u8, 20, 30, 0]);
        }
        ram.put(PIX_BUF, &src[..16]).unwrap();
        ram.put(PIX_BUF + 0x1000, &src[16..]).unwrap();
        let mut attach = cmd_hdr(CMD_RESOURCE_ATTACH_BACKING, 0, 0);
        attach.extend_from_slice(&1u32.to_le_bytes());
        attach.extend_from_slice(&2u32.to_le_bytes());
        attach.extend_from_slice(&PIX_BUF.to_le_bytes());
        attach.extend_from_slice(&16u32.to_le_bytes());
        attach.extend_from_slice(&0u32.to_le_bytes());
        attach.extend_from_slice(&(PIX_BUF + 0x1000).to_le_bytes());
        attach.extend_from_slice(&16u32.to_le_bytes());
        attach.extend_from_slice(&0u32.to_le_bytes());
        assert_eq!(
            u32_at(&send_cmd(&mut gpu, &ram, CONTROLQ, &attach, HDR_LEN), 0),
            RESP_OK_NODATA
        );

        // Transfer only (1, 0, 2, 2)
        let mut xfer = cmd_hdr(CMD_TRANSFER_TO_HOST_2D, VIRTIO_GPU_FLAG_FENCE, 99);
        for v in [1u32, 0, 2, 2] {
            xfer.extend_from_slice(&v.to_le_bytes());
        }
        xfer.extend_from_slice(&4u64.to_le_bytes()); // offset = pixel (1,0)
        xfer.extend_from_slice(&1u32.to_le_bytes());
        xfer.extend_from_slice(&0u32.to_le_bytes());
        let resp = send_cmd(&mut gpu, &ram, CONTROLQ, &xfer, HDR_LEN);
        assert_eq!(u32_at(&resp, 0), RESP_OK_NODATA);
        assert_eq!(u64_at(&resp, 8), 99);

        // Zero-area transfer is a valid no-op
        let mut noop = cmd_hdr(CMD_TRANSFER_TO_HOST_2D, 0, 0);
        for v in [0u32, 0, 0, 0] {
            noop.extend_from_slice(&v.to_le_bytes());
        }
        noop.extend_from_slice(&0u64.to_le_bytes());
        noop.extend_from_slice(&1u32.to_le_bytes());
        noop.extend_from_slice(&0u32.to_le_bytes());
        assert_eq!(
            u32_at(&send_cmd(&mut gpu, &ram, CONTROLQ, &noop, HDR_LEN), 0),
            RESP_OK_NODATA
        );

        // Set scanout (4x2)
        let mut scan = cmd_hdr(CMD_SET_SCANOUT, 0, 0);
        for v in [0u32, 0, 4, 2, 0, 1] {
            scan.extend_from_slice(&v.to_le_bytes());
        }
        assert_eq!(
            u32_at(&send_cmd(&mut gpu, &ram, CONTROLQ, &scan, HDR_LEN), 0),
            RESP_OK_NODATA
        );
        assert!(gpu.activated() && gpu.is_dirty() && gpu.size_changed());
        let mut frame = Vec::new();
        let full = Rect::full(4, 2);
        assert_eq!(gpu.take_frame(&mut frame), Some((4, 2, full)));
        assert_eq!(&frame[0..4], &[0, 0, 0, 255]); // untouched
        assert_eq!(&frame[4..8], &[30, 20, 11, 255]); // BGRX -> RGBA
        assert_eq!(&frame[20..24], &[30, 20, 15, 255]); // row 1 col 1

        // Modeset disable keeps activated=true
        let mut disable = cmd_hdr(CMD_SET_SCANOUT, 0, 0);
        for v in [0u32, 0, 0, 0, 0, 0] {
            disable.extend_from_slice(&v.to_le_bytes());
        }
        send_cmd(&mut gpu, &ram, CONTROLQ, &disable, HDR_LEN);
        assert!(gpu.activated());

        // Resize after DRIVER_OK asserts INTx config bit.
        let sink = crate::ioapic::TestSink::new();
        gpu.request_resize(1920, 1080, 96, &sink);
        assert!(gpu.intx_asserted());
        assert_eq!(gpu.io(&ram, ISR, 1, None, &sink), 2);

        // Bounds guard: oversized resource fails with OUT_OF_MEMORY
        let mut huge = cmd_hdr(CMD_RESOURCE_CREATE_2D, 0, 0);
        for v in [2u32, 1, 8000, 8000] {
            huge.extend_from_slice(&v.to_le_bytes());
        }
        assert_eq!(
            u32_at(&send_cmd(&mut gpu, &ram, CONTROLQ, &huge, HDR_LEN), 0),
            RESP_ERR_OUT_OF_MEMORY
        );

        for (format, mut row) in [
            (PixelFormat::B8G8R8A8, [1, 2, 3, 4, 5, 6, 7, 8]),
            (PixelFormat::B8G8R8X8, [1, 2, 3, 4, 5, 6, 7, 8]),
            (PixelFormat::A8R8G8B8, [4, 3, 2, 1, 8, 7, 6, 5]),
            (PixelFormat::X8R8G8B8, [4, 3, 2, 1, 8, 7, 6, 5]),
            (PixelFormat::R8G8B8A8, [3, 2, 1, 4, 7, 6, 5, 8]),
            (PixelFormat::R8G8B8X8, [3, 2, 1, 4, 7, 6, 5, 8]),
            (PixelFormat::X8B8G8R8, [4, 1, 2, 3, 8, 5, 6, 7]),
            (PixelFormat::A8B8G8R8, [4, 1, 2, 3, 8, 5, 6, 7]),
        ] {
            format.convert_to_rgba(&mut row);
            assert_eq!(row, [3, 2, 1, 4, 7, 6, 5, 8], "{format:?}");
        }
    }

    #[test]
    fn cursor_updates_signed_moves_unpremultiply_and_optional_response() {
        check_cursor(1); // B8G8R8A8
        check_cursor(2); // B8G8R8X8, as allocated by Linux for dumb buffers
    }

    fn check_cursor(format: u32) {
        let ram = Ram::new(8 << 20).unwrap();
        let mut gpu = setup_gpu(&ram, OFFERED);

        // Create a 2x1 cursor resource
        let mut create = cmd_hdr(CMD_RESOURCE_CREATE_2D, 0, 0);
        for v in [7u32, format, 2, 1] {
            create.extend_from_slice(&v.to_le_bytes());
        }
        send_cmd(&mut gpu, &ram, CONTROLQ, &create, HDR_LEN);
        // Premultiplied BGRA: (64, 0, 128, 128) and transparent (0, 0, 0, 0)
        ram.put(PIX_BUF, &[64, 0, 128, 128, 0, 0, 0, 0]).unwrap();
        let mut attach = cmd_hdr(CMD_RESOURCE_ATTACH_BACKING, 0, 0);
        attach.extend_from_slice(&7u32.to_le_bytes());
        attach.extend_from_slice(&1u32.to_le_bytes());
        attach.extend_from_slice(&PIX_BUF.to_le_bytes());
        attach.extend_from_slice(&8u32.to_le_bytes());
        attach.extend_from_slice(&0u32.to_le_bytes());
        send_cmd(&mut gpu, &ram, CONTROLQ, &attach, HDR_LEN);
        let mut xfer = cmd_hdr(CMD_TRANSFER_TO_HOST_2D, 0, 0);
        for v in [0u32, 0, 2, 1] {
            xfer.extend_from_slice(&v.to_le_bytes());
        }
        xfer.extend_from_slice(&0u64.to_le_bytes());
        xfer.extend_from_slice(&7u32.to_le_bytes());
        xfer.extend_from_slice(&0u32.to_le_bytes());
        send_cmd(&mut gpu, &ram, CONTROLQ, &xfer, HDR_LEN);

        // UPDATE_CURSOR with NO response buffer and negative coordinates
        let mut upd = cmd_hdr(CMD_UPDATE_CURSOR, 0, 0);
        for v in [0u32, (-5i32) as u32, (-3i32) as u32, 0, 7, 5, 3, 0] {
            upd.extend_from_slice(&v.to_le_bytes());
        }
        send_cmd(&mut gpu, &ram, CURSORQ, &upd, 0);
        let c = gpu.take_cursor().unwrap();
        assert!(c.visible);
        assert_eq!((c.x, c.y), (-5, -3));
        let shape = c.shape.unwrap();
        assert_eq!((shape.width, shape.height, shape.generation), (2, 1, 1));
        assert_eq!(&shape.rgba[..4], &[255, 0, 128, 128]); // un-premultiplied
        assert_eq!(&shape.rgba[4..8], &[0, 0, 0, 0]);

        // MOVE_CURSOR updates position without re-sending shape
        let mut mv = cmd_hdr(CMD_MOVE_CURSOR, 0, 0);
        for v in [0u32, 100, 200, 0, 0, 0, 0, 0] {
            mv.extend_from_slice(&v.to_le_bytes());
        }
        send_cmd(&mut gpu, &ram, CURSORQ, &mv, 0);
        let c = gpu.take_cursor().unwrap();
        assert!(c.visible && c.shape.is_none());
        assert_eq!((c.x, c.y), (100, 200));

        // Hide via resource_id = 0
        let mut hide = cmd_hdr(CMD_UPDATE_CURSOR, 0, 0);
        for v in [0u32, 100, 200, 0, 0, 0, 0, 0] {
            hide.extend_from_slice(&v.to_le_bytes());
        }
        send_cmd(&mut gpu, &ram, CURSORQ, &hide, 0);
        let c = gpu.take_cursor().unwrap();
        assert!(!c.visible && c.shape.is_none());
    }

    #[test]
    fn a_new_scale_reconnects_the_monitor() -> Result<()> {
        let ram = Ram::new(8 << 20)?;
        let sink = crate::ioapic::TestSink::new();
        // What the guest sees after an event: connected, width and week.
        let look = |gpu: &mut Gpu| {
            let event = gpu.io(&ram, DEVICE, 4, None, &sink) == VIRTIO_GPU_EVENT_DISPLAY;
            gpu.io(&ram, DEVICE + 4, 4, Some(1), &sink);
            gpu.io(&ram, ISR, 1, None, &sink);
            let info = cmd_hdr(CMD_GET_DISPLAY_INFO, 0, 0);
            let info = send_cmd(gpu, &ram, CONTROLQ, &info, DISPLAY_INFO_LEN);
            let mut edid = cmd_hdr(CMD_GET_EDID, 0, 0);
            edid.extend_from_slice(&[0; 8]);
            let edid = send_cmd(gpu, &ram, CONTROLQ, &edid, EDID_RESP_LEN);
            let connected = u32_at(&info, HDR_LEN + 16) == 1;
            event.then_some((connected, u32_at(&info, HDR_LEN + 8), edid[HDR_LEN + 24]))
        };
        let scanout = |gpu: &mut Gpu, resource: u32| {
            let mut req = cmd_hdr(CMD_SET_SCANOUT, 0, 0);
            for v in [0, 0, 2, 2, 0, resource] {
                req.extend_from_slice(&v.to_le_bytes());
            }
            let resp = send_cmd(gpu, &ram, CONTROLQ, &req, HDR_LEN);
            assert_eq!(u32_at(&resp, 0), RESP_OK_NODATA);
        };
        let later = |time: &mut Option<Instant>| *time = time.map(|t| t - UNPLUG_TIME);

        // Nobody has looked at the monitor yet, so it can just change.
        let mut gpu = setup_gpu(&ram, OFFERED);
        gpu.request_resize(1920, 1080, 120, &sink);
        assert_eq!(look(&mut gpu), Some((true, 1920, 6)));

        let mut create = cmd_hdr(CMD_RESOURCE_CREATE_2D, 0, 0);
        for v in [1u32, 2, 2, 2] {
            create.extend_from_slice(&v.to_le_bytes());
        }
        send_cmd(&mut gpu, &ram, CONTROLQ, &create, HDR_LEN);
        scanout(&mut gpu, 1);
        // Another size with the same scale does not disturb the guest.
        gpu.request_resize(2560, 1440, 120, &sink);
        assert_eq!(look(&mut gpu), Some((true, 2560, 6)));
        // One with another scale does.
        gpu.request_resize(1280, 720, 120, &sink);
        assert_eq!(look(&mut gpu), Some((false, 1280, 1)));
        // A mode change that was still under way does not count.
        scanout(&mut gpu, 0);
        gpu.poll(&sink);
        scanout(&mut gpu, 1);
        later(&mut gpu.state.blank);
        gpu.poll(&sink);
        assert_eq!(look(&mut gpu), None);
        scanout(&mut gpu, 0);
        later(&mut gpu.state.blank);
        gpu.poll(&sink);
        assert_eq!(look(&mut gpu), Some((true, 1280, 1)));
        gpu.poll(&sink);
        assert_eq!(look(&mut gpu), None);

        // The screen was already off, which says nothing. The time limit helps.
        gpu.request_resize(1920, 1080, 120, &sink);
        assert_eq!(look(&mut gpu), Some((false, 1920, 6)));
        gpu.poll(&sink);
        assert_eq!(look(&mut gpu), None);
        gpu.state.unplugged = Some(Instant::now());
        gpu.poll(&sink);
        assert_eq!(look(&mut gpu), Some((true, 1920, 6)));

        // A guest that was suspended without a monitor gets it back, on a host
        // with another DPI in this case.
        gpu.request_resize(1280, 720, 120, &sink);
        assert_eq!(look(&mut gpu), Some((false, 1280, 1)));
        gpu.request_resize(1920, 1080, 120, &sink);
        let blobs = gpu.blobs().into_iter().map(<[u8]>::to_vec).collect();
        let saved = crate::state::reload(gpu.save());
        let mut gpu = Gpu::new(Resolution::Hd, 144, true);
        gpu.restore(saved, blobs, &ram)?;
        gpu.poll(&sink);
        assert!(gpu.intx_asserted());
        assert_eq!(look(&mut gpu), Some((true, 1920, 8)));

        // Desktops that follow the monitor keep it.
        gpu.state.replug = false;
        gpu.request_resize(1280, 720, 144, &sink);
        assert_eq!(look(&mut gpu), Some((true, 1280, 1)));
        Ok(())
    }

    #[test]
    fn frames_name_the_part_that_changed() -> Result<()> {
        let ram = Ram::new(8 << 20)?;
        let mut gpu = setup_gpu(&ram, OFFERED);
        let send = |gpu: &mut Gpu, kind, values: &[u32]| {
            let mut req = cmd_hdr(kind, 0, 0);
            for v in values {
                req.extend_from_slice(&v.to_le_bytes());
            }
            u32_at(&send_cmd(gpu, &ram, CONTROLQ, &req, HDR_LEN), 0)
        };
        let part = |x, y, width, height| Rect {
            x,
            y,
            width,
            height,
        };
        let take = |gpu: &mut Gpu| {
            let frame = gpu.is_dirty().then(|| gpu.take_frame(&mut Vec::new()));
            assert!(!gpu.is_dirty() && !gpu.size_changed());
            frame.flatten()
        };
        // Two buffers for flips. The monitor shows the lower right quarter.
        for id in [1, 2] {
            send(&mut gpu, CMD_RESOURCE_CREATE_2D, &[id, 2, 200, 100]);
        }
        let quarter = |id| [100, 50, 100, 50, 0, id];
        send(&mut gpu, CMD_SET_SCANOUT, &quarter(1));
        assert_eq!(take(&mut gpu), Some((100, 50, Rect::full(100, 50))));
        assert_eq!(take(&mut gpu), None);

        // Only what the guest announces, and only where the monitor can see it.
        send(&mut gpu, CMD_RESOURCE_FLUSH, &[110, 60, 5, 4, 1, 0]);
        assert_eq!(take(&mut gpu), Some((100, 50, part(10, 10, 5, 4))));
        send(&mut gpu, CMD_RESOURCE_FLUSH, &[0, 0, 101, 100, 1, 0]);
        assert_eq!(take(&mut gpu), Some((100, 50, part(0, 0, 1, 50))));
        for unseen in [[0, 0, 100, 100, 1, 0], [110, 60, 0, 4, 1, 0]] {
            assert_eq!(send(&mut gpu, CMD_RESOURCE_FLUSH, &unseen), RESP_OK_NODATA);
            assert_eq!(take(&mut gpu), None);
        }
        // The other buffer is not on the monitor.
        send(&mut gpu, CMD_RESOURCE_FLUSH, &[0, 0, 200, 100, 2, 0]);
        assert_eq!(take(&mut gpu), None);

        // Several changes before the next frame count together.
        send(&mut gpu, CMD_RESOURCE_FLUSH, &[110, 60, 5, 4, 1, 0]);
        send(&mut gpu, CMD_RESOURCE_FLUSH, &[190, 55, 2, 2, 1, 0]);
        assert_eq!(take(&mut gpu), Some((100, 50, part(10, 5, 82, 9))));

        // The other buffer can differ anywhere, whatever is announced for it.
        send(&mut gpu, CMD_SET_SCANOUT, &quarter(2));
        send(&mut gpu, CMD_RESOURCE_FLUSH, &[110, 60, 5, 4, 2, 0]);
        assert_eq!(take(&mut gpu), Some((100, 50, Rect::full(100, 50))));
        send(&mut gpu, CMD_SET_SCANOUT, &[0, 0, 200, 100, 0, 2]);
        assert!(gpu.size_changed());
        assert_eq!(take(&mut gpu), Some((200, 100, Rect::full(200, 100))));

        // Unannounced changes at the time of a save are not lost either.
        send(&mut gpu, CMD_RESOURCE_FLUSH, &[1, 1, 1, 1, 2, 0]);
        let blobs = gpu.blobs().into_iter().map(<[u8]>::to_vec).collect();
        let mut new = Gpu::new(Resolution::Hd, 96, false);
        new.restore(crate::state::reload(gpu.save()), blobs, &ram)?;
        assert_eq!(take(&mut new), Some((200, 100, Rect::full(200, 100))));
        Ok(())
    }

    #[test]
    fn picture_and_cursor_survive_a_restore() -> Result<()> {
        let ram = Ram::new(8 << 20)?;
        let command = |kind, values: &[u32]| {
            let mut req = cmd_hdr(kind, 0, 0);
            for v in values {
                req.extend_from_slice(&v.to_le_bytes());
            }
            req
        };
        let mut gpu = setup_gpu(&ram, OFFERED);
        let pixels: [u8; 16] = std::array::from_fn(|i| i as u8 | 128);
        ram.put(PIX_BUF, &pixels)?;
        let address = PIX_BUF as u32;
        // Resource 1 is the screen (2x2), resource 7 the cursor (2x1).
        for req in [
            command(CMD_RESOURCE_CREATE_2D, &[1, 2, 2, 2]),
            command(CMD_RESOURCE_ATTACH_BACKING, &[1, 1, address, 0, 16, 0]),
            command(CMD_TRANSFER_TO_HOST_2D, &[0, 0, 2, 2, 0, 0, 1, 0]),
            command(CMD_SET_SCANOUT, &[0, 0, 2, 2, 0, 1]),
            command(CMD_RESOURCE_CREATE_2D, &[7, 1, 2, 1]),
            command(CMD_RESOURCE_ATTACH_BACKING, &[7, 1, address, 0, 8, 0]),
            command(CMD_TRANSFER_TO_HOST_2D, &[0, 0, 2, 1, 0, 0, 7, 0]),
        ] {
            let resp = send_cmd(&mut gpu, &ram, CONTROLQ, &req, HDR_LEN);
            assert_eq!(u32_at(&resp, 0), RESP_OK_NODATA);
        }
        let show = command(CMD_UPDATE_CURSOR, &[0, 5, 6, 0, 7, 1, 0, 0]);
        send_cmd(&mut gpu, &ram, CURSORQ, &show, 0);
        let mut before = Vec::new();
        let full = Rect::full(2, 2);
        assert_eq!(gpu.take_frame(&mut before), Some((2, 2, full)));
        let shape = gpu.take_cursor().unwrap().shape.unwrap();
        assert!(!gpu.is_dirty() && gpu.take_cursor().is_none());

        let blobs = |gpu: &Gpu| gpu.blobs().into_iter().map(<[u8]>::to_vec).collect();
        let restore = |saved: SavedGpu, blobs: Vec<Vec<u8>>| -> Result<Gpu> {
            let mut gpu = Gpu::new(Resolution::Hd, 96, false);
            gpu.restore(crate::state::reload(saved), blobs, &ram)?;
            Ok(gpu)
        };
        let mut new = restore(gpu.save(), blobs(&gpu))?;
        // The new console gets everything without help from the guest.
        assert!(new.activated() && new.is_dirty() && new.size_changed());
        let mut after = Vec::new();
        assert_eq!(new.take_frame(&mut after), Some((2, 2, full)));
        assert_eq!(after, before);
        let cursor = new.take_cursor().unwrap();
        assert_eq!((cursor.visible, cursor.x, cursor.y), (true, 5, 6));
        let copy = cursor.shape.unwrap();
        assert_eq!((copy.width, copy.height), (shape.width, shape.height));
        assert_eq!((copy.rgba, copy.generation), (shape.rgba, shape.generation));

        // The guest draws on without attaching its memory again.
        ram.put(PIX_BUF, &[9; 16])?;
        for req in [
            command(CMD_TRANSFER_TO_HOST_2D, &[0, 0, 2, 2, 0, 0, 1, 0]),
            command(CMD_RESOURCE_FLUSH, &[0, 0, 2, 2, 1, 0]),
        ] {
            let resp = send_cmd(&mut new, &ram, CONTROLQ, &req, HDR_LEN);
            assert_eq!(u32_at(&resp, 0), RESP_OK_NODATA);
        }
        assert_eq!(new.take_frame(&mut after), Some((2, 2, full)));
        assert_eq!(after[..4], [9, 9, 9, 255]);

        // Pixels that do not match the resources are refused.
        assert!(restore(gpu.save(), Vec::new()).is_err());
        let mut short: Vec<Vec<u8>> = blobs(&gpu);
        short[0].pop();
        assert!(restore(gpu.save(), short).is_err());
        Ok(())
    }
}
