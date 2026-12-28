use anyhow::{Context, Result, bail, ensure};
use std::ptr::NonNull;
use whp::{
    ExitReason, Partition, PartitionConfig, PartitionProperty, Register64 as R,
    RegisterSegment as S, RegisterTable, abi::*,
};
use windows_sys::Win32::System::Memory::{
    MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc, VirtualFree,
};

pub const LOW_LIMIT: usize = 0xc000_0000;
pub const HIGH_BASE: usize = 0x1_0000_0000;
pub const FB_BASE: usize = 0xd000_0000;
pub const WIDTH: usize = 1280;
pub const HEIGHT: usize = 720;
pub const FB_LEN: usize = WIDTH * HEIGHT * 4;

pub fn doctor() -> Result<()> {
    ensure!(
        whp::capabilities::hypervisor_present().context(
            "WHP unavailable. Enable Windows Hypervisor Platform in optionalfeatures.exe and reboot"
        )?,
        "Enable CPU virtualization in firmware and Windows Hypervisor Platform in optionalfeatures.exe, then reboot"
    );
    let _ = partition()?;
    Ok(())
}

fn partition() -> Result<Partition> {
    let mut config = PartitionConfig::new().context("create WHP partition")?;
    config.set_property(PartitionProperty::ProcessorCount(1))?;
    let p = config.create().context("set up WHP partition")?;
    p.create_vp(0).create()?;
    Ok(p)
}

/// Guest addresses are always translated and range checked before copying.
/// No reference to guest memory survives a WHP run.
pub struct Ram {
    base: NonNull<u8>,
    pub len: usize,
}
impl Ram {
    pub(crate) fn new(len: usize) -> Result<Self> {
        // SAFETY: Windows returns a private, zeroed, page-aligned allocation.
        let ptr = unsafe {
            VirtualAlloc(
                std::ptr::null(),
                len + FB_LEN,
                MEM_RESERVE | MEM_COMMIT,
                PAGE_READWRITE,
            )
        };
        Ok(Self {
            base: NonNull::new(ptr.cast()).context("insufficient memory for VM")?,
            len,
        })
    }
    fn map(&self, p: &Partition) -> Result<()> {
        let low = self.len.min(LOW_LIMIT);
        for (offset, addr, size, access) in [
            (0, 0, low, 7),
            (low, HIGH_BASE, self.len - low, 7),
            (self.len, FB_BASE, FB_LEN, 3),
        ] {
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
    pub fn put(&self, addr: u64, data: &[u8]) -> Result<()> {
        // SAFETY: device buffers live outside guest memory, and the vCPU is stopped.
        unsafe {
            std::ptr::copy_nonoverlapping(data.as_ptr(), self.ptr(addr, data.len())?, data.len())
        }
        Ok(())
    }
    pub fn get(&self, addr: u64, data: &mut [u8]) -> Result<()> {
        // SAFETY: same invariants as put.
        unsafe {
            std::ptr::copy_nonoverlapping(
                self.ptr(addr, data.len())?,
                data.as_mut_ptr(),
                data.len(),
            )
        }
        Ok(())
    }
    pub fn read<const N: usize>(&self, addr: u64) -> Result<[u8; N]> {
        let mut bytes = [0; N];
        self.get(addr, &mut bytes)?;
        Ok(bytes)
    }
    pub fn frame(&self) -> Vec<u8> {
        // SAFETY: the separately mapped framebuffer follows RAM in the allocation.
        let mut frame =
            unsafe { std::slice::from_raw_parts(self.base.as_ptr().add(self.len), FB_LEN) }
                .to_vec();
        for px in frame.as_chunks_mut::<4>().0 {
            px.swap(0, 2);
            px[3] = 255;
        }
        frame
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

pub struct Machine {
    pub partition: Partition,
    pub ram: Ram,
}
impl Machine {
    pub fn new(mib: u32) -> Result<Self> {
        ensure!((8..=16384).contains(&mib), "invalid RAM size");
        let ram = Ram::new((mib as usize) << 20)?;
        let partition = partition()?;
        ram.map(&partition)?;
        Ok(Self { partition, ram })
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
    let m = Machine::new(8)?;
    // mov dx,COM1 ; mov al,'B' ; out dx,al ; hlt
    m.ram
        .put(0x10000, &[0x66, 0xba, 0xf8, 3, 0xb0, b'B', 0xee, 0xf4])?;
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
    ensure!(
        matches!(runner.run()?.reason, ExitReason::Halt),
        "expected guest halt"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    #[ignore = "requires WHP and CPU virtualization"]
    fn whp_serial() {
        smoke_test().unwrap();
    }
    #[test]
    fn memory_bounds() {
        let m = Ram::new(8 << 20).unwrap();
        assert!(m.put(m.len as u64 - 1, &[1, 2]).is_err());
        assert!(m.read::<8>(u64::MAX).is_err());
        assert!(m.read::<1>(FB_BASE as u64).is_err());
    }
}
