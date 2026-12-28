use super::*;
use crate::ioapic::{Msi, TestSink};
use crate::virtio::MSIX_CAP_OFF;

fn put_desc(
    ram: &Ram,
    base: u64,
    index: u16,
    addr: u64,
    len: u32,
    flags: u16,
    next: u16,
) -> Result<()> {
    let ptr = base + u64::from(index) * 16;
    ram.put(ptr, &addr.to_le_bytes())?;
    ram.put(ptr + 8, &len.to_le_bytes())?;
    ram.put(ptr + 12, &flags.to_le_bytes())?;
    ram.put(ptr + 14, &next.to_le_bytes())
}

fn setup_blk(
    dev: &mut Block,
    ram: &Ram,
    sink: &dyn InterruptSink,
    num_queues: u16,
    enable_msix: bool,
) {
    if enable_msix {
        dev.pci(ram, MSIX_CAP_OFF + 2, 2, Some(0x8000), sink);
        for vec in 0..=num_queues {
            let base = u64::from(vec) * 16;
            let addr = 0xfee0_0000u64 | (u64::from(vec) << 12);
            let data = 0x4050u32 + u32::from(vec);
            dev.mmio(base, &mut addr.to_le_bytes(), true, sink);
            dev.mmio(base + 8, &mut data.to_le_bytes(), true, sink);
            dev.mmio(base + 12, &mut 0u32.to_le_bytes(), true, sink);
        }
    }
    let f_lo = dev.io(ram, 4, 4, None, sink);
    dev.io(ram, 0, 4, Some(1), sink);
    let f_hi = dev.io(ram, 4, 4, None, sink);
    for (off, w, v) in [
        (20, 1, 3),
        (8, 4, 0),
        (12, 4, f_lo),
        (8, 4, 1),
        (12, 4, f_hi),
        (20, 1, 11),
    ] {
        dev.io(ram, off, w, Some(v), sink);
    }
    if enable_msix {
        dev.io(ram, 16, 2, Some(0), sink);
    }
    for q in 0..num_queues {
        let base = 0x10000 + u64::from(q) * 0x4000;
        for (off, w, v) in [
            (22, 2, u32::from(q)),
            (24, 2, 16),
            (32, 4, base as u32),
            (40, 4, (base + 0x1000) as u32),
            (48, 4, (base + 0x2000) as u32),
            (28, 2, 1),
        ] {
            dev.io(ram, off, w, Some(v), sink);
        }
        if enable_msix {
            dev.io(ram, 26, 2, Some(u32::from(q + 1)), sink);
        }
    }
    dev.io(ram, 20, 1, Some(15), sink);
}

#[test]
fn multiqueue_msix_write_flush_read() -> Result<()> {
    let file = tempfile::tempfile()?;
    file.set_len(8192)?;
    let ram = Ram::new(8 << 20)?;
    let sink = TestSink::new();
    let mut dev = Block::new_sync(1, Disk::raw(file)?, false, 4);

    assert_eq!(dev.pci(&ram, 0, 4, None, &sink), 0x1042_1af4);
    assert_eq!(dev.io(&ram, 18, 2, None, &sink), 4);
    assert_eq!(dev.io(&ram, dev.state.device_off + 34, 2, None, &sink), 4);
    setup_blk(&mut dev, &ram, &sink, 4, true);

    // Write on queue 2 -> expects MSI-X vector 3 (APIC ID 3, vector 0x53).
    let q2 = 0x10000 + 2 * 0x4000;
    put_desc(&ram, q2, 0, 0x3000, 16, 1, 1)?;
    put_desc(&ram, q2, 1, 0x4000, 512, 1, 2)?;
    put_desc(&ram, q2, 2, 0x5000, 1, 2, 0)?;
    ram.put(0x3000, &1u32.to_le_bytes())?;
    ram.put(0x3008, &7u64.to_le_bytes())?;
    ram.put(0x4000, &[42; 512])?;
    ram.put(0x5000, &[0xff])?;
    ram.put(q2 + 0x1004, &0u16.to_le_bytes())?;
    ram.store_index(q2 + 0x1002, 1)?;
    dev.io(&ram, NOTIFY + 4, 2, Some(2), &sink);
    assert_eq!(ram.read::<1>(0x5000)?, [0]);
    assert_eq!(
        sink.take(),
        vec![Msi {
            address: 0xfee0_3000,
            data: 0x4053,
        }]
    );

    // Read on queue 0 -> expects MSI-X vector 1 (APIC ID 1, vector 0x51).
    let q0 = 0x10000;
    put_desc(&ram, q0, 0, 0x3100, 16, 1, 1)?;
    put_desc(&ram, q0, 1, 0x4200, 512, 3, 2)?;
    put_desc(&ram, q0, 2, 0x5100, 1, 2, 0)?;
    ram.put(0x3100, &0u32.to_le_bytes())?;
    ram.put(0x3108, &7u64.to_le_bytes())?;
    ram.put(0x4200, &[0; 512])?;
    ram.put(0x5100, &[0xff])?;
    ram.put(q0 + 0x1004, &0u16.to_le_bytes())?;
    ram.store_index(q0 + 0x1002, 1)?;
    dev.io(&ram, NOTIFY, 2, Some(0), &sink);
    assert_eq!(ram.read::<1>(0x5100)?, [0]);
    assert_eq!(ram.read::<512>(0x4200)?, [42; 512]);
    assert_eq!(
        sink.take(),
        vec![Msi {
            address: 0xfee0_1000,
            data: 0x4051,
        }]
    );
    dev.close()
}

#[test]
fn async_worker_indirect_and_any_layout() -> Result<()> {
    let file = tempfile::tempfile()?;
    file.set_len(MAX_IO as u64)?;
    let ram = Ram::new(8 << 20)?;
    let sink = TestSink::new();
    let mut dev = Block::new(1, Disk::raw(file)?, false, 2, Arc::new(|| {}))?;
    setup_blk(&mut dev, &ram, &sink, 2, false);

    // Combined header + write payload in a single readable descriptor via indirect table.
    let q0 = 0x10000;
    let ind = 0x30000;
    put_desc(&ram, ind, 0, 0x40000, 16 + 512, 1, 1)?;
    put_desc(&ram, ind, 1, 0x41000, 1, 2, 0)?;
    put_desc(&ram, q0, 0, ind, 32, 4, 0)?; // VRING_DESC_F_INDIRECT
    let mut req = vec![0u8; 16 + 512];
    req[..4].copy_from_slice(&1u32.to_le_bytes());
    req[8..16].copy_from_slice(&3u64.to_le_bytes());
    req[16..].fill(0xcd);
    ram.put(0x40000, &req)?;
    ram.put(0x41000, &[0xff])?;
    ram.put(q0 + 0x1004, &0u16.to_le_bytes())?;
    ram.store_index(q0 + 0x1002, 1)?;
    dev.io(&ram, NOTIFY, 2, Some(0), &sink);

    let start = std::time::Instant::now();
    while !dev.intx_asserted() {
        assert!(start.elapsed() < std::time::Duration::from_secs(5));
        dev.poll(&ram, &sink);
        thread::sleep(std::time::Duration::from_millis(1));
    }
    assert_eq!(ram.read::<1>(0x41000)?, [0]);
    assert_eq!(dev.io(&ram, dev.state.isr_off, 1, None, &sink), 1);

    // Read back using a single writable descriptor containing data + status.
    put_desc(&ram, q0, 0, 0x40000, 16, 1, 1)?;
    put_desc(&ram, q0, 1, 0x42000, 513, 2, 0)?;
    ram.put(0x40000, &0u32.to_le_bytes())?;
    ram.put(0x42000 + 512, &[0xff])?;
    ram.put(q0 + 0x1004 + 2, &0u16.to_le_bytes())?;
    ram.store_index(q0 + 0x1002, 2)?;
    dev.io(&ram, NOTIFY, 2, Some(0), &sink);
    let start = std::time::Instant::now();
    while !dev.intx_asserted() {
        assert!(start.elapsed() < std::time::Duration::from_secs(5));
        dev.poll(&ram, &sink);
        thread::sleep(std::time::Duration::from_millis(1));
    }
    assert_eq!(ram.read::<512>(0x42000)?, [0xcd; 512]);
    assert_eq!(ram.read::<1>(0x42000 + 512)?, [0]);
    dev.close()
}

#[test]
fn readonly_rejects_write_cleanly() -> Result<()> {
    let file = tempfile::tempfile()?;
    file.set_len(4096)?;
    let ram = Ram::new(8 << 20)?;
    let sink = TestSink::new();
    let mut dev = Block::new_sync(2, Disk::raw(file)?, true, 1);
    setup_blk(&mut dev, &ram, &sink, 1, false);
    let q0 = 0x10000;
    put_desc(&ram, q0, 0, 0x3000, 16, 1, 1)?;
    put_desc(&ram, q0, 1, 0x4000, 512, 1, 2)?;
    put_desc(&ram, q0, 2, 0x5000, 1, 2, 0)?;
    ram.put(0x3000, &1u32.to_le_bytes())?;
    ram.put(0x5000, &[0xff])?;
    ram.put(q0 + 0x1004, &0u16.to_le_bytes())?;
    ram.store_index(q0 + 0x1002, 1)?;
    dev.io(&ram, NOTIFY, 2, Some(0), &sink);
    assert_eq!(ram.read::<1>(0x5000)?, [1]);
    dev.close()
}
