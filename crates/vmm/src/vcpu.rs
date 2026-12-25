//! Save and restore of WHP virtual processors. Partition time must be frozen
//! and no vCPU may be running. The order follows OpenVMM's `virt_whp`.
use crate::topology::Clocks;
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use whp::{
    Partition, PartitionProperty, Processor, ProcessorFeatures, RegisterValue, abi::*,
    capabilities as caps,
};

const APIC_PAGE: usize = 1024;

/// Restored before the extended state and the local APIC.
const CORE: &[WHV_REGISTER_NAME] = &[
    WHvX64RegisterRax,
    WHvX64RegisterRcx,
    WHvX64RegisterRdx,
    WHvX64RegisterRbx,
    WHvX64RegisterRsp,
    WHvX64RegisterRbp,
    WHvX64RegisterRsi,
    WHvX64RegisterRdi,
    WHvX64RegisterR8,
    WHvX64RegisterR9,
    WHvX64RegisterR10,
    WHvX64RegisterR11,
    WHvX64RegisterR12,
    WHvX64RegisterR13,
    WHvX64RegisterR14,
    WHvX64RegisterR15,
    WHvX64RegisterRip,
    WHvX64RegisterRflags,
    WHvX64RegisterCs,
    WHvX64RegisterDs,
    WHvX64RegisterEs,
    WHvX64RegisterFs,
    WHvX64RegisterGs,
    WHvX64RegisterSs,
    WHvX64RegisterTr,
    WHvX64RegisterLdtr,
    WHvX64RegisterGdtr,
    WHvX64RegisterIdtr,
    WHvX64RegisterCr0,
    WHvX64RegisterCr2,
    WHvX64RegisterCr3,
    WHvX64RegisterCr4,
    WHvX64RegisterCr8,
    WHvX64RegisterEfer,
];
const ACTIVITY: &[WHV_REGISTER_NAME] = &[
    WHvRegisterInternalActivityState,
    WHvRegisterPendingInterruption,
    WHvRegisterInterruptState,
    WHvRegisterPendingEvent,
];
/// Restored after the local APIC.
const SYSTEM: &[WHV_REGISTER_NAME] = &[
    WHvX64RegisterXCr0,
    WHvX64RegisterMsrMtrrDefType,
    WHvX64RegisterMsrMtrrFix64k00000,
    WHvX64RegisterMsrMtrrFix16k80000,
    WHvX64RegisterMsrMtrrFix16kA0000,
    WHvX64RegisterMsrMtrrFix4kC0000,
    WHvX64RegisterMsrMtrrFix4kC8000,
    WHvX64RegisterMsrMtrrFix4kD0000,
    WHvX64RegisterMsrMtrrFix4kD8000,
    WHvX64RegisterMsrMtrrFix4kE0000,
    WHvX64RegisterMsrMtrrFix4kE8000,
    WHvX64RegisterMsrMtrrFix4kF0000,
    WHvX64RegisterMsrMtrrFix4kF8000,
    WHvX64RegisterPat,
    WHvX64RegisterKernelGsBase,
    WHvX64RegisterSysenterCs,
    WHvX64RegisterSysenterEip,
    WHvX64RegisterSysenterEsp,
    WHvX64RegisterStar,
    WHvX64RegisterLstar,
    WHvX64RegisterCstar,
    WHvX64RegisterSfmask,
    WHvX64RegisterDr0,
    WHvX64RegisterDr1,
    WHvX64RegisterDr2,
    WHvX64RegisterDr3,
    WHvX64RegisterDr6,
    WHvX64RegisterDr7,
    WHvX64RegisterTsc,
];
/// Only some hosts have these. Each one is probed when saving. The deadline
/// timer depends on both the APIC mode and the TSC, so it comes last.
const OPTIONAL: &[WHV_REGISTER_NAME] = &[
    WHvX64RegisterMsrMtrrPhysBase0,
    WHvX64RegisterMsrMtrrPhysMask0,
    WHvX64RegisterMsrMtrrPhysBase1,
    WHvX64RegisterMsrMtrrPhysMask1,
    WHvX64RegisterMsrMtrrPhysBase2,
    WHvX64RegisterMsrMtrrPhysMask2,
    WHvX64RegisterMsrMtrrPhysBase3,
    WHvX64RegisterMsrMtrrPhysMask3,
    WHvX64RegisterMsrMtrrPhysBase4,
    WHvX64RegisterMsrMtrrPhysMask4,
    WHvX64RegisterMsrMtrrPhysBase5,
    WHvX64RegisterMsrMtrrPhysMask5,
    WHvX64RegisterMsrMtrrPhysBase6,
    WHvX64RegisterMsrMtrrPhysMask6,
    WHvX64RegisterMsrMtrrPhysBase7,
    WHvX64RegisterMsrMtrrPhysMask7,
    WHvX64RegisterXss,
    WHvX64RegisterXfd,
    WHvX64RegisterXfdErr,
    WHvX64RegisterUCet,
    WHvX64RegisterSCet,
    WHvX64RegisterSsp,
    WHvX64RegisterPl0Ssp,
    WHvX64RegisterPl1Ssp,
    WHvX64RegisterPl2Ssp,
    WHvX64RegisterPl3Ssp,
    WHvX64RegisterInterruptSspTableAddr,
    WHvX64RegisterTscAux,
    WHvX64RegisterSpecCtrl,
    WHvX64RegisterTsxCtrl,
    WHvX64RegisterUnwaitControl,
    WHvX64RegisterTscDeadline,
];

/// Registers of the Hyper-V features.
const HYPER_V: &[WHV_REGISTER_NAME] = &[
    WHvRegisterVpAssistPage,
    WHvRegisterScontrol,
    WHvRegisterSiefp,
    WHvRegisterSimp,
    WHvRegisterSint0,
    WHvRegisterSint1,
    WHvRegisterSint2,
    WHvRegisterSint3,
    WHvRegisterSint4,
    WHvRegisterSint5,
    WHvRegisterSint6,
    WHvRegisterSint7,
    WHvRegisterSint8,
    WHvRegisterSint9,
    WHvRegisterSint10,
    WHvRegisterSint11,
    WHvRegisterSint12,
    WHvRegisterSint13,
    WHvRegisterSint14,
    WHvRegisterSint15,
];
/// The same for the whole partition. The guest's name comes first, because the
/// hypervisor ignores the hypercall page without it.
const PARTITION: &[WHV_REGISTER_NAME] = &[WHvRegisterGuestOsId, WHvX64RegisterHypercall];
/// Pages and timers behind those registers, in the order for restoring them.
const HYPER_V_STATE: [(WHV_VIRTUAL_PROCESSOR_STATE_TYPE, usize); 3] = [
    (WHvVirtualProcessorStateTypeSynicMessagePage, 4096),
    (WHvVirtualProcessorStateTypeSynicEventFlagPage, 4096),
    (WHvVirtualProcessorStateTypeSynicTimerState, 200),
];

const TIMERS: usize = 2;

/// A register's WHP name and the low and high halves of its value.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
struct Reg(u32, u64, u64);

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Vcpu {
    core: Vec<Reg>,
    activity: Vec<Reg>,
    xsave: Vec<u8>,
    apic_base: Vec<Reg>,
    apic: Vec<u8>,
    system: Vec<Reg>,
    optional: Vec<Reg>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    hyper_v: Option<HyperV>,
}

/// What Windows uses in addition.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct HyperV {
    registers: Vec<Reg>,
    state: Vec<Vec<u8>>,
}

/// Start timers again that may have expired after the vCPU stopped running, and
/// before the guest's time stopped. Their interrupts are neither in the state
/// of the timer nor in that of the local APIC. If the one that drives the clock
/// of Windows is missing, the guest stands still forever. One that comes twice
/// does no harm, because Windows looks at the time itself.
fn renew_timers(timers: &mut [u8], time: u64) {
    const ENABLED: u64 = 1 << 0;
    const PERIODIC: u64 = 1 << 1;
    /// Writing the time of expiration has enabled it.
    const AUTO_ENABLE: u64 = 1 << 3;
    /// Much more than the vCPUs need to stop, in units of 100 ns.
    const RECENTLY: u64 = 10_000_000;
    for timer in timers.as_chunks_mut::<40>().0 {
        let field = |at: usize| u64::from_le_bytes(timer[at..at + 8].try_into().unwrap());
        let (config, expiration) = (field(8), field(16));
        let expired = config & (ENABLED | PERIODIC | AUTO_ENABLE) == AUTO_ENABLE;
        if expired && expiration <= time && time - expiration < RECENTLY {
            timer[8..16].copy_from_slice(&(config | ENABLED).to_le_bytes());
        }
    }
}

impl HyperV {
    /// `time` is that of the partition, and stands still.
    fn save(vp: &Processor<'_>, time: u64) -> Result<Self> {
        let state = HYPER_V_STATE.map(|(kind, size)| {
            let mut data = vec![0; size];
            let len = vp.get_state(kind, &mut data)?;
            ensure!(len == size, "unexpected size {len} instead of {size}");
            Ok(data)
        });
        let mut state: Vec<_> = state
            .into_iter()
            .collect::<Result<_>>()
            .context("Hyper-V state")?;
        renew_timers(&mut state[TIMERS], time);
        Ok(Self {
            registers: read(vp, HYPER_V).context("Hyper-V registers")?,
            state,
        })
    }

    fn restore(&self, vp: &Processor<'_>) -> Result<()> {
        ensure!(
            self.registers.len() == HYPER_V.len()
                && self
                    .state
                    .iter()
                    .map(Vec::len)
                    .eq(HYPER_V_STATE.map(|(_, size)| size)),
            "incomplete Hyper-V state"
        );
        write(vp, HYPER_V, &self.registers).context("Hyper-V registers")?;
        for ((kind, _), data) in HYPER_V_STATE.iter().zip(&self.state) {
            vp.set_state(*kind, data).context("Hyper-V state")?;
        }
        Ok(())
    }
}

/// The Hyper-V features of the partition, and its clock.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Shared {
    /// Those that the guest knows.
    pub features: u64,
    registers: Vec<Reg>,
    /// In units of 100 ns.
    time: u64,
    /// Where the guest reads how to turn the TSC into that time.
    clock: Vec<Reg>,
}

impl Shared {
    pub fn save(partition: &Partition, features: u64) -> Result<Self> {
        let vp = partition.vp(0);
        Ok(Self {
            features,
            registers: read(&vp, PARTITION).context("Hyper-V registers")?,
            time: partition.reference_time().context("Hyper-V time")?,
            clock: read(&vp, &[WHvRegisterReferenceTsc]).context("Hyper-V clock")?,
        })
    }

    /// Before the vCPUs, whose timers depend on this.
    pub fn restore(&self, partition: &Partition) -> Result<()> {
        let vp = partition.vp(0);
        write(&vp, PARTITION, &self.registers).context("Hyper-V registers")?;
        partition
            .set_property(PartitionProperty::ReferenceTime(self.time))
            .context("Hyper-V time")?;
        write(&vp, &[WHvRegisterReferenceTsc], &self.clock).context("Hyper-V clock")
    }
}

fn read(vp: &Processor<'_>, names: &[WHV_REGISTER_NAME]) -> Result<Vec<Reg>, whp::WHvError> {
    let mut values = vec![0u128.as_abi(); names.len()];
    vp.get_registers(names, &mut values)?;
    Ok(names
        .iter()
        .zip(&values)
        .map(|(name, value)| {
            let v = u128::from_abi(value);
            Reg(name.0, v as u64, (v >> 64) as u64)
        })
        .collect())
}

/// Accept only the names this group can contain, so that a damaged file
/// cannot reach unrelated hypervisor registers.
fn write(vp: &Processor<'_>, allowed: &[WHV_REGISTER_NAME], regs: &[Reg]) -> Result<()> {
    let mut names = Vec::with_capacity(regs.len());
    let mut values = Vec::with_capacity(regs.len());
    for &Reg(name, low, high) in regs {
        let name = WHV_REGISTER_NAME(name);
        ensure!(allowed.contains(&name), "unknown register {:#x}", name.0);
        names.push(name);
        values.push((u128::from(low) | u128::from(high) << 64).as_abi());
    }
    vp.set_registers(&names, &values)?;
    Ok(())
}

impl Vcpu {
    fn save(vp: &Processor<'_>, shared: Option<&Shared>) -> Result<Self> {
        Ok(Self {
            hyper_v: shared
                .map(|shared| HyperV::save(vp, shared.time))
                .transpose()?,
            core: read(vp, CORE).context("registers")?,
            activity: read(vp, ACTIVITY).context("activity")?,
            xsave: vp.get_xsave().context("extended state")?,
            apic_base: read(vp, &[WHvX64RegisterApicBase]).context("APIC base")?,
            apic: vp.get_apic().context("local APIC")?.to_vec(),
            system: read(vp, SYSTEM).context("system registers")?,
            optional: OPTIONAL
                .iter()
                .filter_map(|&name| read(vp, &[name]).ok())
                .flatten()
                .collect(),
        })
    }

    fn restore(&self, vp: &Processor<'_>) -> Result<()> {
        ensure!(
            self.core.len() == CORE.len()
                && self.activity.len() == ACTIVITY.len()
                && self.system.len() == SYSTEM.len(),
            "incomplete processor state"
        );
        let apic: &[u8; APIC_PAGE] = self
            .apic
            .as_slice()
            .try_into()
            .context("bad local APIC size")?;
        write(vp, CORE, &self.core).context("registers")?;
        write(vp, ACTIVITY, &self.activity).context("activity")?;
        vp.set_xsave(&self.xsave).context("extended state")?;
        // The base selects the APIC mode. The page also holds a pending NMI.
        write(vp, &[WHvX64RegisterApicBase], &self.apic_base).context("APIC base")?;
        vp.set_apic(apic).context("local APIC")?;
        write(vp, SYSTEM, &self.system).context("system registers")?;
        for reg in &self.optional {
            write(vp, OPTIONAL, std::slice::from_ref(reg))
                .with_context(|| format!("register {:#x}", reg.0))?;
        }
        match &self.hyper_v {
            Some(state) => state.restore(vp),
            None => Ok(()),
        }
    }
}

#[cfg(test)]
impl Vcpu {
    pub fn diff(&self, other: &Self) -> Vec<String> {
        let regs = |v: &Self| {
            [&v.core, &v.activity, &v.apic_base, &v.system, &v.optional]
                .into_iter()
                .flatten()
                .copied()
                .collect::<Vec<_>>()
        };
        let mut lines: Vec<_> = regs(self)
            .iter()
            .zip(regs(other))
            .filter(|(a, b)| *a != b)
            .map(|(a, b)| format!("register {:#x}: {:#x}, now {:#x}", a.0, a.1, b.1))
            .collect();
        for (name, a, b) in [
            ("xsave", &self.xsave, &other.xsave),
            ("apic", &self.apic, &other.apic),
        ] {
            if a.len() != b.len() {
                lines.push(format!("{name} length: {}, now {}", a.len(), b.len()));
            }
            for (i, (a, b)) in a.iter().zip(b).enumerate().filter(|(_, (a, b))| a != b) {
                lines.push(format!("{name}[{i:#x}]: {a:#x}, now {b:#x}"));
            }
        }
        lines
    }
}

/// `shared` was saved before, if the guest has Hyper-V features.
pub fn save(partition: &Partition, cpus: u32, shared: Option<&Shared>) -> Result<Vec<Vcpu>> {
    (0..cpus)
        .map(|id| Vcpu::save(&partition.vp(id), shared).with_context(|| format!("save vCPU {id}")))
        .collect()
}

pub fn restore(partition: &Partition, cpus: u32, saved: &[Vcpu]) -> Result<()> {
    ensure!(saved.len() == cpus as usize, "vCPU count mismatch");
    for (id, vcpu) in (0..cpus).zip(saved) {
        vcpu.restore(&partition.vp(id))
            .with_context(|| format!("restore vCPU {id}"))?;
    }
    Ok(())
}

/// The host properties that a guest has already seen and cannot unlearn.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Host {
    vendor: u32,
    /// CPUID family, model and stepping.
    signature: u32,
    features: [u64; 2],
    xsave: u64,
    tsc_hz: u64,
    apic_hz: u64,
}

impl Host {
    pub fn current() -> Result<Self> {
        let features = caps::processor_features()?;
        Ok(Self {
            vendor: caps::processor_vendor()?.0 as u32,
            signature: std::arch::x86_64::__cpuid(1).eax,
            features: [features.bank0.0, features.bank1.0],
            xsave: caps::processor_xsave_features()?.0,
            tsc_hz: caps::processor_clock_frequency()?,
            apic_hz: caps::interrupt_clock_frequency()?,
        })
    }

    pub fn clocks(&self) -> Clocks {
        Clocks {
            tsc_hz: self.tsc_hz,
            apic_hz: self.apic_hz,
        }
    }

    /// Windows measures the TSC again at every boot, so allow a small error.
    /// An update can add processor features, but none may have disappeared.
    pub fn check(&self, now: &Self) -> Result<()> {
        ensure!(
            (self.vendor, self.signature) == (now.vendor, now.signature),
            "this PC has a different processor"
        );
        ensure!(
            self.xsave == now.xsave
                && self
                    .features
                    .iter()
                    .zip(now.features)
                    .all(|(a, b)| a & !b == 0),
            "Windows no longer offers the processor features that this VM uses"
        );
        ensure!(
            self.tsc_hz.abs_diff(now.tsc_hz) <= self.tsc_hz / 1000
                && self.apic_hz.abs_diff(now.apic_hz) <= self.apic_hz / 1000,
            "the processor clock frequency has changed"
        );
        Ok(())
    }

    /// The features to pin when Windows now offers more than the guest knows.
    pub fn pinned(&self, now: &Self) -> Option<ProcessorFeatures> {
        (self.features != now.features).then(|| {
            let mut features = ProcessorFeatures::default();
            features.bank0.0 = self.features[0];
            features.bank1.0 = self.features[1];
            features
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timers_that_just_expired_start_again() {
        const NOW: u64 = 50_000_000;
        let renewed = |config: u64, expiration: u64| {
            let mut timers = [0; 200];
            timers[48..56].copy_from_slice(&config.to_le_bytes());
            timers[56..64].copy_from_slice(&expiration.to_le_bytes());
            let before = timers;
            renew_timers(&mut timers, NOW);
            timers[48] = before[48];
            assert_eq!(timers, before);
            renew_timers(&mut timers, NOW);
            timers != before
        };
        assert!(renewed(0x30008, NOW));
        assert!(renewed(0x30008, NOW - 24_000));
        // It expired long ago, or still runs.
        assert!(!renewed(0x30008, NOW - 20_000_000));
        assert!(!renewed(0x30009, NOW + 1));
        assert!(!renewed(0x30009, NOW - 1));
        // Windows stopped it, or it repeats, or was never used.
        assert!(!renewed(0x30000, NOW - 1));
        assert!(!renewed(0x3000a, NOW - 1));
        assert!(!renewed(0, 0));
    }

    #[test]
    fn host_changes() {
        let saved = Host {
            vendor: 1,
            signature: 0x860f01,
            features: [0b0111, 0b01],
            xsave: 7,
            tsc_hz: 2_894_561_000,
            apic_hz: 200_000_000,
        };
        assert!(saved.check(&saved).is_ok() && saved.pinned(&saved).is_none());
        let updated = Host {
            features: [0b1111, 0b11],
            tsc_hz: 2_894_600_000,
            ..saved.clone()
        };
        saved.check(&updated).unwrap();
        let pinned = saved.pinned(&updated).unwrap();
        assert_eq!([pinned.bank0.0, pinned.bank1.0], saved.features);
        for other in [
            Host {
                signature: 1,
                ..saved.clone()
            },
            Host {
                features: [0b0011, 0b01],
                ..saved.clone()
            },
            Host {
                xsave: 3,
                ..saved.clone()
            },
            Host {
                tsc_hz: 2_900_000_000,
                ..saved.clone()
            },
        ] {
            assert!(saved.check(&other).is_err(), "{other:?}");
        }
    }
}
