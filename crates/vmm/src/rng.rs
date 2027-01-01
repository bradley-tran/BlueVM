//! Modern Virtio 1.0 entropy source (`1af4:1044`) backed by Windows `BCryptGenRandom`.
use crate::{
    ioapic::InterruptSink,
    machine::Ram,
    state::saved,
    virtio::{
        DRIVER_OK, DeviceSpec, FAILED, FEATURES_OK, NEEDS_RESET, PciCore, PciStep, Ring,
        VIRTIO_F_VERSION_1, VIRTIO_RING_F_INDIRECT_DESC,
    },
};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use windows_sys::Win32::Security::Cryptography::{
    BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom,
};

pub const SLOT: u8 = 9;
const MAX_QUEUE: u16 = 64;
const MAX_ENTROPY: usize = 64 << 10;
const NOTIFY: usize = 56;
const ISR: usize = 60;
const OFFERED: u64 = VIRTIO_F_VERSION_1 | VIRTIO_RING_F_INDIRECT_DESC;

type FillFn = Box<dyn FnMut(&mut [u8]) -> Result<()> + Send>;

fn host_fill(buf: &mut [u8]) -> Result<()> {
    if buf.is_empty() {
        return Ok(());
    }
    let len = u32::try_from(buf.len())?;
    // SAFETY: `buf` is a valid mutable slice of `len` bytes and passing NULL
    // with `BCRYPT_USE_SYSTEM_PREFERRED_RNG` uses the OS CSPRNG.
    let status = unsafe {
        BCryptGenRandom(
            std::ptr::null_mut(),
            buf.as_mut_ptr(),
            len,
            BCRYPT_USE_SYSTEM_PREFERRED_RNG,
        )
    };
    ensure!(status == 0, "BCryptGenRandom failed: {status:#x}");
    Ok(())
}

struct Transport {
    feature_select: u32,
    driver_select: u32,
    features: u64,
    status: u8,
    isr: u8,
    selected: u16,
    queue: Ring,
    fill: FillFn,
}

saved! {
    struct Fields of Transport {
        feature_select: u32,
        driver_select: u32,
        features: u64,
        status: u8,
        isr: u8,
        selected: u16,
    }
}

#[derive(Serialize, Deserialize)]
pub struct SavedRng {
    pci: PciCore,
    fields: Fields,
    queue: Ring,
}

impl Transport {
    fn new(fill: FillFn) -> Self {
        Self {
            feature_select: 0,
            driver_select: 0,
            features: 0,
            status: 0,
            isr: 0,
            selected: 0,
            queue: Ring::new(MAX_QUEUE),
            fill,
        }
    }

    fn reset(&mut self) {
        self.feature_select = 0;
        self.driver_select = 0;
        self.features = 0;
        self.status = 0;
        self.isr = 0;
        self.selected = 0;
        self.queue.reset();
    }

    fn enabled(&self) -> bool {
        self.status & (DRIVER_OK | FEATURES_OK | NEEDS_RESET | FAILED) == DRIVER_OK | FEATURES_OK
            && self.queue.enabled
    }

    fn process(&mut self, pci: &mut PciCore, ram: &Ram, sink: &dyn InterruptSink) -> Result<()> {
        if !self.enabled() {
            return Ok(());
        }
        let mut notify = false;
        let mut buf = Vec::new();
        for _ in 0..MAX_QUEUE {
            let Some(head) = self.queue.next_head(ram)? else {
                break;
            };
            let chain = self.queue.chain(ram, head, MAX_ENTROPY)?;
            ensure!(
                chain.readable_len() == 0 && !chain.descs.is_empty(),
                "virtio-rng expects writable descriptors only"
            );
            let want = chain.writable_len().min(MAX_ENTROPY);
            buf.resize(want, 0);
            (self.fill)(&mut buf)?;
            let written = chain.write_all(ram, &buf)?;
            notify |= self.queue.complete_sync(ram, head, written as u32)?;
        }
        if notify {
            pci.signal_queue(0, &mut self.isr, sink);
        }
        Ok(())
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
        if let Some(v) = write {
            match (off, width) {
                (0, 4) => self.feature_select = v,
                (8, 4) => self.driver_select = v,
                (12, 4) if self.driver_select < 2 && self.status & FEATURES_OK == 0 => {
                    let shift = 32 * self.driver_select;
                    let mask = OFFERED;
                    self.features = ((self.features & !(0xffff_ffffu64 << shift))
                        | (u64::from(v) << shift))
                        & mask;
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
                    if (self.features & VIRTIO_F_VERSION_1) == 0 {
                        self.status &= !(FEATURES_OK | DRIVER_OK);
                    }
                    if self.status & (DRIVER_OK | FEATURES_OK | NEEDS_RESET | FAILED)
                        == DRIVER_OK | FEATURES_OK
                    {
                        if !self.queue.enabled
                            && self.queue.desc != 0
                            && self.queue.avail != 0
                            && self.queue.used != 0
                        {
                            self.queue.enable(ram)?;
                        }
                        self.process(pci, ram, sink)?;
                    }
                }
                (22, 2) => self.selected = v as u16,
                (26, 2) if self.selected == 0 => {
                    pci.set_queue_vector(0, v as u16);
                }
                (NOTIFY, 2) if v == 0 => self.process(pci, ram, sink)?,
                _ if self.selected == 0 && !self.queue.enabled => match (off, width) {
                    (24, 2) => self.queue.size = v as u16,
                    (28, 2) if v == 1 => self.queue.enable(ram)?,
                    (32 | 36 | 40 | 44 | 48 | 52, 4) => {
                        let addr = match off {
                            32 | 36 => &mut self.queue.desc,
                            40 | 44 => &mut self.queue.avail,
                            _ => &mut self.queue.used,
                        };
                        let shift = 8 * (off % 8);
                        *addr = (*addr & !(0xffff_ffffu64 << shift)) | (u64::from(v) << shift);
                    }
                    _ => (),
                },
                _ => (),
            }
            return Ok(0);
        }
        let q = (self.selected == 0).then_some(&self.queue);
        Ok(match off {
            0 => self.feature_select,
            4 => {
                (OFFERED >> (32 * self.feature_select.min(1))) as u32
                    * u32::from(self.feature_select < 2)
            }
            8 => self.driver_select,
            12 if self.driver_select < 2 => (self.features >> (32 * self.driver_select)) as u32,
            16 => u32::from(pci.config_vector),
            18 => 1,
            20 => u32::from(self.status),
            22 => u32::from(self.selected),
            24 => q.map_or(0, |q| u32::from(q.size)),
            26 => {
                if self.selected == 0 {
                    u32::from(pci.queue_vectors[0])
                } else {
                    u32::from(crate::virtio::NO_VECTOR)
                }
            }
            28 => q.map_or(0, |q| u32::from(q.enabled)),
            30 => 0,
            32 | 36 | 40 | 44 | 48 | 52 => q.map_or(0, |q| {
                let addr = match off {
                    32 | 36 => q.desc,
                    40 | 44 => q.avail,
                    _ => q.used,
                };
                (addr >> (8 * (off % 8))) as u32
            }),
            ISR => u32::from(std::mem::take(&mut self.isr)),
            _ => 0,
        })
    }
}

pub struct Rng {
    pci: PciCore,
    state: Transport,
}

impl Rng {
    pub fn new() -> Self {
        Self::with_filler(Box::new(host_fill))
    }

    fn with_filler(fill: FillFn) -> Self {
        let pci = PciCore::new(DeviceSpec {
            slot: SLOT,
            device_id: 0x1044,
            subsystem_id: 0x0004,
            class: 0x10,
            subclass: 0x80,
            notify_off: NOTIFY,
            notify_len: 4,
            isr_off: ISR,
            device_off: 0,
            device_len: 0,
            num_queues: 1,
            num_vectors: 2,
        });
        Self {
            pci,
            state: Transport::new(fill),
        }
    }

    pub fn save(&self) -> SavedRng {
        SavedRng {
            pci: self.pci.clone(),
            fields: self.state.save_fields(),
            queue: self.state.queue,
        }
    }

    pub fn restore(&mut self, saved: SavedRng, ram: &Ram) -> Result<()> {
        self.pci.restore(saved.pci)?;
        self.state.load_fields(saved.fields);
        self.state.queue.restore(saved.queue, ram)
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

    pub fn mmio(&mut self, offset: u64, data: &mut [u8], write: bool, sink: &dyn InterruptSink) {
        self.pci.mmio(offset, data, write, sink);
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
                let value = self.io(ram, offset, len, data, sink);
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
        Self::io_inner(&mut self.pci, &mut self.state, ram, off, width, write, sink)
    }

    fn io_inner(
        pci: &mut PciCore,
        state: &mut Transport,
        ram: &Ram,
        off: usize,
        width: u8,
        write: Option<u32>,
        sink: &dyn InterruptSink,
    ) -> u32 {
        let result = state.access(pci, ram, off, width, write, sink);
        result.unwrap_or_else(|error| {
            tracing::warn!(%error, "disabling invalid virtio-rng queue");
            state.status |= NEEDS_RESET;
            pci.signal_config(&mut state.isr, sink);
            0
        })
    }

    #[cfg(test)]
    fn device_id(&self) -> u32 {
        crate::pci::extract(&self.pci.config, 0, 4)
    }
}

impl Default for Rng {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ioapic::{Msi, TestSink};
    use crate::virtio::MSIX_CAP_OFF;

    #[test]
    fn host_rng_and_msix_fill_descriptors() -> Result<()> {
        let ram = Ram::new(8 << 20)?;
        let sink = TestSink::new();
        let mut dev = Rng::new();
        assert_eq!(dev.device_id(), 0x1044_1af4);

        // Capability list omits DEVICE_CFG (4) and ends with MSI-X (0x11).
        let mut cap = dev.pci.config[52] as usize;
        let mut kinds = Vec::new();
        while cap != 0 {
            let id = dev.pci.config[cap];
            if id == 9 {
                kinds.push(dev.pci.config[cap + 3]);
            } else {
                kinds.push(id);
            }
            cap = dev.pci.config[cap + 1] as usize;
        }
        assert_eq!(kinds, vec![1, 2, 3, 5, 0x11]);

        // Enable MSI-X and map queue 0 -> vector 1.
        dev.pci(&ram, MSIX_CAP_OFF + 2, 2, Some(0x8000), &sink);
        dev.mmio(16, &mut 0xfee0_1000u64.to_le_bytes(), true, &sink);
        dev.mmio(24, &mut 0x4061u32.to_le_bytes(), true, &sink);
        dev.mmio(28, &mut 0u32.to_le_bytes(), true, &sink);

        // Negotiate Virtio 1.0 + configure queue 0.
        for (off, w, v) in [
            (20, 1, 3),
            (8, 4, 1),
            (12, 4, 1),
            (20, 1, 11),
            (22, 2, 0),
            (24, 2, 8),
            (26, 2, 1),
            (32, 4, 0x1000),
            (40, 4, 0x2000),
            (48, 4, 0x3000),
            (28, 2, 1),
            (20, 1, 15),
        ] {
            dev.io(&ram, off, w, Some(v), &sink);
        }

        ram.put(0x1000, &0x4000u64.to_le_bytes())?;
        ram.put(0x1008, &32u32.to_le_bytes())?;
        ram.put(0x100c, &2u16.to_le_bytes())?;
        ram.put(0x2004, &0u16.to_le_bytes())?;
        ram.store_index(0x2002, 1)?;
        dev.io(&ram, NOTIFY, 2, Some(0), &sink);

        assert_eq!(ram.load_index(0x3002)?, 1);
        assert_eq!(u32::from_le_bytes(ram.read(0x3008)?), 32);
        let entropy = ram.read::<32>(0x4000)?;
        assert_ne!(entropy, [0; 32]);
        assert_eq!(
            sink.take(),
            vec![Msi {
                address: 0xfee0_1000,
                data: 0x4061,
            }]
        );
        Ok(())
    }

    #[test]
    fn deterministic_fill_and_reject_readonly_desc() -> Result<()> {
        let ram = Ram::new(8 << 20)?;
        let sink = TestSink::new();
        let mut dev = Rng::with_filler(Box::new(|buf| {
            buf.fill(0x5a);
            Ok(())
        }));
        for (off, w, v) in [
            (20, 1, 3),
            (8, 4, 1),
            (12, 4, 1),
            (20, 1, 11),
            (22, 2, 0),
            (24, 2, 8),
            (32, 4, 0x1000),
            (40, 4, 0x2000),
            (48, 4, 0x3000),
            (28, 2, 1),
            (20, 1, 15),
        ] {
            dev.io(&ram, off, w, Some(v), &sink);
        }
        // Valid writable request triggers INTx fallback.
        ram.put(0x1000, &0x4000u64.to_le_bytes())?;
        ram.put(0x1008, &16u32.to_le_bytes())?;
        ram.put(0x100c, &2u16.to_le_bytes())?;
        ram.put(0x2004, &0u16.to_le_bytes())?;
        ram.store_index(0x2002, 1)?;
        dev.io(&ram, NOTIFY, 2, Some(0), &sink);
        assert_eq!(ram.read::<16>(0x4000)?, [0x5a; 16]);
        assert!(dev.intx_asserted());
        assert_eq!(dev.io(&ram, ISR, 1, None, &sink), 1);
        assert!(!dev.intx_asserted());

        // Read-only descriptor fails cleanly with NEEDS_RESET.
        ram.put(0x100c, &0u16.to_le_bytes())?;
        ram.put(0x2006, &0u16.to_le_bytes())?;
        ram.store_index(0x2002, 2)?;
        dev.io(&ram, NOTIFY, 2, Some(0), &sink);
        assert_ne!(dev.io(&ram, 20, 1, None, &sink) as u8 & NEEDS_RESET, 0);
        assert_eq!(dev.io(&ram, ISR, 1, None, &sink), 2);
        Ok(())
    }

    #[test]
    fn requests_continue_after_a_restore() -> Result<()> {
        let ram = Ram::new(8 << 20)?;
        let sink = TestSink::new();
        let new = || {
            Rng::with_filler(Box::new(|buf| {
                buf.fill(0x5a);
                Ok(())
            }))
        };
        let mut dev = new();
        for (off, w, v) in [
            (20, 1, 3),
            (8, 4, 1),
            (12, 4, 1),
            (20, 1, 11),
            (24, 2, 8),
            (32, 4, 0x1000),
            (40, 4, 0x2000),
            (48, 4, 0x3000),
            (28, 2, 1),
            (20, 1, 15),
        ] {
            dev.io(&ram, off, w, Some(v), &sink);
        }
        ram.put(0x1000, &0x4000u64.to_le_bytes())?;
        ram.put(0x1008, &16u32.to_le_bytes())?;
        ram.put(0x100c, &2u16.to_le_bytes())?;
        for index in 1..=3 {
            ram.put(0x4000, &[0; 16])?;
            ram.store_index(0x2002, index)?;
            dev.io(&ram, NOTIFY, 2, Some(0), &sink);
            assert_eq!(ram.read::<16>(0x4000)?, [0x5a; 16]);
            assert_eq!(ram.load_index(0x3002)?, index);
            let saved = dev.save();
            dev = new();
            dev.restore(crate::state::reload(saved), &ram)?;
            // The guest has not acknowledged the interrupt yet.
            assert!(dev.intx_asserted());
            assert_eq!(dev.io(&ram, ISR, 1, None, &sink), 1);
        }
        Ok(())
    }

    #[test]
    fn pre_driver_ok_notify_without_queue_enable_completes_on_driver_ok() -> Result<()> {
        let ram = Ram::new(8 << 20)?;
        let sink = TestSink::new();
        let mut dev = Rng::with_filler(Box::new(|buf| {
            buf.fill(0xa5);
            Ok(())
        }));
        for (off, w, v) in [
            (20, 1, 3),
            (8, 4, 1),
            (12, 4, 1),
            (20, 1, 11),
            (22, 2, 0),
            (24, 2, 8),
            (32, 4, 0x1000),
            (40, 4, 0x2000),
            (48, 4, 0x3000),
        ] {
            dev.io(&ram, off, w, Some(v), &sink);
        }
        ram.put(0x1000, &0x4000u64.to_le_bytes())?;
        ram.put(0x1008, &16u32.to_le_bytes())?;
        ram.put(0x100c, &2u16.to_le_bytes())?;
        ram.put(0x2004, &0u16.to_le_bytes())?;
        ram.store_index(0x2002, 1)?;
        // Kick before DRIVER_OK and without writing Q_ENABLE = 1.
        dev.io(&ram, NOTIFY, 2, Some(0), &sink);
        assert_eq!(ram.load_index(0x3002)?, 0);
        // Setting DRIVER_OK enables the configured queue and drains the request.
        dev.io(&ram, 20, 1, Some(15), &sink);
        assert_eq!(ram.read::<16>(0x4000)?, [0xa5; 16]);
        assert_eq!(ram.load_index(0x3002)?, 1);
        Ok(())
    }
}
