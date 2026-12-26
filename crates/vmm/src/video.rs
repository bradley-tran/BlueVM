//! A plain display like QEMU's `bochs-display`: a linear framebuffer in video
//! memory and a few registers. UEFI firmware and Linux both have drivers for
//! it. VMs with UEFI firmware use it instead of the virtio display if their
//! adapter is the framebuffer. All other VMs have a framebuffer that never
//! moves, which BlueVM describes to the kernel itself.
use crate::{gpu::build_edid, pci::extract};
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
const VIRTUAL_WIDTH: usize = 6;
const X_OFFSET: usize = 8;
const Y_OFFSET: usize = 9;
/// Read-only, in units of 64 KiB.
const MEMORY: usize = 10;

/// Where the picture is in the video memory.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Picture {
    pub width: usize,
    pub height: usize,
    pub offset: usize,
    pub stride: usize,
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
        let (width, height) = resolution.dimensions();
        Self {
            config,
            registers,
            big_endian: false,
            edid: build_edid(width as u32, height as u32, 96).to_vec(),
            place: None,
        }
    }

    pub fn config(&mut self, offset: usize, width: u8, write: Option<u32>) -> u32 {
        if let Some(value) = write {
            let bytes = value.to_le_bytes();
            for (at, byte) in (offset..offset + usize::from(width)).zip(bytes) {
                // The addresses are multiples of the size of each window.
                let mask = match at {
                    4 => 0b110,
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
            if let (&mut [low, high], 1..MEMORY, 0) = (data, index, at % 2) {
                self.registers[index] = u16::from_le_bytes([low, high]);
            }
            return true;
        }
        for (at, byte) in (at..).zip(data) {
            *byte = match at.checked_sub(REGISTERS) {
                None => self.edid.get(at).copied().unwrap_or(0),
                Some(at) => self
                    .registers
                    .get(at / 2)
                    .map_or(0, |value| value.to_le_bytes()[at % 2]),
            };
        }
        true
    }

    /// The picture, unless the guest has switched it off or asks for one that
    /// the video memory cannot hold.
    pub fn picture(&self) -> Option<Picture> {
        let [width, height, x, y, line] = [WIDTH, HEIGHT, X_OFFSET, Y_OFFSET, VIRTUAL_WIDTH]
            .map(|i| usize::from(self.registers[i]));
        let stride = 4 * width.max(line);
        let picture = Picture {
            width,
            height,
            offset: y * stride + 4 * x,
            stride,
            big_endian: self.big_endian,
        };
        (self.registers[ENABLE] & 1 != 0
            && self.registers[DEPTH] == 32
            && width >= 64
            && height >= 64
            && picture.end() <= VRAM)
            .then_some(picture)
    }
}

impl Picture {
    pub fn end(&self) -> usize {
        self.offset + self.stride * (self.height - 1) + 4 * self.width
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
            big_endian: false,
        };
        assert_eq!(video.picture(), Some(wanted));
        set(&mut video, VIRTUAL_WIDTH, 1024);
        set(&mut video, Y_OFFSET, 600);
        set(&mut video, X_OFFSET, 8);
        (wanted.stride, wanted.offset) = (4096, 600 * 4096 + 32);
        assert_eq!(video.picture(), Some(wanted));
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
        for (index, value) in [(DEPTH, 16), (WIDTH, 0), (HEIGHT, 0), (ENABLE, 0)] {
            let before = get(&mut video, index);
            set(&mut video, index, value);
            assert_eq!(video.picture(), None);
            set(&mut video, index, before);
        }
    }
}
