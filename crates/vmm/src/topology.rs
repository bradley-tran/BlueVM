//! One package, no SMT. APIC IDs are WHP processor indices, including
//! when the last package ID range is only partially populated.
use whp::{
    Processor, Register64 as R, RegisterName, RegisterValue, abi::WHV_X64_CPUID_ACCESS_CONTEXT,
};

/// First hypervisor leaf. Its registers name BlueVM and the last such leaf.
const HYPERVISOR: u32 = 0x4000_0000;

pub fn leaves(vendor: whp::abi::WHV_PROCESSOR_VENDOR) -> &'static [u32] {
    // Leave reserved fields in the extended leaves alone on Intel.
    if vendor == whp::abi::WHvProcessorVendorIntel {
        &[1, 4, 0xb, 0x1f, HYPERVISOR]
    } else {
        &[
            1, 4, 0xb, 0x1f, HYPERVISOR, 0x80000008, 0x8000001d, 0x8000001e,
        ]
    }
}

fn topology(cpus: u32, id: u32, function: u32, index: u32, mut regs: [u32; 4]) -> [u32; 4] {
    let bits = cpus.next_power_of_two().ilog2();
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
        0xb | 0x1f => {
            return match index {
                0 => [0, 1, 1 << 8, id],
                1 => [bits, cpus, (2 << 8) | 1, id],
                _ => [0, 0, index & 255, id],
            };
        }
        HYPERVISOR => {
            let name = |i: usize| u32::from_le_bytes(b"BlueVMBlueVM"[i..i + 4].try_into().unwrap());
            return [HYPERVISOR, name(0), name(4), name(8)];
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
    ctx: &WHV_X64_CPUID_ACCESS_CONTEXT,
    next: u64,
) -> anyhow::Result<()> {
    let [a, b, c, d] = topology(
        cpus,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_package_without_smt() {
        for n in 1..=bluevm_core::MAX_CPUS {
            for id in 0..n {
                let query = |f, i| topology(n, id, f, i, [0; 4]);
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
        assert!(!leaves(whp::abi::WHvProcessorVendorIntel).contains(&0x80000008));
        assert!(leaves(whp::abi::WHvProcessorVendorAmd).contains(&0x80000008));
        let data = [0x21, 0x1234, 0x5678, 0x9876];
        assert_eq!(
            topology(4, 2, 4, 0, data),
            [0x21 | 3 << 26, data[1], data[2], data[3]]
        );
        for leaf in [4, 0x8000001d] {
            let l3 = topology(4, 2, leaf, 0, [0x63, 0, 0, 0]);
            assert_eq!((l3[0] >> 14) & 0xfff, 3);
            assert_eq!(topology(4, 2, leaf, 4, [0; 4]), [0; 4]);
        }
        assert_eq!(topology(4, 2, 7, 0, data), data);
        let [last, b, c, d] = topology(4, 2, HYPERVISOR, 0, data);
        assert_eq!(last, HYPERVISOR);
        assert_eq!([b, c, d].map(u32::to_le_bytes).concat(), b"BlueVMBlueVM");
        let v = topology(4, 2, 1, 0, [u32::MAX; 4]);
        assert_eq!(v, [u32::MAX, 0x0204ffff, !(1 << 21), u32::MAX]);
        assert_eq!(topology(1, 0, 1, 0, [u32::MAX; 4])[3], !(1 << 28));
    }
}
