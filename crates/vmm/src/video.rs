//! A plain display like QEMU's `bochs-display`: a linear framebuffer in video
//! memory and a few registers. UEFI firmware and Linux both have drivers for
//! it. VMs with UEFI firmware use it instead of the virtio display if their
//! adapter is the framebuffer. All other VMs have a framebuffer that never
//! moves, which BlueVM describes to the kernel itself.
use crate::{gpu::build_edid, machine::Ram, pci::extract, vga::Vga};
use bluevm_core::Resolution;
use serde::{Deserialize, Serialize};

/// Size of the video memory. It is enough for the largest resolution.
pub const VRAM: usize = 16 << 20;
/// Size of the second window, which has the EDID and the registers.
const WINDOW: u32 = 4096;
const REGISTERS: usize = 0x500;
/// QEMU's own registers with 32 bits each: their size, and the byte order of
/// the pixels.
const EXTENSION: u64 = 0x600;
const BYTE_ORDER: u64 = EXTENSION + 4;
const LITTLE_ENDIAN: u32 = 0x1e1e_1e1e;
const BIG_ENDIAN: u32 = 0xbebe_bebe;

// Registers with 16 bits each.
const ID: usize = 0;
const WIDTH: usize = 1;
const HEIGHT: usize = 2;
const DEPTH: usize = 3;
const ENABLE: usize = 4;
#[allow(dead_code)]
const BANK: usize = 5;
const VIRTUAL_WIDTH: usize = 6;
const VIRTUAL_HEIGHT: usize = 7;
const X_OFFSET: usize = 8;
const Y_OFFSET: usize = 9;
/// Read-only, in units of 64 KiB.
const MEMORY: usize = 10;

const ENABLED: u16 = 0x01;
const GETCAPS: u16 = 0x02;
const ID_MIN: u16 = 0xb0c0;
const ID_MAX: u16 = 0xb0c5;
const MAX_XRES: u16 = 16000;
const MAX_YRES: u16 = 12000;
const MAX_BPP: u16 = 32;

/// Build an EDID 1.4 block capped at `resolution` so VESA drivers (such as
/// GhostBSD's `xf86-video-vesa`, which selects the largest permitted mode rather
/// than DTD #1) pick the configured resolution.
fn fixed_edid(resolution: Resolution) -> [u8; 128] {
    let (width, height) = resolution.dimensions();
    let mut edid = build_edid(width as u32, height as u32, 96);
    edid[35] = 0x01; // 800x600@60
    edid[36] = if height >= 768 { 0x08 } else { 0x00 }; // 1024x768@60
    edid[37] = 0x00;

    const STD: [(usize, usize, u8, u8); 8] = [
        (1280, 720, 129, 0xc0),
        (1600, 900, 169, 0xc0),
        (1920, 1080, 209, 0xc0),
        (1280, 800, 129, 0x00),
        (1440, 900, 149, 0x00),
        (1680, 1050, 179, 0x00),
        (1280, 1024, 129, 0x80),
        (1600, 1200, 169, 0x40),
    ];
    let mut slot = 0;
    for (sw, sh, w_byte, f_byte) in STD {
        if sw <= width && sh <= height {
            edid[38 + slot * 2] = w_byte;
            edid[38 + slot * 2 + 1] = f_byte;
            slot += 1;
        }
    }
    while slot < 8 {
        edid[38 + slot * 2] = 0x01;
        edid[38 + slot * 2 + 1] = 0x01;
        slot += 1;
    }

    let (max_khz, max_pclk_10mhz) = match resolution {
        Resolution::Hd => (47, 7),
        Resolution::HdPlus => (58, 13),
        Resolution::FullHd => (70, 18),
    };
    edid[80] = max_khz;
    edid[81] = max_pclk_10mhz;

    let sum = edid[..127].iter().fold(0u8, |a, &b| a.wrapping_add(b));
    edid[127] = sum.wrapping_neg();
    edid
}

/// Where the picture is in the video memory.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Picture {
    pub width: usize,
    pub height: usize,
    pub offset: usize,
    pub stride: usize,
    /// Bits per pixel (`16`, `24`, or `32`).
    pub depth: u8,
    /// Whether blue is the last byte of each pixel and not the first.
    pub big_endian: bool,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Video {
    #[serde(with = "crate::state::array")]
    config: [u8; 256],
    registers: [u16; 11],
    /// Linux offers both byte orders to the desktop, and KDE uses this one.
    big_endian: bool,
    edid: Vec<u8>,
    /// Where the video memory was when the guest last switched it on.
    #[serde(default)]
    place: Option<u64>,
    /// Legacy VGA registers and text renderer, present on BIOS VMs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    vga: Option<Vga>,
    /// Selected Bochs DISPI register via port `0x01ce`.
    #[serde(default)]
    dispi_index: u16,
}

impl Video {
    pub fn new(resolution: Resolution) -> Self {
        let mut config = [0; 256];
        config[..4].copy_from_slice(&0x1111_1234u32.to_le_bytes());
        config[8] = 2; // revision
        config[10] = 0x80; // a display, but not VGA
        config[11] = 3;
        config[16] = 8; // memory that can be read ahead
        config[44..48].copy_from_slice(&0x1100_1af4u32.to_le_bytes());
        let mut registers = [0; 11];
        registers[ID] = 0xb0c5;
        registers[MEMORY] = (VRAM / 65536) as u16;
        Self {
            config,
            registers,
            big_endian: false,
            edid: fixed_edid(resolution).to_vec(),
            place: None,
            vga: None,
            dispi_index: 0,
        }
    }

    /// Standard VGA + Bochs VBE adapter for legacy BIOS VMs.
    pub fn new_vga(resolution: Resolution) -> Self {
        let mut video = Self::new(resolution);
        video.config[10] = 0x00; // PCI_CLASS_DISPLAY_VGA
        video.vga = Some(Vga::new());
        video
    }

    pub fn config(&mut self, offset: usize, width: u8, write: Option<u32>) -> u32 {
        if let Some(value) = write {
            let cmd_mask = if self.vga.is_some() { 0b111 } else { 0b110 };
            let bytes = value.to_le_bytes();
            for (at, byte) in (offset..offset + usize::from(width)).zip(bytes) {
                // The addresses are multiples of the size of each window.
                let mask = match at {
                    4 => cmd_mask,
                    19 | 26 | 27 | 60 => 0xff,
                    25 => 0xf0,
                    _ => 0,
                };
                self.config[at] = self.config[at] & !mask | byte & mask;
            }
            self.place = self.window(16).or(self.place);
        }
        extract(&self.config, offset, width)
    }

    fn read_dispi(&self, index: usize) -> u16 {
        if self.registers[ENABLE] & GETCAPS != 0 {
            match index {
                WIDTH => return MAX_XRES,
                HEIGHT => return MAX_YRES,
                DEPTH => return MAX_BPP,
                _ => (),
            }
        }
        self.registers.get(index).copied().unwrap_or(0)
    }

    fn write_dispi(&mut self, index: usize, value: u16) {
        match index {
            ID => {
                if (ID_MIN..=ID_MAX).contains(&value) {
                    self.registers[ID] = value;
                }
            }
            ENABLE => {
                let was_enabled = self.registers[ENABLE] & ENABLED != 0;
                self.registers[ENABLE] = value;
                if !was_enabled && value & ENABLED != 0 {
                    self.registers[VIRTUAL_WIDTH] = self.registers[WIDTH];
                    let bpp = usize::from(self.registers[DEPTH].max(8) / 8).max(1);
                    let line = usize::from(self.registers[WIDTH]) * bpp;
                    self.registers[VIRTUAL_HEIGHT] =
                        VRAM.checked_div(line).map_or(self.registers[HEIGHT], |h| {
                            h.min(usize::from(u16::MAX)) as u16
                        });
                    self.registers[X_OFFSET] = 0;
                    self.registers[Y_OFFSET] = 0;
                }
            }
            1..MEMORY => self.registers[index] = value,
            _ => (),
        }
    }

    /// Handle Bochs DISPI (`0x01ce`/`0x01cf`) and legacy VGA I/O ports.
    pub fn io(&mut self, port: u16, width: u8, write: Option<u32>) -> Option<u32> {
        match port {
            0x01ce => {
                if let Some(v) = write {
                    self.dispi_index = v as u16;
                }
                Some(u32::from(self.dispi_index))
            }
            0x01cf => {
                let index = usize::from(self.dispi_index);
                if let Some(v) = write {
                    self.write_dispi(index, v as u16);
                }
                Some(u32::from(self.read_dispi(index)))
            }
            _ => self.vga.as_mut()?.io(port, width, write),
        }
    }

    /// Render the VGA text buffer or planar graphics mode when VBE is disabled.
    pub fn render_vga(&self, ram: &Ram, frame: &mut Vec<u8>) -> Option<(u32, u32)> {
        if self.registers[ENABLE] & ENABLED != 0 {
            return None;
        }
        let vga = self.vga.as_ref()?;
        if vga.is_text_mode() {
            Some(vga.render_text(ram, frame))
        } else if vga.is_planar_mode() {
            Some(vga.render_planar(frame))
        } else {
            None
        }
    }

    fn window(&self, offset: usize) -> Option<u64> {
        let base = extract(&self.config, offset, 4) & !0xf;
        (self.config[4] & 2 != 0 && base != 0).then_some(base.into())
    }

    /// Where the guest sees the video memory. It stays there while the guest
    /// has switched it off. Windows does that for a moment when it looks at its
    /// devices, and draws on another vCPU at the same time. A PC ignores what
    /// arrives then, but here it would stop the VM: the instructions that copy
    /// pictures are not among those that `mmio.rs` knows.
    pub fn address(&self) -> Option<u64> {
        self.window(16).or(self.place)
    }

    pub fn mmio(&mut self, gpa: u64, data: &mut [u8], write: bool) -> bool {
        if let Some(vga) = &mut self.vga
            && vga.mmio(gpa, data, write)
        {
            return true;
        }
        let Some(at) = self
            .window(24)
            .and_then(|base| gpa.checked_sub(base))
            .filter(|at| at + data.len() as u64 <= WINDOW.into())
        else {
            return false;
        };
        if let (BYTE_ORDER, true, &mut [a, b, c, d]) = (at, write, &mut *data) {
            match u32::from_le_bytes([a, b, c, d]) {
                LITTLE_ENDIAN => self.big_endian = false,
                BIG_ENDIAN => self.big_endian = true,
                _ => (),
            }
            return true;
        }
        if let (EXTENSION | BYTE_ORDER, false, 4) = (at, write, data.len()) {
            let value = match (at, self.big_endian) {
                (EXTENSION, _) => 8,
                (_, false) => LITTLE_ENDIAN,
                (_, true) => BIG_ENDIAN,
            };
            data.copy_from_slice(&value.to_le_bytes());
            return true;
        }
        let at = at as usize;
        let index = at.wrapping_sub(REGISTERS) / 2;
        if write {
            if let (&mut [low, high], 0..MEMORY, 0) = (data, index, at % 2) {
                self.write_dispi(index, u16::from_le_bytes([low, high]));
            }
            return true;
        }
        for (at, byte) in (at..).zip(data) {
            *byte = match at.checked_sub(REGISTERS) {
                None => self.edid.get(at).copied().unwrap_or(0),
                Some(at) => {
                    let index = at / 2;
                    if index < self.registers.len() {
                        self.read_dispi(index).to_le_bytes()[at % 2]
                    } else {
                        0
                    }
                }
            };
        }
        true
    }

    /// The picture, unless the guest has switched it off or asks for one that
    /// the video memory cannot hold.
    pub fn picture(&self) -> Option<Picture> {
        let [width, height, x, y, line] = [WIDTH, HEIGHT, X_OFFSET, Y_OFFSET, VIRTUAL_WIDTH]
            .map(|i| usize::from(self.registers[i]));
        let depth = self.registers[DEPTH];
        let bpp = usize::from(depth / 8);
        if !matches!(depth, 16 | 24 | 32) {
            return None;
        }
        let stride = bpp * width.max(line);
        let picture = Picture {
            width,
            height,
            offset: y * stride + bpp * x,
            stride,
            depth: depth as u8,
            big_endian: self.big_endian,
        };
        (self.registers[ENABLE] & 1 != 0 && width >= 64 && height >= 64 && picture.end() <= VRAM)
            .then_some(picture)
    }
}

impl Picture {
    pub fn end(&self) -> usize {
        self.offset + self.stride * (self.height - 1) + usize::from(self.depth / 8) * self.width
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const REGS: u64 = 0xc100_0000;

    fn set(video: &mut Video, index: usize, value: u16) {
        let at = REGS + (REGISTERS + 2 * index) as u64;
        assert!(video.mmio(at, &mut value.to_le_bytes(), true));
    }
    fn get(video: &mut Video, index: usize) -> u16 {
        let mut value = [0; 2];
        assert!(video.mmio(REGS + (REGISTERS + 2 * index) as u64, &mut value, false));
        u16::from_le_bytes(value)
    }
    fn ready() -> Video {
        let mut video = Video::new(Resolution::HdPlus);
        video.config(16, 4, Some(0xc000_0000));
        video.config(24, 4, Some(REGS as u32));
        video.config(4, 2, Some(7));
        video
    }

    #[test]
    fn addresses_have_the_size_of_the_windows() {
        let mut video = Video::new(Resolution::Hd);
        assert_eq!(video.config(16, 4, Some(u32::MAX)), 0xff00_0008);
        assert_eq!(video.config(20, 4, Some(u32::MAX)), 0);
        assert_eq!(video.config(24, 4, Some(u32::MAX)), 0xffff_f000);
        assert_eq!(video.address(), None);
        assert_eq!(video.config(4, 2, Some(7)), 6);
        assert_eq!(video.address(), Some(0xff00_0000));
        assert_eq!(video.config(0, 4, Some(0)), 0x1111_1234);
        assert_eq!(video.config(18, 2, Some(0xc0ff)), 0xc000);
        assert_eq!(video.address(), Some(0xc000_0000));
    }

    #[test]
    fn the_memory_stays_while_it_is_off() {
        const BASE: Option<u64> = Some(0xc000_0000);
        let mut video = ready();
        assert_eq!(video.address(), BASE);
        // This is how Windows asks for the size of a window.
        video.config(4, 2, Some(4));
        assert_eq!(video.address(), BASE);
        assert!(!video.mmio(REGS, &mut [0], false));
        assert_eq!(video.config(16, 4, Some(u32::MAX)), 0xff00_0008);
        assert_eq!(video.address(), BASE);
        let saved = serde_json::to_vec(&video).unwrap();
        let mut resumed: Video = serde_json::from_slice(&saved).unwrap();
        assert_eq!(resumed.address(), BASE);
        // It moves once it is on again.
        resumed.config(16, 4, Some(0xc200_0000));
        assert_eq!(resumed.address(), BASE);
        resumed.config(4, 2, Some(7));
        assert_eq!(resumed.address(), Some(0xc200_0000));
    }

    #[test]
    fn describes_the_chosen_resolution() {
        let mut video = ready();
        let mut edid = [0; 128];
        assert!(video.mmio(REGS, &mut edid, false));
        assert_eq!(edid[..], video.edid[..]);
        let size = |low: usize| u16::from(edid[low]) | u16::from(edid[low + 2] & 0xf0) << 4;
        assert_eq!((size(56), size(59)), (1600, 900));
        // No extension follows, and no registers of a VGA adapter.
        for at in [128, 0x400, 0x516, 0x5fc, 0x608, 0xffc] {
            let mut data = [1; 4];
            assert!(video.mmio(REGS + at, &mut data, false));
            assert_eq!(data, [0; 4]);
        }
        assert!(!video.mmio(REGS + 0xffe, &mut [0; 4], false));
        assert!(!video.mmio(REGS - 1, &mut [0], false));
        assert_eq!(get(&mut video, ID) & 0xfff0, 0xb0c0);
        set(&mut video, MEMORY, 1);
        assert_eq!(usize::from(get(&mut video, MEMORY)) << 16, VRAM);
    }

    #[test]
    fn shows_only_what_the_video_memory_holds() {
        let mut video = ready();
        assert_eq!(video.picture(), None);
        for (index, value) in [(WIDTH, 800), (HEIGHT, 600), (DEPTH, 32), (ENABLE, 0x41)] {
            set(&mut video, index, value);
        }
        let mut wanted = Picture {
            width: 800,
            height: 600,
            offset: 0,
            stride: 3200,
            depth: 32,
            big_endian: false,
        };
        assert_eq!(video.picture(), Some(wanted));
        set(&mut video, VIRTUAL_WIDTH, 1024);
        set(&mut video, Y_OFFSET, 600);
        set(&mut video, X_OFFSET, 8);
        (wanted.stride, wanted.offset) = (4096, 600 * 4096 + 32);
        assert_eq!(video.picture(), Some(wanted));
        for depth in [16u16, 24] {
            set(&mut video, DEPTH, depth);
            let bpp = usize::from(depth / 8);
            assert_eq!(
                video.picture().map(|p| (p.depth, p.stride, p.offset)),
                Some((depth as u8, 1024 * bpp, (600 * 1024 + 8) * bpp))
            );
        }
        set(&mut video, DEPTH, 32);
        // Linux only changes the byte order if it finds the two registers.
        let mut word = |at: u64, value: Option<u32>| {
            let mut data = value.unwrap_or(0).to_le_bytes();
            assert!(video.mmio(REGS + at, &mut data, value.is_some()));
            (
                u32::from_le_bytes(data),
                video.picture().unwrap().big_endian,
            )
        };
        assert_eq!(word(0x600, None), (8, false));
        assert_eq!(word(0x604, None), (0x1e1e_1e1e, false));
        assert!(word(0x604, Some(0xbebe_bebe)).1);
        assert_eq!(word(0x604, None), (0xbebe_bebe, true));
        assert!(word(0x604, Some(7)).1);
        assert!(!word(0x604, Some(0x1e1e_1e1e)).1);
        // The largest values must neither overflow nor leave the memory.
        for (index, limit) in [(WIDTH, 1024), (HEIGHT, 3496), (Y_OFFSET, 3496)] {
            let before = get(&mut video, index);
            set(&mut video, index, u16::MAX);
            assert_eq!(video.picture(), None);
            set(&mut video, index, limit);
            assert!(video.picture().is_some_and(|p| p.end() <= VRAM), "{index}");
            set(&mut video, index, before);
        }
        for (index, value) in [(DEPTH, 8), (WIDTH, 0), (HEIGHT, 0), (ENABLE, 0)] {
            let before = get(&mut video, index);
            set(&mut video, index, value);
            assert_eq!(video.picture(), None);
            set(&mut video, index, before);
        }
    }

    #[test]
    fn dispi_ports_and_vga_text_mode() {
        let mut video = Video::new_vga(Resolution::Hd);
        assert_eq!(video.config(10, 1, None), 0x00); // VGA class
        assert_eq!(video.config(4, 2, Some(7)), 7); // allows I/O bit
        let write_reg = |v: &mut Video, reg: usize, val: u16| {
            v.io(0x01ce, 2, Some(reg as u32));
            v.io(0x01cf, 2, Some(u32::from(val)));
        };
        let read_reg = |v: &mut Video, reg: usize| {
            v.io(0x01ce, 2, Some(reg as u32));
            v.io(0x01cf, 2, None).unwrap() as u16
        };
        // SeaVGABIOS probes DISPI by writing VBE_DISPI_ID0 and reading it back.
        assert_eq!(read_reg(&mut video, ID), 0xb0c5);
        write_reg(&mut video, ID, 0xb0c0);
        assert_eq!(read_reg(&mut video, ID), 0xb0c0);
        write_reg(&mut video, ID, 0x1234);
        assert_eq!(read_reg(&mut video, ID), 0xb0c0);
        write_reg(&mut video, ID, 0xb0c5);
        assert_eq!(read_reg(&mut video, ID), 0xb0c5);
        assert_eq!(read_reg(&mut video, MEMORY), (VRAM / 65536) as u16);

        // VBE_DISPI_GETCAPS exposes max capabilities without overwriting active mode values.
        write_reg(&mut video, WIDTH, 800);
        write_reg(&mut video, HEIGHT, 600);
        write_reg(&mut video, DEPTH, 16);
        write_reg(&mut video, ENABLE, GETCAPS);
        assert_eq!(read_reg(&mut video, WIDTH), MAX_XRES);
        assert_eq!(read_reg(&mut video, HEIGHT), MAX_YRES);
        assert_eq!(read_reg(&mut video, DEPTH), MAX_BPP);
        write_reg(&mut video, ENABLE, 0);
        assert_eq!(read_reg(&mut video, WIDTH), 800);
        assert_eq!(read_reg(&mut video, HEIGHT), 600);
        assert_eq!(read_reg(&mut video, DEPTH), 16);

        let ram = Ram::new(8 << 20).unwrap();
        let mut frame = Vec::new();
        assert_eq!(video.render_vga(&ram, &mut frame), Some((640, 400)));
        // Planar VGA graphics mode (mode 0x12) renders planar framebuffer.
        video.io(0x3da, 1, None);
        video.io(0x3c0, 1, Some(0x10));
        video.io(0x3c0, 1, Some(0x01));
        video.io(0x3ce, 2, Some(0x0005));
        assert_eq!(
            video.render_vga(&ram, &mut frame).map(|(w, _)| w),
            Some(640)
        );
        // Chain-4 mode (mode 0x13) is not rendered by the planar renderer.
        video.io(0x3c4, 2, Some(0x0a04));
        assert_eq!(video.render_vga(&ram, &mut frame), None);
        // Back to text mode.
        video.io(0x3c4, 2, Some(0x0204));
        video.io(0x3da, 1, None);
        video.io(0x3c0, 1, Some(0x10));
        video.io(0x3c0, 1, Some(0x0c));
        assert_eq!(video.render_vga(&ram, &mut frame), Some((640, 400)));

        // Enabling VBE initializes virtual width/height and resets pan offsets.
        write_reg(&mut video, X_OFFSET, 10);
        write_reg(&mut video, Y_OFFSET, 20);
        write_reg(&mut video, ENABLE, 0x41);
        assert_eq!(read_reg(&mut video, VIRTUAL_WIDTH), 800);
        assert_eq!(
            read_reg(&mut video, VIRTUAL_HEIGHT),
            (VRAM / (800 * 2)) as u16
        );
        assert_eq!(read_reg(&mut video, X_OFFSET), 0);
        assert_eq!(read_reg(&mut video, Y_OFFSET), 0);
        assert!(video.picture().is_some_and(|p| p.depth == 16));
        assert_eq!(video.render_vga(&ram, &mut frame), None);
    }

    #[test]
    fn fixed_edid_caps_modes_and_range_limits() {
        for (res, max_khz, max_pclk) in [
            (Resolution::Hd, 47u8, 7u8),
            (Resolution::HdPlus, 58, 13),
            (Resolution::FullHd, 70, 18),
        ] {
            let (width, height) = res.dimensions();
            let edid = fixed_edid(res);
            assert_eq!(edid.iter().fold(0u8, |a, &b| a.wrapping_add(b)), 0);
            let dtd_w = usize::from(edid[56]) | (usize::from(edid[58] & 0xf0) << 4);
            let dtd_h = usize::from(edid[59]) | (usize::from(edid[61] & 0xf0) << 4);
            assert_eq!((dtd_w, dtd_h), (width, height));
            assert_eq!(edid[35], 0x01);
            assert_eq!(edid[36] & 0x08 != 0, height >= 768);
            assert_eq!(edid[80], max_khz);
            assert_eq!(edid[81], max_pclk);
            let mut found = false;
            for entry in edid[38..54].as_chunks::<2>().0 {
                if *entry == [0x01, 0x01] {
                    continue;
                }
                let sw = (usize::from(entry[0]) + 31) * 8;
                let sh = match entry[1] >> 6 {
                    0 => sw * 10 / 16,
                    1 => sw * 3 / 4,
                    2 => sw * 4 / 5,
                    _ => sw * 9 / 16,
                };
                assert!(sw <= width && sh <= height, "{sw}x{sh} exceeds {width}x{height}");
                found |= (sw, sh) == (width, height);
            }
            assert!(found, "{width}x{height} missing from standard timings");
        }
    }
}
