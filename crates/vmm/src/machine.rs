use crate::{
    flash, tables,
    topology::Platform,
    video::{Picture, VRAM},
};
use anyhow::{Context, Result, bail, ensure};
use bluevm_core::Resolution;
use std::{
    ptr::NonNull,
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicU8, AtomicU16, AtomicU32, AtomicU64, Ordering},
    },
};
use whp::{
    ExitReason, Partition, PartitionConfig, PartitionProperty, ProcessorFeatures, Register64 as R,
    RegisterSegment as S, RegisterTable, SyntheticProcessorFeatures, abi::*,
};
use windows_sys::Win32::System::Memory::{
    MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc, VirtualFree,
};

pub const LOW_LIMIT: usize = 0xc000_0000;
pub const HIGH_BASE: usize = 0x1_0000_0000;
pub const FB_BASE: usize = 0xd000_0000;
// Linux 7 probes the AMD chipset at 0xfed803c0 on Ryzen even without a
// matching PCI function. Give it a private, initially zeroed register page
// in the MMIO hole. Keep it outside guest RAM, DMA and the framebuffer.
const FCH_BASE: usize = 0xfed8_0000;
const FCH_LEN: usize = 4096;
#[derive(Clone, Copy)]
pub struct Framebuffer {
    pub width: usize,
    pub height: usize,
    pub mapped_len: usize,
}
impl Framebuffer {
    pub fn new(mode: Resolution) -> Self {
        let (width, height) = mode.dimensions();
        // VESA reports the aperture in 64 KiB units. Back the entire region,
        // including padding beyond the last visible row.
        Self {
            width,
            height,
            mapped_len: (width * height * 4).next_multiple_of(65536),
        }
    }
    pub fn picture(&self) -> Picture {
        Picture {
            width: self.width,
            height: self.height,
            offset: 0,
            stride: 4 * self.width,
            big_endian: false,
        }
    }
}

pub fn doctor() -> Result<()> {
    ensure!(
        whp::capabilities::hypervisor_present().context(
            "WHP unavailable. Enable Windows Hypervisor Platform in optionalfeatures.exe and reboot"
        )?,
        "Enable CPU virtualization in firmware and Windows Hypervisor Platform in optionalfeatures.exe, then reboot"
    );
    let _ = partition(1, None, Platform::Direct)?;
    Ok(())
}

/// Hyper-V features that Windows needs, or that OVMF needs to accept them.
///
/// Returns the first bank of `SyntheticProcessorFeatures`. There is no other.
pub fn hyper_v_features() -> Result<u64> {
    use WHV_SYNTHETIC_PROCESSOR_FEATURES as F;
    let offered = whp::capabilities::synthetic_processor_features()?.bank0;
    let required = F::HypervisorPresent
        | F::Hv1
        | F::AccessPartitionReferenceCounter
        | F::AccessPartitionReferenceTsc
        | F::AccessHypercallRegs
        | F::AccessVpIndex
        | F::AccessSynicRegs
        | F::AccessSyntheticTimerRegs
        | F::AccessIntrCtrlRegs
        | F::AccessFrequencyRegs;
    ensure!(
        offered.0 & required.0 == required.0,
        "This version of Windows does not offer the Hyper-V features that Windows guests need."
    );
    let useful = F::AccessVpRunTimeReg
        | F::AccessGuestIdleReg
        | F::FastHypercallOutput
        | F::ExtendedProcessorMasks
        | F::SyntheticClusterIpi
        | F::NotifyLongSpinWait
        | F::QueryNumaDistance
        | F::TbFlushHypercalls
        | F::EnableExtendedGvaRangesForFlushVirtualAddressList
        | F::DirectSyntheticTimers;
    Ok(required.0 | useful.0 & offered.0)
}

fn partition(
    cpus: u32,
    features: Option<ProcessorFeatures>,
    platform: Platform,
) -> Result<Partition> {
    ensure!(
        (1..=bluevm_core::MAX_CPUS).contains(&cpus),
        "invalid CPU count"
    );
    let mut config = PartitionConfig::new().context("create WHP partition")?;
    config.set_property(PartitionProperty::ProcessorCount(cpus))?;
    ensure!(
        whp::capabilities::features()?.0 & WHV_CAPABILITY_FEATURES::LocalApicEmulation.0 != 0,
        "WHP does not support local APIC emulation"
    );
    config.set_property(PartitionProperty::LocalApicEmulationMode(
        WHvX64LocalApicEmulationModeXApic,
    ))?;
    let mut exits = WHV_EXTENDED_VM_EXITS::X64CpuidExit;
    if platform != Platform::Direct {
        exits |= WHV_EXTENDED_VM_EXITS::X64MsrExit;
        config.set_property(PartitionProperty::X64MsrExitBitmap(
            WHV_X64_MSR_EXIT_BITMAP::UnhandledMsrs,
        ))?;
    }
    config.set_property(PartitionProperty::ExtendedVmExits(exits))?;
    if let Some(features) = features {
        config
            .set_property(PartitionProperty::ProcessorFeatures(features))
            .context("limit the processor features to those that the guest knows")?;
    }
    if let Platform::HyperV(bank) = platform {
        let mut features = SyntheticProcessorFeatures::default();
        features.bank0.0 = bank;
        config
            .set_property(PartitionProperty::SyntheticProcessorFeatures(features))
            .context("turn on the Hyper-V features")?;
    }
    let leaves = crate::topology::leaves(whp::capabilities::processor_vendor()?, platform);
    config.set_property(PartitionProperty::CpuidExitList(&leaves))?;
    let p = config.create().context("set up WHP partition")?;
    for i in 0..cpus {
        p.create_vp(i)
            .create()
            .with_context(|| format!("create vCPU {i}"))?;
    }
    Ok(p)
}

/// Guest addresses are always translated and range checked before copying.
/// Guest RAM `[0..self.len]` host accesses are serialized by `Mutex<Board>`.
/// `Ram::frame()` reads only the disjoint framebuffer region above `self.len`.
/// With UEFI firmware, that region is the memory of `Video` instead. The FCH
/// page and the flash chip follow it.
pub struct Ram {
    base: NonNull<u8>,
    pub len: usize,
    pub display: Framebuffer,
    /// Size of the flash chip, if there is one.
    flash: usize,
}
// SAFETY: Backing storage is allocated once with VirtualAlloc and freed only on
// Drop after the WHP partition and all vCPU threads have stopped. All guest RAM
// accesses are atomic and synchronized via `Mutex<Board>`.
unsafe impl Send for Ram {}
unsafe impl Sync for Ram {}
impl Ram {
    #[cfg(test)]
    pub(crate) fn new(len: usize) -> Result<Self> {
        Self::with_display(len, Resolution::default(), flash::SIZE)
    }
    fn with_display(len: usize, mode: Resolution, flash: usize) -> Result<Self> {
        let mut display = Framebuffer::new(mode);
        if flash != 0 {
            display.mapped_len = VRAM;
        }
        ensure!(len.is_multiple_of(4096), "RAM length must be page aligned");
        // SAFETY: Windows returns a private, zeroed, page-aligned allocation.
        let ptr = unsafe {
            VirtualAlloc(
                std::ptr::null(),
                len + display.mapped_len + FCH_LEN + flash,
                MEM_RESERVE | MEM_COMMIT,
                PAGE_READWRITE,
            )
        };
        Ok(Self {
            base: NonNull::new(ptr.cast()).context("insufficient memory for VM")?,
            len,
            display,
            flash,
        })
    }
    fn flash_offset(&self) -> usize {
        self.len + self.display.mapped_len + FCH_LEN
    }
    fn map(&self, p: &Partition) -> Result<()> {
        let low = self.len.min(LOW_LIMIT);
        self.map_part(p, 0, 0, low, 7)?;
        self.map_part(p, low, HIGH_BASE, self.len - low, 7)?;
        let fch = self.len + self.display.mapped_len;
        self.map_part(p, fch, FCH_BASE, FCH_LEN, 3)?;
        if self.flash == 0 {
            return self.map_part(p, self.len, FB_BASE, self.display.mapped_len, 3);
        }
        // `Machine::remap` takes care of the variables and the video memory.
        let code = self.flash_offset() + flash::VARS;
        let addr = flash::BASE as usize + flash::VARS;
        self.map_part(p, code, addr, self.flash - flash::VARS, 5)
    }
    /// Show a part of the allocation to the guest. `access` has 1 for read, 2
    /// for write and 4 for execute.
    fn map_part(
        &self,
        p: &Partition,
        offset: usize,
        addr: usize,
        size: usize,
        access: u32,
    ) -> Result<()> {
        if size != 0 {
            // SAFETY: Machine drops the partition before freeing the backing storage.
            unsafe {
                p.map_range(
                    None,
                    self.base.as_ptr().add(offset),
                    size,
                    addr as u64,
                    WHV_MAP_GPA_RANGE_FLAGS(access),
                )?;
            }
        }
        Ok(())
    }
    fn flash_bytes(&self, at: usize, len: usize) -> Result<&[AtomicU8]> {
        ensure!(
            at <= self.flash && len <= self.flash - at,
            "bad flash range {at:#x} + {len:#x}"
        );
        // SAFETY: the checked region is initialized, writable and remains
        // mapped for this borrow. No ordinary references into it exist.
        Ok(unsafe {
            std::slice::from_raw_parts(self.base.as_ptr().add(self.flash_offset() + at).cast(), len)
        })
    }
    pub fn put_flash(&self, at: usize, data: &[u8]) -> Result<()> {
        for (dst, &src) in self.flash_bytes(at, data.len())?.iter().zip(data) {
            dst.store(src, Ordering::Relaxed);
        }
        Ok(())
    }
    pub fn get_flash(&self, at: usize, data: &mut [u8]) -> Result<()> {
        for (src, dst) in self.flash_bytes(at, data.len())?.iter().zip(data) {
            *dst = src.load(Ordering::Relaxed);
        }
        Ok(())
    }
    fn ptr(&self, gpa: u64, len: usize) -> Result<*mut u8> {
        let addr = usize::try_from(gpa)?;
        let (offset, limit) = if addr >= HIGH_BASE {
            (addr - HIGH_BASE + LOW_LIMIT, self.len)
        } else {
            (addr, self.len.min(LOW_LIMIT))
        };
        ensure!(
            offset <= limit && len <= limit - offset,
            "bad guest range {gpa:#x} + {len:#x}"
        );
        // SAFETY: both the start and end were checked against the allocation.
        Ok(unsafe { self.base.as_ptr().add(offset) })
    }
    pub fn check_range(&self, addr: u64, len: usize) -> Result<()> {
        self.ptr(addr, len).map(|_| ())
    }
    fn bytes(&self, addr: u64, len: usize) -> Result<&[AtomicU8]> {
        let ptr = self.ptr(addr, len)?;
        // SAFETY: the checked region is initialized, writable and remains
        // mapped for this borrow. No ordinary references into guest RAM exist.
        Ok(unsafe { std::slice::from_raw_parts(ptr.cast(), len) })
    }
    fn index(&self, addr: u64) -> Result<&AtomicU16> {
        ensure!(addr.is_multiple_of(2), "unaligned virtqueue index");
        // SAFETY: both mappings are page aligned. CPU 0 serializes host
        // accesses, so this borrow never overlaps a byte-wise host access.
        Ok(unsafe { AtomicU16::from_ptr(self.ptr(addr, 2)?.cast()) })
    }
    pub fn load_index(&self, addr: u64) -> Result<u16> {
        Ok(self.index(addr)?.load(Ordering::Acquire))
    }
    pub fn store_index(&self, addr: u64, val: u16) -> Result<()> {
        self.index(addr)?.store(val, Ordering::Release);
        Ok(())
    }
    // Bulk transfers hold the device lock. Copy a word at a time without
    // requiring the host buffer or the guest descriptor to be aligned.
    fn words(&self, addr: u64, len: usize) -> Result<(&[AtomicU8], &[AtomicU64], &[AtomicU8])> {
        let bytes = self.bytes(addr, len)?;
        // SAFETY: All bit patterns are valid. align_to splits the checked
        // mapping into disjoint regions and aligns the middle to AtomicU64.
        // Host accesses of different widths are serialized by the board.
        Ok(unsafe { bytes.align_to::<AtomicU64>() })
    }
    pub fn put(&self, addr: u64, data: &[u8]) -> Result<()> {
        let (head, words, tail) = self.words(addr, data.len())?;
        let (prefix, rest) = data.split_at(head.len());
        let (body, suffix) = rest.split_at(words.len() * 8);
        for (dst, &src) in head.iter().zip(prefix) {
            dst.store(src, Ordering::Relaxed);
        }
        for (dst, &src) in words.iter().zip(body.as_chunks::<8>().0) {
            dst.store(u64::from_ne_bytes(src), Ordering::Relaxed);
        }
        for (dst, &src) in tail.iter().zip(suffix) {
            dst.store(src, Ordering::Relaxed);
        }
        Ok(())
    }
    pub fn get(&self, addr: u64, data: &mut [u8]) -> Result<()> {
        for (src, dst) in self.bytes(addr, data.len())?.iter().zip(data) {
            *dst = src.load(Ordering::Relaxed);
        }
        Ok(())
    }
    pub fn get_aligned(&self, addr: u64, data: &mut [u8]) -> Result<()> {
        let (head, words, tail) = self.words(addr, data.len())?;
        let (prefix, rest) = data.split_at_mut(head.len());
        let (body, suffix) = rest.split_at_mut(words.len() * 8);
        for (src, dst) in head.iter().zip(prefix) {
            *dst = src.load(Ordering::Relaxed);
        }
        for (src, dst) in words.iter().zip(body.as_chunks_mut::<8>().0) {
            *dst = src.load(Ordering::Relaxed).to_ne_bytes();
        }
        for (src, dst) in tail.iter().zip(suffix) {
            *dst = src.load(Ordering::Relaxed);
        }
        Ok(())
    }
    pub fn read<const N: usize>(&self, addr: u64) -> Result<[u8; N]> {
        let mut bytes = [0; N];
        self.get(addr, &mut bytes)?;
        Ok(bytes)
    }
    /// Copy this picture from the framebuffer.
    pub fn frame(&self, picture: Picture, frame: &mut Vec<u8>) {
        let Picture {
            width,
            height,
            offset,
            stride,
            big_endian,
        } = picture;
        assert!(picture.end() <= self.display.mapped_len && offset.is_multiple_of(4));
        frame.resize(width * height * 4, 0);
        for (y, line) in frame.chunks_exact_mut(width * 4).enumerate() {
            let start = self.len + offset + y * stride;
            // SAFETY: the page-aligned framebuffer follows RAM in the
            // allocation, and the picture is inside it.
            let pixels = unsafe {
                std::slice::from_raw_parts(self.base.as_ptr().add(start).cast::<AtomicU32>(), width)
            };
            for (px, src) in line.as_chunks_mut::<4>().0.iter_mut().zip(pixels) {
                let pixel = src.load(Ordering::Relaxed);
                let [b, g, r, _] = if big_endian {
                    pixel.to_be_bytes()
                } else {
                    pixel.to_le_bytes()
                };
                *px = [r, g, b, 255];
            }
        }
    }
}
impl Drop for Ram {
    fn drop(&mut self) {
        // SAFETY: the partition no longer references this allocation.
        unsafe {
            VirtualFree(self.base.as_ptr().cast(), 0, MEM_RELEASE);
        }
    }
}

/// Memory that the guest can hide or move.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Mappings {
    /// The variables in the flash chip.
    pub vars: bool,
    /// Where the memory of `Video` is.
    pub video: Option<u64>,
}

pub struct Machine {
    pub partition: Arc<Partition>,
    pub ram: Ram,
    pub cpus: u32,
    pub platform: Platform,
    mappings: Mutex<Mappings>,
}
impl Drop for Machine {
    fn drop(&mut self) {
        debug_assert_eq!(
            Arc::strong_count(&self.partition),
            1,
            "partition still referenced on Machine drop"
        );
    }
}
impl Machine {
    pub fn new(mib: u32, cpus: u32, mode: Resolution) -> Result<Self> {
        Self::with_features(mib, cpus, mode, None, Platform::Direct)
    }
    pub fn with_features(
        mib: u32,
        cpus: u32,
        mode: Resolution,
        features: Option<ProcessorFeatures>,
        platform: Platform,
    ) -> Result<Self> {
        ensure!((8..=16384).contains(&mib), "invalid RAM size");
        let flash = match platform {
            Platform::Direct => 0,
            Platform::Uefi(_) | Platform::HyperV(_) => flash::SIZE,
        };
        let ram = Ram::with_display((mib as usize) << 20, mode, flash)?;
        let partition = partition(cpus, features, platform).with_context(|| {
            format!("WHP could not configure {cpus} vCPU(s). Check virtualization support or try fewer vCPUs")
        })?;
        ram.map(&partition)?;
        Ok(Self {
            partition: Arc::new(partition),
            ram,
            cpus,
            platform,
            mappings: Default::default(),
        })
    }
    /// Show the guest these parts of memory from now on.
    pub fn remap(&self, wanted: Mappings) -> Result<()> {
        let mut now = self.mappings.lock().unwrap_or_else(PoisonError::into_inner);
        if now.vars != wanted.vars {
            if wanted.vars {
                let (offset, addr) = (self.ram.flash_offset(), flash::BASE as usize);
                self.ram
                    .map_part(&self.partition, offset, addr, flash::VARS, 1)?;
            } else {
                self.partition
                    .unmap_range(flash::BASE, flash::VARS as u64)?;
            }
        }
        now.vars = wanted.vars;
        let window = tables::pci_window(self.ram.len);
        let fits = |&at: &u64| window.contains(&at) && window.contains(&(at + VRAM as u64 - 1));
        let video = wanted.video.filter(fits);
        if now.video != video {
            if let Some(addr) = now.video.take() {
                self.partition.unmap_range(addr, VRAM as u64)?;
            }
            if let Some(addr) = video {
                self.ram
                    .map_part(&self.partition, self.ram.len, addr as usize, VRAM, 3)?;
            }
            now.video = video;
        }
        Ok(())
    }
    /// All memory of the VM, including the framebuffer. vCPU threads borrow the
    /// machine, so none can run while this exclusive borrow lasts.
    pub fn image(&mut self) -> &mut [u8] {
        let len = self.ram.flash_offset() + self.ram.flash;
        // SAFETY: the allocation is initialized and exactly this long. Nothing
        // else accesses it while `self` is borrowed exclusively.
        unsafe { std::slice::from_raw_parts_mut(self.ram.base.as_ptr(), len) }
    }
    /// Start in real mode with the last 16 bytes below 4 GiB, like a processor
    /// after a reset.
    pub fn enter_firmware(&self) -> Result<()> {
        let vp = self.partition.vp(0);
        vp.set_register(
            S::Cs,
            WHV_X64_SEGMENT_REGISTER {
                Base: 0xffff_0000,
                Limit: 0xffff,
                Selector: 0xf000,
                Attributes: 0x9b,
            },
        )?;
        for (r, v) in [(R::Rip, 0xfff0), (R::Rflags, 2), (R::Cr0, 0x6000_0010)] {
            vp.set_register(r, v)?;
        }
        Ok(())
    }
    pub fn enter(&self, entry: u64, params: u64) -> Result<()> {
        let vp = self.partition.vp(0);
        let gdt = [0u64, 0, 0x00cf9b000000ffff, 0x00cf93000000ffff];
        for (i, v) in gdt.iter().enumerate() {
            self.ram.put(0x500 + i as u64 * 8, &v.to_le_bytes())?;
        }
        vp.set_register(
            RegisterTable::Gdtr,
            WHV_X64_TABLE_REGISTER {
                Base: 0x500,
                Limit: 31,
                ..Default::default()
            },
        )?;
        for reg in [S::Cs, S::Ds, S::Ss, S::Es, S::Fs, S::Gs] {
            let code = matches!(reg, S::Cs);
            vp.set_register(
                reg,
                WHV_X64_SEGMENT_REGISTER {
                    Base: 0,
                    Limit: u32::MAX,
                    Selector: if code { 16 } else { 24 },
                    Attributes: if code { 0xc09b } else { 0xc093 },
                },
            )?;
        }
        for (r, v) in [
            (R::Cr0, 0x31),
            (R::Cr4, 0),
            (R::Efer, 0),
            (R::Rip, entry),
            (R::Rflags, 2),
            (R::Rsi, params),
            (R::Rsp, 0x8000),
            (R::Rbx, 0),
            (R::Rdi, 0),
            (R::Rbp, 0),
        ] {
            vp.set_register(r, v)?;
        }
        Ok(())
    }
}

pub fn smoke_test() -> Result<()> {
    doctor()?;
    let m = Machine::new(8, 1, Resolution::default())?;
    // mov dx,COM1 ; mov al,'B' ; out dx,al ; mov eax,[0xfec00000]
    m.ram.put(
        0x10000,
        &[
            0x66, 0xba, 0xf8, 0x03, 0xb0, b'B', 0xee, 0xa1, 0x00, 0x00, 0xc0, 0xfe,
        ],
    )?;
    m.enter(0x10000, 0)?;
    let vp = m.partition.vp(0);
    let mut runner = vp.runner();
    let out = runner.run()?;
    match out.reason {
        ExitReason::IoPortAccess(io)
            if io.PortNumber == 0x3f8 && io.AccessInfo.IsWrite() && io.Rax as u8 == b'B' => {}
        _ => bail!("expected serial output, received {out:?}"),
    }
    vp.set_register(
        R::Rip,
        out.vp_context.Rip + u64::from(out.vp_context.InstructionLength()),
    )?;
    match runner.run()?.reason {
        ExitReason::MemoryAccess(mem) if mem.Gpa == crate::ioapic::BASE => Ok(()),
        other => bail!("expected I/O APIC MMIO exit, received {other:?}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn memory_bounds() {
        let m = Ram::new(8 << 20).unwrap();
        assert!(m.put(m.len as u64 - 1, &[1, 2]).is_err());
        assert!(m.read::<8>(u64::MAX).is_err());
        assert!(m.read::<1>(FB_BASE as u64).is_err());
        assert!(m.read::<4>(FCH_BASE as u64 + 0x3c0).is_err());
        assert!(m.load_index(1).is_err());
        assert!(m.store_index(m.len as u64, 0).is_err());
        m.store_index(0x1002, 0x1234).unwrap();
        assert_eq!(m.read::<2>(0x1002).unwrap(), [0x34, 0x12]);
        assert_eq!(m.load_index(0x1002).unwrap(), 0x1234);
    }
    #[test]
    fn bulk_writes_preserve_neighbors_and_reject_partial_ranges() {
        let m = Ram::new(8 << 20).unwrap();
        let pattern: Vec<u8> = (0..4099).map(|i| (i * 37 + 11) as u8).collect();
        for off in 0..8 {
            let addr = 0x2000 + off;
            for len in [0, 1, 2, 5, 7, 8, 9, 15, 16, 17, 129, 4097] {
                let mut expected = vec![0xa5; len + 2];
                m.put(addr - 1, &expected).unwrap();
                let data = &pattern[1..=len];
                m.put(addr, data).unwrap();
                expected[1..=len].copy_from_slice(data);
                let mut actual = vec![0u8; len + 2];
                m.get(addr - 1, &mut actual).unwrap();
                assert_eq!(actual, expected, "off={off} len={len}");
            }
        }
        let end = m.len as u64;
        m.put(end - 8, &[0x55; 8]).unwrap();
        assert!(m.put(end - 8, &[0xaa; 9]).is_err());
        assert_eq!(m.read::<8>(end - 8).unwrap(), [0x55; 8]);
    }
    #[test]
    fn get_aligned_matches_bytes() {
        let m = Ram::new(8 << 20).unwrap();
        let pattern: Vec<u8> = (0..257).map(|i| (i * 37 + 11) as u8).collect();
        m.put(0x2000, &pattern).unwrap();
        for off in 0..8usize {
            for len in [0usize, 1, 2, 3, 4, 5, 7, 8, 13, 64, 129] {
                let mut a = vec![0u8; len];
                let mut b = vec![0u8; len];
                m.get(0x2000 + off as u64, &mut a).unwrap();
                m.get_aligned(0x2000 + off as u64, &mut b).unwrap();
                assert_eq!(a, b, "off={off} len={len}");
            }
        }
        assert!(m.get_aligned(m.len as u64 - 2, &mut [0; 4]).is_err());
        assert!(m.get_aligned(0, &mut []).is_ok());
    }
    #[test]
    fn framebuffer_snapshot() {
        let mut frame = Vec::new();
        for mode in Resolution::ALL {
            let ram = Ram::with_display(8 << 20, mode, 0).unwrap();
            let (w, h) = mode.dimensions();
            assert_eq!(ram.display.mapped_len, (w * h * 4).next_multiple_of(65536));
            assert!(ram.read::<1>(FB_BASE as u64).is_err());
            // SAFETY: this test owns the aligned framebuffer, with no WHP mappings.
            unsafe { AtomicU32::from_ptr(ram.base.as_ptr().add(ram.len).cast()) }
                .store(0x01234567, Ordering::Relaxed);
            // SAFETY: the final visible pixel is inside this test allocation.
            unsafe { AtomicU32::from_ptr(ram.base.as_ptr().add(ram.len + w * h * 4 - 4).cast()) }
                .store(0x00abcdef, Ordering::Relaxed);
            ram.frame(ram.display.picture(), &mut frame);
            assert_eq!(frame.len(), w * h * 4);
            assert_eq!(&frame[frame.len() - 4..], &[0xab, 0xcd, 0xef, 255]);
            assert_eq!(&frame[..8], &[0x23, 0x45, 0x67, 255, 0, 0, 0, 255]);
            let picture = Picture {
                big_endian: true,
                ..ram.display.picture()
            };
            ram.frame(picture, &mut frame);
            assert_eq!(&frame[frame.len() - 4..], &[0xcd, 0xab, 0, 255]);
        }
    }
}
