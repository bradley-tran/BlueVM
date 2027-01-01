//! One package, no SMT. APIC IDs are WHP processor indices, including
//! when the last package ID range is only partially populated.
use whp::{
    Processor, Register64 as R, Register128, RegisterName, RegisterValue,
    abi::{WHV_X64_CPUID_ACCESS_CONTEXT, WHV_X64_MSR_ACCESS_CONTEXT},
};

/// First hypervisor leaf. Its registers name BlueVM and the last such leaf.
const HYPERVISOR: u32 = 0x4000_0000;
/// Leaf with the clock frequencies, as VMware and QEMU have it.
const CLOCKS: u32 = 0x4000_0010;
/// MSR that says how far software has moved the time stamp counter.
const TSC_ADJUST: u32 = 0x3b;
/// AMD hardware configuration MSR. OpenBSD reads it unconditionally on AMD
/// Family 10h+ to check TscFreqSel before checking the hypervisor clock leaf.
const AMD_HWCR: u32 = 0xc001_0015;

/// What the guest believes to run on.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Platform {
    /// BlueVM starts the kernel itself.
    Direct,
    /// UEFI or BIOS firmware, which cannot measure the clocks.
    Firmware(Clocks),
    /// UEFI or BIOS firmware on Hyper-V. The hypervisor of the host provides its
    /// features, and also describes them and the clocks to the guest.
    HyperV(u64),
}

/// Frequencies of the time stamp counter and the local APIC's timer.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Clocks {
    pub tsc_hz: u64,
    pub apic_hz: u64,
}

pub fn leaves(vendor: whp::abi::WHV_PROCESSOR_VENDOR, platform: Platform) -> Vec<u32> {
    let mut leaves = vec![1, 4, 0xb, 0x1f];
    // Leave reserved fields in the extended leaves alone on Intel.
    if vendor != whp::abi::WHvProcessorVendorIntel {
        leaves.extend([0x80000008, 0x8000001d, 0x8000001e]);
    }
    match platform {
        Platform::Direct => leaves.push(HYPERVISOR),
        Platform::Firmware(_) => {
            leaves.push(7);
            leaves.extend(HYPERVISOR..=CLOCKS);
        }
        Platform::HyperV(_) => (),
    }
    leaves
}

fn topology(
    cpus: u32,
    platform: Platform,
    id: u32,
    function: u32,
    index: u32,
    mut regs: [u32; 4],
) -> [u32; 4] {
    let bits = cpus.next_power_of_two().ilog2();
    let clocks = match platform {
        Platform::Firmware(clocks) => Some(clocks),
        Platform::Direct | Platform::HyperV(_) => None,
    };
    match function {
        1 => {
            regs[1] = (regs[1] & 0xffff) | (cpus << 16) | (id << 24);
            regs[2] &= !(1 << 21); // xAPIC only
            // Desktops suspend on the power button and when idle unless they
            // know that they run in a virtual machine.
            regs[2] |= 1 << 31;
            regs[3] |= 1 << 9; // local APIC always present
            if cpus > 1 {
                regs[3] |= 1 << 28; // multiple logical CPUs
            } else {
                regs[3] &= !(1 << 28);
            }
        }
        4 | 0x8000001d if regs[0] & 31 != 0 => {
            let shared = if (regs[0] >> 5) & 7 == 3 { cpus } else { 1 };
            regs[0] = (regs[0] & 0x3fff) | ((shared - 1) << 14);
            if function == 4 {
                regs[0] |= (cpus - 1) << 26;
            }
        }
        // Linux trusts the time stamp counter at once if it can see that nobody
        // has moved it. Otherwise it first compares it with its timer ticks, and
        // rejects it if a busy host delays them. Not every processor has this.
        7 if index == 0 && clocks.is_some() => regs[1] |= 1 << 1,
        0xb | 0x1f => {
            return match index {
                0 => [0, 1, 1 << 8, id],
                1 => [bits, cpus, (2 << 8) | 1, id],
                _ => [0, 0, index & 255, id],
            };
        }
        HYPERVISOR => {
            // OVMF accepts the frequencies only from KVM and VMware. Linux skips
            // a check of the timer on KVM that fails when the host is busy, and
            // BlueVM has no kernel arguments there to turn it off. None of KVM's
            // features are offered.
            let (last, name) = match clocks {
                Some(_) => (CLOCKS, b"KVMKVMKVM\0\0\0"),
                None => (HYPERVISOR, b"BlueVMBlueVM"),
            };
            let name = |i: usize| u32::from_le_bytes(name[i..i + 4].try_into().unwrap());
            return [last, name(0), name(4), name(8)];
        }
        HYPERVISOR..=CLOCKS if let Some(clocks) = clocks => {
            let khz = |hz: u64| (hz / 1000) as u32;
            return match function {
                CLOCKS => [khz(clocks.tsc_hz), khz(clocks.apic_hz), 0, 0],
                _ => [0; 4],
            };
        }
        0x80000008 => regs[2] = (regs[2] & !0xf0ff) | (bits << 12) | (cpus - 1),
        0x8000001e => return [id, id, 0, 0],
        _ => {}
    }
    regs
}

pub fn emulate(
    vp: &Processor<'_>,
    cpus: u32,
    platform: Platform,
    ctx: &WHV_X64_CPUID_ACCESS_CONTEXT,
    next: u64,
) -> anyhow::Result<()> {
    let [a, b, c, d] = topology(
        cpus,
        platform,
        vp.index(),
        ctx.Rax as u32,
        ctx.Rcx as u32,
        [
            ctx.DefaultResultRax as u32,
            ctx.DefaultResultRbx as u32,
            ctx.DefaultResultRcx as u32,
            ctx.DefaultResultRdx as u32,
        ],
    );
    vp.set_registers(
        &[R::Rax, R::Rbx, R::Rcx, R::Rdx, R::Rip].map(|r| r.as_abi()),
        &[a.into(), b.into(), c.into(), d.into(), next].map(|v| v.as_abi()),
    )?;
    Ok(())
}

/// The value to read, or `None` for an access that faults.
fn msr(number: u32, write: Option<u64>) -> Option<u64> {
    match (number, write) {
        // Nothing moves the counter, and Linux only writes this to correct it.
        (TSC_ADJUST, None | Some(0)) => Some(0),
        // Returning 0 leaves HWCR.TscFreqSel clear so OpenBSD skips P-state
        // MSRs and falls through to the hypervisor clock leaf or calibration.
        (AMD_HWCR, None) => Some(0),
        _ => None,
    }
}

/// Handle an MSR that WHP does not have. Firmware guests only.
pub fn emulate_msr(
    vp: &Processor<'_>,
    ctx: &WHV_X64_MSR_ACCESS_CONTEXT,
    next: u64,
) -> anyhow::Result<()> {
    let write = ctx.AccessInfo.IsWrite();
    let value = write.then_some(ctx.Rdx << 32 | ctx.Rax & 0xffff_ffff);
    match msr(ctx.MsrNumber, value) {
        Some(_) if write => vp.set_register(R::Rip, next)?,
        Some(value) => vp.set_registers(
            &[R::Rax, R::Rdx, R::Rip].map(|r| r.as_abi()),
            &[value & 0xffff_ffff, value >> 32, next].map(|v| v.as_abi()),
        )?,
        None => {
            tracing::debug!(msr = format!("{:#x}", ctx.MsrNumber), ?value, "unknown MSR");
            // A general protection fault with the error code 0.
            let fault = 1 | 1 << 8 | 13 << 16;
            vp.set_register(Register128::PendingEvent, fault)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_package_without_smt() {
        for n in 1..=bluevm_core::MAX_CPUS {
            for id in 0..n {
                let query = |f, i| topology(n, Platform::Direct, id, f, i, [0; 4]);
                let [_, b, c, d] = query(1, 0);
                assert_eq!(b >> 24, id);
                assert_eq!((b >> 16) & 255, n);
                assert_eq!(c & (1 << 21), 0);
                assert_ne!(c & (1 << 31), 0);
                assert_ne!(d & (1 << 9), 0);
                assert_eq!(d & (1 << 28) != 0, n > 1);
                let shift = n.next_power_of_two().ilog2();
                for leaf in [0xb, 0x1f] {
                    assert_eq!(query(leaf, 0), [0, 1, 0x100, id]);
                    assert_eq!(query(leaf, 1), [shift, n, 0x201, id]);
                    assert_eq!(query(leaf, 2), [0, 0, 2, id]);
                }
                assert_eq!(query(0x80000008, 0)[2], (shift << 12) | (n - 1));
                assert_eq!(query(0x8000001e, 0), [id, id, 0, 0]);
            }
        }
    }

    #[test]
    fn cache_and_feature_masks() {
        assert!(!leaves(whp::abi::WHvProcessorVendorIntel, Platform::Direct).contains(&0x80000008));
        assert!(leaves(whp::abi::WHvProcessorVendorAmd, Platform::Direct).contains(&0x80000008));
        let data = [0x21, 0x1234, 0x5678, 0x9876];
        assert_eq!(
            topology(4, Platform::Direct, 2, 4, 0, data),
            [0x21 | 3 << 26, data[1], data[2], data[3]]
        );
        for leaf in [4, 0x8000001d] {
            let l3 = topology(4, Platform::Direct, 2, leaf, 0, [0x63, 0, 0, 0]);
            assert_eq!((l3[0] >> 14) & 0xfff, 3);
            assert_eq!(topology(4, Platform::Direct, 2, leaf, 4, [0; 4]), [0; 4]);
        }
        assert_eq!(topology(4, Platform::Direct, 2, 7, 0, data), data);
        let [last, b, c, d] = topology(4, Platform::Direct, 2, HYPERVISOR, 0, data);
        assert_eq!(last, HYPERVISOR);
        assert_eq!([b, c, d].map(u32::to_le_bytes).concat(), b"BlueVMBlueVM");
        let v = topology(4, Platform::Direct, 2, 1, 0, [u32::MAX; 4]);
        assert_eq!(v, [u32::MAX, 0x0204ffff, !(1 << 21), u32::MAX]);
        assert_eq!(
            topology(1, Platform::Direct, 0, 1, 0, [u32::MAX; 4])[3],
            !(1 << 28)
        );
    }

    #[test]
    fn uefi_guests_can_trust_the_clocks() {
        let platform = Platform::Firmware(Clocks {
            tsc_hz: 2_894_561_000,
            apic_hz: 200_000_000,
        });
        let query = |f, i| topology(2, platform, 1, f, i, [0x10; 4]);
        let [last, b, c, d] = query(HYPERVISOR, 0);
        assert_eq!(last, CLOCKS);
        assert_eq!([b, c, d].map(u32::to_le_bytes).concat(), b"KVMKVMKVM\0\0\0");
        assert_eq!(query(HYPERVISOR + 1, 0), [0; 4]);
        assert_eq!(query(CLOCKS, 0), [2_894_561, 200_000, 0, 0]);
        assert_eq!(query(7, 0), [0x10, 0x12, 0x10, 0x10]);
        assert_eq!(query(7, 1), [0x10; 4]);
        for leaf in [7, CLOCKS] {
            assert!(leaves(whp::abi::WHvProcessorVendorIntel, platform).contains(&leaf));
            assert!(!leaves(whp::abi::WHvProcessorVendorIntel, Platform::Direct).contains(&leaf));
        }
        // It reads as 0 and stays 0. All other accesses fault.
        assert_eq!(msr(TSC_ADJUST, None), Some(0));
        assert_eq!(msr(TSC_ADJUST, Some(0)), Some(0));
        assert_eq!(msr(TSC_ADJUST, Some(1)), None);
        assert_eq!(msr(AMD_HWCR, None), Some(0));
        assert_eq!(msr(AMD_HWCR, Some(0)), None);
        assert_eq!(msr(0xc001_0064, None), None);
    }
}
