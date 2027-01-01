//! Minimal VGA register state and 80×25 / 80×50 text-mode renderer reading
//! the guest's text buffer at `0xB8000` using SeaVGABIOS's CP437 8×16 font.
use crate::machine::Ram;
use serde::{Deserialize, Serialize};

const TEXT_BASE: u64 = 0xb8000;
const TEXT_LEN: usize = 32 << 10;
const COLS: usize = 80;
const WIDTH: usize = COLS * 8;
const HEIGHT: usize = 400;
const FONT8X16: &[u8; 4096] = include_bytes!("../firmware/vgafont16.bin");

/// IBM VGA default attribute palette mapping (text attributes 0..15 to DAC indices).
const DEFAULT_ATTR: [u8; 16] = [0, 1, 2, 3, 4, 5, 20, 7, 56, 57, 58, 59, 60, 61, 62, 63];

fn default_palette() -> Vec<u8> {
    let mut pal = vec![0u8; 768];
    for i in 0..64usize {
        let r = ((i >> 2) & 1) as u8 * 42 + ((i >> 5) & 1) as u8 * 21;
        let g = ((i >> 1) & 1) as u8 * 42 + ((i >> 4) & 1) as u8 * 21;
        let b = (i & 1) as u8 * 42 + ((i >> 3) & 1) as u8 * 21;
        pal[i * 3] = r;
        pal[i * 3 + 1] = g;
        pal[i * 3 + 2] = b;
    }
    pal
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Vga {
    misc_output: u8,
    attr_flip_flop: bool,
    attr_index: u8,
    #[serde(with = "crate::state::array")]
    attr_regs: [u8; 21],
    seq_index: u8,
    seq_regs: [u8; 5],
    gc_index: u8,
    gc_regs: [u8; 9],
    crtc_index: u8,
    #[serde(with = "crate::state::array")]
    crtc_regs: [u8; 25],
    dac_read_idx: u8,
    dac_write_idx: u8,
    dac_sub_idx: u8,
    dac_palette: Vec<u8>,
    status_toggle: u8,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    planes: Vec<u8>,
    #[serde(default)]
    latches: [u8; 4],
}

impl Default for Vga {
    fn default() -> Self {
        Self::new()
    }
}

impl Vga {
    pub fn new() -> Self {
        let mut attr_regs = [0u8; 21];
        attr_regs[..16].copy_from_slice(&DEFAULT_ATTR);
        attr_regs[0x10] = 0x0c; // text mode, blink enabled, line graphics
        let mut crtc_regs = [0u8; 25];
        crtc_regs[0x01] = (COLS - 1) as u8;
        crtc_regs[0x09] = 15; // 16 scanlines per char (80x25)
        crtc_regs[0x0a] = 14; // underline cursor start
        crtc_regs[0x0b] = 15; // underline cursor end
        Self {
            misc_output: 0x01, // color CRTC at 0x3d4/0x3d5
            attr_flip_flop: false,
            attr_index: 0,
            attr_regs,
            seq_index: 0,
            seq_regs: [0x03, 0x00, 0x03, 0x00, 0x02],
            gc_index: 0,
            gc_regs: [0x00, 0x00, 0x00, 0x00, 0x00, 0x10, 0x0e, 0x00, 0xff],
            crtc_index: 0,
            crtc_regs,
            dac_read_idx: 0,
            dac_write_idx: 0,
            dac_sub_idx: 0,
            dac_palette: default_palette(),
            status_toggle: 0,
            planes: Vec::new(),
            latches: [0; 4],
        }
    }

    pub fn is_text_mode(&self) -> bool {
        (self.attr_regs[0x10] & 0x01) == 0
    }

    pub fn is_planar_mode(&self) -> bool {
        !self.is_text_mode() && (self.gc_regs[5] & 0x40) == 0 && (self.seq_regs[4] & 0x08) == 0
    }

    pub fn mmio(&mut self, gpa: u64, data: &mut [u8], write: bool) -> bool {
        const PLANAR_BASE: u64 = 0xa_0000;
        const PLANAR_END: u64 = 0xb_0000;
        const PLANE_SIZE: usize = 65536;
        if !(PLANAR_BASE..PLANAR_END).contains(&gpa) || gpa + data.len() as u64 > PLANAR_END {
            return false;
        }
        let apply_alu = |src: u8, latch: u8, alu: u8| match alu {
            0 => src,
            1 => src & latch,
            2 => src | latch,
            _ => src ^ latch,
        };
        if write && self.planes.len() < 4 * PLANE_SIZE {
            self.planes.resize(4 * PLANE_SIZE, 0);
        }
        for (i, byte) in data.iter_mut().enumerate() {
            let addr = (gpa - PLANAR_BASE) as usize + i;
            if !write {
                for p in 0..4 {
                    self.latches[p] = self.planes.get(p * PLANE_SIZE + addr).copied().unwrap_or(0);
                }
                *byte = if self.gc_regs[5] & 0x08 == 0 {
                    self.latches[usize::from(self.gc_regs[4] & 3)]
                } else {
                    let compare = self.gc_regs[2];
                    let dont_care = self.gc_regs[7];
                    let mut out = 0u8;
                    for b in 0..8u8 {
                        let matched = (0..4usize).all(|p| {
                            (dont_care >> p) & 1 == 0
                                || ((self.latches[p] >> b) & 1) == ((compare >> p) & 1)
                        });
                        if matched {
                            out |= 1 << b;
                        }
                    }
                    out
                };
            } else {
                let v = *byte;
                let write_mode = self.gc_regs[5] & 3;
                let plane_mask = self.seq_regs[2] & 0x0f;
                let bit_mask = self.gc_regs[8];
                let set_reset = self.gc_regs[0];
                let enable_sr = self.gc_regs[1];
                let rotate = u32::from(self.gc_regs[3] & 7);
                let alu = (self.gc_regs[3] >> 3) & 3;
                for p in 0..4usize {
                    if (plane_mask >> p) & 1 == 0 {
                        continue;
                    }
                    let latch = self.latches[p];
                    let sr_byte = if (set_reset >> p) & 1 != 0 {
                        0xff
                    } else {
                        0x00
                    };
                    let new_val = match write_mode {
                        0 => {
                            let src = if (enable_sr >> p) & 1 != 0 {
                                sr_byte
                            } else {
                                v.rotate_right(rotate)
                            };
                            let res = apply_alu(src, latch, alu);
                            (res & bit_mask) | (latch & !bit_mask)
                        }
                        1 => latch,
                        2 => {
                            let src = if (v >> p) & 1 != 0 { 0xff } else { 0x00 };
                            let res = apply_alu(src, latch, alu);
                            (res & bit_mask) | (latch & !bit_mask)
                        }
                        _ => {
                            let mask = v.rotate_right(rotate) & bit_mask;
                            let res = apply_alu(sr_byte, latch, alu);
                            (res & mask) | (latch & !mask)
                        }
                    };
                    self.planes[p * PLANE_SIZE + addr] = new_val;
                }
            }
        }
        true
    }

    pub fn render_planar(&self, frame: &mut Vec<u8>) -> (u32, u32) {
        const PLANE_SIZE: usize = 65536;
        let width = ((usize::from(self.crtc_regs[0x01]) + 1) * 8).clamp(320, 800);
        let vde = usize::from(self.crtc_regs[0x12])
            | (usize::from((self.crtc_regs[0x07] >> 1) & 1) << 8)
            | (usize::from((self.crtc_regs[0x07] >> 6) & 1) << 9);
        let height = (vde + 1).clamp(200, 600);
        let stride = match usize::from(self.crtc_regs[0x13]) * 2 {
            0 => width / 8,
            s => s,
        };
        let start_addr = usize::from(u16::from_be_bytes([
            self.crtc_regs[0x0c],
            self.crtc_regs[0x0d],
        ]));
        frame.resize(width * height * 4, 0);
        if self.planes.len() < 4 * PLANE_SIZE {
            let bg = self.rgb(0);
            for px in frame.as_chunks_mut::<4>().0 {
                *px = bg;
            }
            return (width as u32, height as u32);
        }
        for y in 0..height {
            for x_byte in 0..(width / 8) {
                let addr = (start_addr + y * stride + x_byte) & 0xffff;
                let p0 = self.planes[addr];
                let p1 = self.planes[PLANE_SIZE + addr];
                let p2 = self.planes[2 * PLANE_SIZE + addr];
                let p3 = self.planes[3 * PLANE_SIZE + addr];
                let row_off = (y * width + x_byte * 8) * 4;
                for bit in 0..8usize {
                    let shift = 7 - bit;
                    let color = ((p0 >> shift) & 1)
                        | (((p1 >> shift) & 1) << 1)
                        | (((p2 >> shift) & 1) << 2)
                        | (((p3 >> shift) & 1) << 3);
                    frame[row_off + bit * 4..row_off + bit * 4 + 4]
                        .copy_from_slice(&self.rgb(color));
                }
            }
        }
        (width as u32, height as u32)
    }

    pub fn contains(port: u16) -> bool {
        matches!(
            port,
            0x3b4 | 0x3b5 | 0x3ba | 0x3c0..=0x3c2 | 0x3c4..=0x3c9 | 0x3cc | 0x3ce | 0x3cf | 0x3d4 | 0x3d5 | 0x3da
        )
    }

    pub fn io(&mut self, port: u16, width: u8, write: Option<u32>) -> Option<u32> {
        if !Self::contains(port) {
            return None;
        }
        if let Some(value) = write {
            // SeaVGABIOS and Linux vgacon frequently issue 16-bit index+data writes.
            if width == 2 && matches!(port, 0x3b4 | 0x3c4 | 0x3ce | 0x3d4) {
                self.write_byte(port, value as u8);
                self.write_byte(port + 1, (value >> 8) as u8);
                return Some(0);
            }
            let bytes = value.to_le_bytes();
            for (i, &b) in bytes.iter().take(usize::from(width)).enumerate() {
                self.write_byte(port + i as u16, b);
            }
            return Some(0);
        }
        let mut out = 0u32;
        for i in 0..usize::from(width) {
            out |= u32::from(self.read_byte(port + i as u16)) << (8 * i);
        }
        Some(out)
    }

    fn write_byte(&mut self, port: u16, v: u8) {
        match port {
            0x3c0 => {
                if !self.attr_flip_flop {
                    self.attr_index = v & 0x1f;
                } else if let Some(reg) = self.attr_regs.get_mut(usize::from(self.attr_index)) {
                    *reg = v;
                }
                self.attr_flip_flop = !self.attr_flip_flop;
            }
            0x3c2 => self.misc_output = v,
            0x3c4 => self.seq_index = v & 0x07,
            0x3c5 => {
                if let Some(reg) = self.seq_regs.get_mut(usize::from(self.seq_index)) {
                    *reg = v;
                }
            }
            0x3c7 => {
                self.dac_read_idx = v;
                self.dac_sub_idx = 0;
            }
            0x3c8 => {
                self.dac_write_idx = v;
                self.dac_sub_idx = 0;
            }
            0x3c9 => {
                let idx = usize::from(self.dac_write_idx) * 3 + usize::from(self.dac_sub_idx);
                if let Some(slot) = self.dac_palette.get_mut(idx) {
                    *slot = v & 0x3f;
                }
                self.dac_sub_idx += 1;
                if self.dac_sub_idx >= 3 {
                    self.dac_sub_idx = 0;
                    self.dac_write_idx = self.dac_write_idx.wrapping_add(1);
                }
            }
            0x3ce => self.gc_index = v & 0x0f,
            0x3cf => {
                if let Some(reg) = self.gc_regs.get_mut(usize::from(self.gc_index)) {
                    *reg = v;
                }
            }
            0x3b4 | 0x3d4 => self.crtc_index = v & 0x3f,
            0x3b5 | 0x3d5 => {
                if let Some(reg) = self.crtc_regs.get_mut(usize::from(self.crtc_index)) {
                    *reg = v;
                }
            }
            _ => (),
        }
    }

    fn read_byte(&mut self, port: u16) -> u8 {
        match port {
            0x3c0 => {
                if self.attr_flip_flop {
                    self.attr_regs
                        .get(usize::from(self.attr_index))
                        .copied()
                        .unwrap_or(0)
                } else {
                    self.attr_index
                }
            }
            0x3c1 => self
                .attr_regs
                .get(usize::from(self.attr_index))
                .copied()
                .unwrap_or(0),
            0x3cc => self.misc_output,
            0x3c4 => self.seq_index,
            0x3c5 => self
                .seq_regs
                .get(usize::from(self.seq_index))
                .copied()
                .unwrap_or(0),
            0x3c7 => 3, // DAC state
            0x3c8 => self.dac_write_idx,
            0x3c9 => {
                let idx = usize::from(self.dac_read_idx) * 3 + usize::from(self.dac_sub_idx);
                let val = self.dac_palette.get(idx).copied().unwrap_or(0);
                self.dac_sub_idx += 1;
                if self.dac_sub_idx >= 3 {
                    self.dac_sub_idx = 0;
                    self.dac_read_idx = self.dac_read_idx.wrapping_add(1);
                }
                val
            }
            0x3ce => self.gc_index,
            0x3cf => self
                .gc_regs
                .get(usize::from(self.gc_index))
                .copied()
                .unwrap_or(0),
            0x3b4 | 0x3d4 => self.crtc_index,
            0x3b5 | 0x3d5 => self
                .crtc_regs
                .get(usize::from(self.crtc_index))
                .copied()
                .unwrap_or(0),
            0x3ba | 0x3da => {
                self.attr_flip_flop = false;
                // Alternate vertical/display retrace bits so polling loops never stall.
                self.status_toggle ^= 0x09;
                self.status_toggle
            }
            _ => 0xff,
        }
    }

    fn rgb(&self, attr_slot: u8) -> [u8; 4] {
        let dac_idx = usize::from(self.attr_regs[usize::from(attr_slot & 0x0f)]);
        let base = (dac_idx * 3).min(self.dac_palette.len().saturating_sub(3));
        let scale = |c: u8| (c << 2) | (c >> 4);
        [
            scale(self.dac_palette[base]),
            scale(self.dac_palette[base + 1]),
            scale(self.dac_palette[base + 2]),
            255,
        ]
    }

    /// Render the guest's 80×25 (or 80×50) text buffer at `0xB8000` into an RGBA
    /// `640×400` frame buffer.
    pub fn render_text(&self, ram: &Ram, frame: &mut Vec<u8>) -> (u32, u32) {
        let mut buf = vec![0u8; TEXT_LEN];
        let _ = ram.get(TEXT_BASE, &mut buf);

        let start_addr = usize::from(u16::from_be_bytes([
            self.crtc_regs[0x0c],
            self.crtc_regs[0x0d],
        ]));
        let cursor = usize::from(u16::from_be_bytes([
            self.crtc_regs[0x0e],
            self.crtc_regs[0x0f],
        ]));
        let cursor_disabled = (self.crtc_regs[0x0a] & 0x20) != 0;
        let cursor_start = usize::from(self.crtc_regs[0x0a] & 0x1f);
        let cursor_end = usize::from(self.crtc_regs[0x0b] & 0x1f);
        let max_scan = usize::from(self.crtc_regs[0x09] & 0x1f);
        let rows = if max_scan <= 7 { 50 } else { 25 };
        let cell_h = HEIGHT / rows;
        let blink = (self.attr_regs[0x10] & 0x08) != 0;
        let bg_mask = if blink { 0x07 } else { 0x0f };

        frame.resize(WIDTH * HEIGHT * 4, 0);
        for row in 0..rows {
            for col in 0..COLS {
                let cell = (start_addr + row * COLS + col) & 0x3fff;
                let ch = usize::from(buf[cell * 2]);
                let attr = buf[cell * 2 + 1];
                let fg = self.rgb(attr & 0x0f);
                let bg = self.rgb((attr >> 4) & bg_mask);
                let is_cursor = !cursor_disabled && cell == cursor;
                let glyph = &FONT8X16[ch * 16..(ch + 1) * 16];
                for py in 0..cell_h {
                    let src_y = if cell_h == 16 { py } else { py * 2 };
                    let bits = glyph[src_y];
                    let in_cursor = is_cursor && (cursor_start..=cursor_end).contains(&src_y);
                    let row_off = ((row * cell_h + py) * WIDTH + col * 8) * 4;
                    for px in 0..8usize {
                        let on = in_cursor || (bits & (0x80 >> px)) != 0;
                        let color = if on { fg } else { bg };
                        frame[row_off + px * 4..row_off + px * 4 + 4].copy_from_slice(&color);
                    }
                }
            }
        }
        (WIDTH as u32, HEIGHT as u32)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn register_io_splits_16bit_and_toggles_status() {
        let mut vga = Vga::new();
        // 16-bit write sets CRTC index 0x0e and value 0x01.
        assert_eq!(vga.io(0x3d4, 2, Some(0x010e)), Some(0));
        assert_eq!(vga.crtc_index, 0x0e);
        assert_eq!(vga.crtc_regs[0x0e], 0x01);
        assert_eq!(vga.io(0x3d5, 1, None), Some(0x01));

        // Attribute controller flip-flop resets on 0x3da read, which also toggles retrace bits.
        assert_eq!(vga.io(0x3c0, 1, Some(0x06)), Some(0));
        assert!(vga.attr_flip_flop);
        let s1 = vga.io(0x3da, 1, None).unwrap();
        assert!(!vga.attr_flip_flop);
        let s2 = vga.io(0x3da, 1, None).unwrap();
        assert_ne!(s1 & 0x09, s2 & 0x09);

        // Write DAC entry 1 and read it back.
        vga.io(0x3c8, 1, Some(1));
        vga.io(0x3c9, 1, Some(10));
        vga.io(0x3c9, 1, Some(20));
        vga.io(0x3c9, 1, Some(30));
        vga.io(0x3c7, 1, Some(1));
        assert_eq!(vga.io(0x3c9, 1, None), Some(10));
        assert_eq!(vga.io(0x3c9, 1, None), Some(20));
        assert_eq!(vga.io(0x3c9, 1, None), Some(30));
    }

    #[test]
    fn renders_text_scrolling_and_cursor() {
        let ram = Ram::new(8 << 20).unwrap();
        let mut vga = Vga::new();
        // Scroll by 1 row (80 cells), put 'A' (bright white on blue) at visible (0, 0).
        vga.io(0x3d4, 2, Some(0x500d));
        ram.put(TEXT_BASE + 80 * 2, &[b'A', 0x1f]).unwrap();
        // Place cursor at cell 81 (row 0, col 1) with default light-grey-on-black attr.
        ram.put(TEXT_BASE + 81 * 2, &[b' ', 0x07]).unwrap();
        vga.io(0x3d4, 2, Some(0x510f));
        let mut frame = Vec::new();
        let (w, h) = vga.render_text(&ram, &mut frame);
        assert_eq!((w, h), (640, 400));
        assert_eq!(frame.len(), 640 * 400 * 4);

        let pixel =
            |x: usize, y: usize| -> [u8; 4] { frame[(y * 640 + x) * 4..][..4].try_into().unwrap() };
        // Cell (0,0) has blue background and white glyph pixels for 'A'.
        assert_eq!(pixel(0, 0), [0, 0, 170, 255]);
        let has_white = (0..16).any(|y| (0..8).any(|x| pixel(x, y) == [255, 255, 255, 255]));
        assert!(has_white, "glyph 'A' did not draw white pixels");
        // Cursor at (1,0) draws fg color on scanline 14, bg on scanline 0.
        assert_eq!(pixel(8, 0), [0, 0, 0, 255]);
        assert_eq!(pixel(8, 14), [170, 170, 170, 255]);
    }

    #[test]
    fn planar_write_modes_and_render() {
        let mut vga = Vga::new();
        // Configure 640x480 planar 16-color mode (mode 0x12).
        vga.io(0x3da, 1, None);
        vga.io(0x3c0, 1, Some(0x10));
        vga.io(0x3c0, 1, Some(0x01)); // graphics mode
        vga.io(0x3c4, 2, Some(0x0204)); // planar (chain-4 off)
        vga.io(0x3ce, 2, Some(0x0005)); // write mode 0, read mode 0
        vga.io(0x3d4, 2, Some(0x4f01)); // width = 80 * 8 = 640
        vga.io(0x3d4, 2, Some(0xdf12)); // vde low = 0xdf
        vga.io(0x3d4, 2, Some(0x0207)); // overflow bit 1 -> 0x1df + 1 = 480
        vga.io(0x3d4, 2, Some(0x2813)); // stride = 80 bytes
        assert!(vga.is_planar_mode());

        // Write mode 0: plane 0 (blue) = 0xf0 at offset 0.
        vga.io(0x3c4, 2, Some(0x0102)); // map mask = plane 0
        assert!(vga.mmio(0xa_0000, &mut [0xf0], true));
        // Read mode 0 from plane 0 loads latches and reads back 0xf0.
        let mut r = [0u8];
        vga.io(0x3ce, 2, Some(0x0004));
        assert!(vga.mmio(0xa_0000, &mut r, false));
        assert_eq!(r[0], 0xf0);

        // Write mode 2 with bit mask 0x0f: color 0x04 (red) into low 4 bits, keeping latches.
        vga.io(0x3c4, 2, Some(0x0f02)); // all 4 planes
        vga.io(0x3ce, 2, Some(0x0205)); // write mode 2
        vga.io(0x3ce, 2, Some(0x0f08)); // bit mask 0x0f
        assert!(vga.mmio(0xa_0000, &mut [0x04], true));

        // Write mode 3 at offset 1: set/reset color 0x0f (white), pixel mask 0x80.
        vga.io(0x3ce, 2, Some(0x0305)); // write mode 3
        vga.io(0x3ce, 2, Some(0x0f00)); // set/reset = 0x0f
        vga.io(0x3ce, 2, Some(0xff08)); // bit mask = 0xff
        let mut zero = [0u8];
        assert!(vga.mmio(0xa_0001, &mut zero, false)); // clear latches
        assert!(vga.mmio(0xa_0001, &mut [0x80], true));

        let mut frame = Vec::new();
        assert_eq!(vga.render_planar(&mut frame), (640, 480));
        let px = |x: usize| -> [u8; 4] { frame[x * 4..][..4].try_into().unwrap() };
        assert_eq!(px(0), [0, 0, 170, 255]); // blue (plane 0)
        assert_eq!(px(4), [170, 0, 0, 255]); // red (plane 2)
        assert_eq!(px(8), [255, 255, 255, 255]); // bright white (all 4 planes)
        assert_eq!(px(9), [0, 0, 0, 255]); // black
    }
}
