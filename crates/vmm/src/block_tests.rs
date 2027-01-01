use super::*;
use crate::ioapic::{Msi, TestSink};
use crate::storage::Stats;
use crate::virtio::MSIX_CAP_OFF;
use std::fs::File;
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::{thread, time::Duration};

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
            (24, 2, u32::from(MAX_QUEUE)),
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
    write_flush_read(false)
}

#[test]
fn requests_continue_after_a_restore() -> Result<()> {
    write_flush_read(true)
}

fn write_flush_read(suspend: bool) -> Result<()> {
    let file = tempfile::tempfile()?;
    file.set_len(8192)?;
    let copy = file.try_clone()?;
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

    // Submit a real FLUSH on a different queue before the read.
    let q1 = 0x14000;
    put_desc(&ram, q1, 0, 0x3200, 16, 1, 1)?;
    put_desc(&ram, q1, 1, 0x5200, 1, 2, 0)?;
    ram.put(0x3200, &4u32.to_le_bytes())?;
    ram.put(0x5200, &[0xff])?;
    ram.store_index(q1 + 0x1002, 1)?;
    dev.io(&ram, NOTIFY + 2, 2, Some(1), &sink);
    assert_eq!(ram.read::<1>(0x5200)?, [0]);
    assert_eq!(
        sink.take(),
        vec![Msi {
            address: 0xfee0_2000,
            data: 0x4052
        }]
    );

    if suspend {
        assert!(dev.idle());
        dev.sync()?;
        let saved = serde_json::to_vec(&dev.save())?;
        dev.close()?;
        let other = tempfile::tempfile()?;
        other.set_len(4096)?;
        let mut other = Block::new_sync(1, Disk::raw(other)?, false, 4);
        // A disk can grow after a snapshot, but it never shrinks.
        let error = other
            .restore(serde_json::from_slice(&saved)?, &ram)
            .unwrap_err();
        assert!(error.to_string().contains("disk mismatch"), "{error}");
        // Meanwhile the disk has grown, which the guest has to hear once it
        // can take interrupts again.
        copy.set_len(12288)?;
        dev = Block::new_sync(1, Disk::raw(copy)?, false, 4);
        dev.restore(serde_json::from_slice(&saved)?, &ram)?;
        assert!(sink.take().is_empty());
        dev.poll(&ram, &sink);
        let config = Msi {
            address: 0xfee0_0000,
            data: 0x4050,
        };
        assert_eq!(sink.take(), [config]);
        dev.poll(&ram, &sink);
        assert!(sink.take().is_empty());
        let capacity = dev.io(&ram, dev.state.device_off, 4, None, &sink);
        assert_eq!(capacity, 24);
    }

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
    let mut dev = Block::new(
        1,
        Disk::raw(file)?,
        false,
        FlushPolicy::Durable,
        2,
        Arc::new(|| {}),
    )?;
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

// Manually return completions to control saturation and reset races without
// depending on host scheduling.
fn paused_device(raw: bool) -> (Block, Receiver<Batch>, SyncSender<Batch>) {
    let (tx, commands) = sync_channel(CHANNEL_CAPACITY);
    let (completions, rx) = sync_channel(CHANNEL_CAPACITY);
    let backend = AsyncBackend {
        raw,
        cmd_tx: Some(tx),
        done_rx: rx,
        worker: None,
    };
    (
        Block::from_backend(1, 1 << 20, false, 4, Box::new(backend)),
        commands,
        completions,
    )
}

fn request(ram: &Ram, queue: u16, slot: u16, op: u32, sector: u64, len: u32) -> Result<u64> {
    let base = 0x10000 + u64::from(queue) * 0x4000;
    let index = u64::from(queue) * u64::from(MAX_QUEUE) + u64::from(slot);
    let table = 0x30000 + index * 128;
    let header = table + 65;
    let status = table + 100;
    let payload = 0x100000 + index * 512;
    ram.put(header, &op.to_le_bytes())?;
    ram.put(header + 8, &sector.to_le_bytes())?;
    ram.put(status, &[0xff])?;
    // Split the header in the middle of the sector number.
    put_desc(ram, base, slot, table, 64, 4, 0)?;
    put_desc(ram, table, 0, header, 11, 1, 1)?;
    put_desc(ram, table, 1, header + 11, 5, 1, 2)?;
    put_desc(ram, table, 2, payload, len, if op == 0 { 3 } else { 1 }, 3)?;
    put_desc(ram, table, 3, status, 1, 2, 0)?;
    if len == 512 && op == 1 {
        ram.put(payload, &[slot as u8 + 1; 512])?;
    }
    ram.put(base + 0x1004 + u64::from(slot) * 2, &slot.to_le_bytes())?;
    ram.store_index(base + 0x1002, slot + 1)?;
    Ok(status)
}

#[test]
fn merged_writes_preserve_order_and_per_request_errors() -> Result<()> {
    let (mut dev, commands, completions) = paused_device(true);
    let ram = Ram::new(8 << 20)?;
    let sink = TestSink::new();
    setup_blk(&mut dev, &ram, &sink, 1, true);
    let mut status = Vec::new();
    for (i, sector) in [2, 3, 3, 4, 8].into_iter().enumerate() {
        status.push(request(&ram, 0, i as u16, 1, sector, 512)?);
    }
    dev.io(&ram, NOTIFY, 2, Some(0), &sink);
    let mut batch = commands.try_recv()?;
    assert_eq!(batch.requests.len(), 5);
    assert!(commands.try_recv().is_err());
    assert!(sink.take().is_empty());
    // The worker must not read any of the payload from the guest again.
    ram.put(0x100000, &[0; 2560])?;
    let mut disk = vec![0; 8192];
    let mut stats = Stats::default();
    batch.write_runs(&mut stats, |offset, data| {
        let start = offset as usize;
        if offset == 1536 {
            disk[start..start + 512].copy_from_slice(&data[..512]);
            return Err(std::io::Error::from(std::io::ErrorKind::StorageFull).into());
        }
        disk[start..start + data.len()].copy_from_slice(data);
        Ok(())
    });
    assert_eq!((stats.host_writes, stats.merged), (3, 2));
    assert_eq!(&disk[1024..1536], &[1; 512]);
    assert_eq!(&disk[1536..2048], &[3; 512]);
    assert_eq!(&disk[4096..4608], &[5; 512]);
    completions.try_send(batch).unwrap();
    dev.poll(&ram, &sink);
    assert_eq!(ram.load_index(0x12002)?, 5);
    for (i, (addr, expected)) in status.into_iter().zip([0, 0, 1, 1, 0]).enumerate() {
        assert_eq!(ram.read::<1>(addr)?, [expected]);
        assert_eq!(
            ram.read::<4>(0x12004 + i as u64 * 8)?,
            (i as u32).to_le_bytes()
        );
    }
    assert_eq!(sink.take().len(), 1);
    Ok(())
}

#[test]
fn batch_boundaries_and_malformed_requests() -> Result<()> {
    let ram = Ram::new(8 << 20)?;
    let sink = TestSink::new();
    let (mut dev, commands, completions) = paused_device(true);
    setup_blk(&mut dev, &ram, &sink, 1, false);
    let mut status = Vec::new();
    for (i, (op, sector, len)) in [
        (1, 0, 512),
        (1, 1, 512),
        (4, 0, 0),
        (1, 0, 512),
        (0, 0, 512),
        (1, 0, 513),
        (1, u64::MAX, 512),
        (1, 0, 512),
        (1, 1, 1 << 20),
        (1, 2, MAX_IO as u32),
        (1, 3, 512),
    ]
    .into_iter()
    .enumerate()
    {
        status.push(request(&ram, 0, i as u16, op, sector, len)?);
    }
    dev.io(&ram, NOTIFY, 2, Some(0), &sink);
    let file = tempfile::tempfile()?;
    file.set_len(8 << 20)?;
    let disk = Disk::raw(file)?;
    let mut stats = Stats::default();
    let mut sizes = Vec::new();
    while let Ok(mut batch) = commands.try_recv() {
        sizes.push(batch.data.len());
        batch.execute(&disk, false, FlushPolicy::Durable, &mut stats);
        completions.try_send(batch).unwrap();
    }
    assert_eq!(
        sizes,
        [1024, 0, 512, 512, 0, 0, 512, BATCH_BYTES, MAX_IO, 512]
    );
    assert_eq!(stats.flushes, 1);
    dev.poll(&ram, &sink);
    assert_eq!(ram.read::<512>(0x100000 + 4 * 512)?, [4; 512]);
    for (i, addr) in status.into_iter().enumerate() {
        assert_eq!(ram.read::<1>(addr)?, [u8::from(i == 5 || i == 6)]);
    }
    disk.close()
}

#[test]
fn saturated_device_resumes_in_kick_order_and_ignores_stale_completions() -> Result<()> {
    let (mut dev, commands, completions) = paused_device(true);
    let ram = Ram::new(8 << 20)?;
    let sink = TestSink::new();
    setup_blk(&mut dev, &ram, &sink, 4, false);
    for queue in 0..2 {
        for i in 0..MAX_QUEUE {
            request(&ram, queue, i, 1, i.into(), 512)?;
        }
        dev.io(&ram, NOTIFY, 2, Some(queue.into()), &sink);
    }
    assert_eq!(dev.state.in_flight, CHANNEL_CAPACITY);
    let flush = request(&ram, 3, 0, 4, 0, 0)?;
    dev.io(&ram, NOTIFY, 2, Some(3), &sink);
    let write = request(&ram, 2, 0, 1, 0, 512)?;
    dev.io(&ram, NOTIFY, 2, Some(2), &sink);
    assert_eq!(dev.state.queues[2].ring.last, 0);
    assert_eq!(dev.state.queues[3].ring.last, 0);
    let mut full = 0;
    while let Ok(batch) = commands.try_recv() {
        assert_eq!(batch.requests.len(), BATCH_COUNT);
        completions.try_send(batch).unwrap();
        full += 1;
    }
    assert_eq!(full, CHANNEL_CAPACITY / BATCH_COUNT);
    dev.poll(&ram, &sink);
    assert_eq!(dev.state.in_flight, 2);
    for q in [3, 2] {
        let batch = commands.try_recv()?;
        assert_eq!(batch.queue, q);
        completions.try_send(batch).unwrap();
    }
    dev.io(&ram, 20, 1, Some(0), &sink);
    assert_eq!(dev.state.in_flight, 2);
    dev.poll(&ram, &sink);
    assert_eq!((dev.state.in_flight, dev.state.payload_bytes), (0, 0));
    assert_eq!(ram.read::<1>(flush)?, [0xff]);
    assert_eq!(ram.read::<1>(write)?, [0xff]);
    Ok(())
}

#[test]
fn byte_limit_and_unbatched_layer_writes() -> Result<()> {
    let (mut dev, commands, completions) = paused_device(false);
    let ram = Ram::new(8 << 20)?;
    let sink = TestSink::new();
    setup_blk(&mut dev, &ram, &sink, 1, false);
    for i in 0..17 {
        request(&ram, 0, i, 1, 0, MAX_IO as u32)?;
    }
    dev.io(&ram, NOTIFY, 2, Some(0), &sink);
    assert_eq!(dev.state.payload_bytes, IN_FLIGHT_BYTES);
    assert_eq!(dev.state.queues[0].ring.last, 16);
    completions.try_send(commands.try_recv()?).unwrap();
    dev.poll(&ram, &sink);
    assert_eq!(dev.state.payload_bytes, IN_FLIGHT_BYTES);
    assert_eq!(dev.state.queues[0].ring.last, 17);
    while let Ok(batch) = commands.try_recv() {
        completions.try_send(batch).unwrap();
    }
    dev.poll(&ram, &sink);
    assert_eq!(dev.state.payload_bytes, 0);
    assert!(dev.state.pool.is_empty());
    for i in 17..19 {
        request(&ram, 0, i, 1, i.into(), 512)?;
    }
    dev.io(&ram, NOTIFY, 2, Some(0), &sink);
    assert_eq!(commands.try_iter().count(), 2);
    Ok(())
}

#[test]
fn worker_flushes_a_batch_before_cross_queue_read() -> Result<()> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let file = tempfile::tempfile()?;
    file.set_len(8192)?;
    let verify = file.try_clone()?;
    let wakes = Arc::new(AtomicUsize::new(0));
    let worker_wakes = wakes.clone();
    let mut dev = Block::new(
        1,
        Disk::raw(file)?,
        false,
        FlushPolicy::Durable,
        3,
        Arc::new(move || {
            worker_wakes.fetch_add(1, Ordering::Relaxed);
        }),
    )?;
    let ram = Ram::new(8 << 20)?;
    let sink = TestSink::new();
    setup_blk(&mut dev, &ram, &sink, 3, true);
    let first = request(&ram, 0, 0, 1, 0, 512)?;
    let second = request(&ram, 0, 1, 1, 1, 512)?;
    let flush = request(&ram, 1, 0, 4, 0, 0)?;
    let read = request(&ram, 2, 0, 0, 0, 1024)?;
    for q in 0..3 {
        dev.io(&ram, NOTIFY + 2 * q, 2, Some(q as u32), &sink);
    }
    let start = std::time::Instant::now();
    while dev.state.in_flight != 0 {
        assert!(start.elapsed() < std::time::Duration::from_secs(5));
        dev.poll(&ram, &sink);
        thread::yield_now();
    }
    dev.close()?;
    assert_eq!(wakes.load(Ordering::Relaxed), 3);
    for status in [first, second, flush, read] {
        assert_eq!(ram.read::<1>(status)?, [0]);
    }
    let expected = [[1u8; 512], [2; 512]].concat();
    assert_eq!(ram.read::<1024>(0x120000)?.as_slice(), expected);
    let mut persisted = [0; 1024];
    Disk::raw(verify)?.read_at(0, &mut persisted)?;
    assert_eq!(persisted.as_slice(), expected);
    Ok(())
}

#[test]
fn close_drains_full_worker_without_polling() -> Result<()> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let file = tempfile::tempfile()?;
    file.set_len(1 << 20)?;
    let verify = file.try_clone()?;
    let wakes = Arc::new(AtomicUsize::new(0));
    let count = wakes.clone();
    let mut backend = AsyncBackend::spawn(
        Disk::raw(file)?,
        false,
        FlushPolicy::Durable,
        Arc::new(move || {
            count.fetch_add(1, Ordering::Relaxed);
        }),
    )?;
    // The last completion fills the channel. Closing must never wait for a
    // vCPU to consume it, or discard commands already in the input channel.
    for i in 0..CHANNEL_CAPACITY {
        let mut batch = Batch::new();
        batch.op = Op::Write;
        batch.data = vec![i as u8; 512];
        batch.requests.push(Request {
            head: 0,
            chain: DescChain { descs: vec![] },
            offset: (i * 512) as u64,
            len: 512,
            span: 0,
            status: 0,
            more: false,
        });
        backend.submit(batch)?;
    }
    Box::new(backend).close()?;
    assert_eq!(wakes.load(Ordering::Relaxed), CHANNEL_CAPACITY);
    let disk = Disk::raw(verify)?;
    let mut data = [0; 512];
    for i in 0..CHANNEL_CAPACITY {
        disk.read_at((i * 512) as u64, &mut data)?;
        assert_eq!(data, [i as u8; 512]);
    }
    Ok(())
}

#[test]
fn only_the_installer_policy_defers_a_flush() -> Result<()> {
    let file = tempfile::tempfile()?;
    file.set_len(512)?;
    let disk = Disk::raw(file)?;
    for (policy, flushes, deferred) in [(FlushPolicy::Durable, 1, 0), (FlushPolicy::Deferred, 0, 1)]
    {
        let mut stats = Stats::default();
        let mut batch = Batch::new();
        batch.op = Op::Flush;
        batch.requests.push(Request {
            head: 0,
            chain: DescChain { descs: vec![] },
            offset: 0,
            len: 0,
            span: 0,
            status: 0,
            more: false,
        });
        batch.execute(&disk, false, policy, &mut stats);
        assert_eq!(batch.requests[0].status, 0);
        assert_eq!((stats.flushes, stats.deferred), (flushes, deferred));
        assert_eq!(stats.owed, policy == FlushPolicy::Deferred);
    }
    Ok(())
}

/// Submit a discard (11) or write-zeroes (13) request and return its status.
fn span(dev: &mut Block, ram: &Ram, slot: u16, op: u32, at: u64, count: u32, flags: u32) -> u8 {
    let sink = TestSink::new();
    let status = request(ram, 0, slot, op, 0, 16).unwrap();
    let payload = 0x100000 + u64::from(slot) * 512;
    ram.put(payload, &at.to_le_bytes()).unwrap();
    ram.put(payload + 8, &count.to_le_bytes()).unwrap();
    ram.put(payload + 12, &flags.to_le_bytes()).unwrap();
    dev.io(ram, NOTIFY, 2, Some(0), &sink);
    ram.read::<1>(status).unwrap()[0]
}

#[test]
fn guests_can_discard_and_zero_ranges() -> Result<()> {
    const CAPACITY: u64 = 1 << 30;
    let dir = tempfile::tempdir()?;
    let raw = || File::options().read(true).open(dir.path().join("disk.raw"));
    let ram = Ram::new(8 << 20)?;
    let sink = TestSink::new();
    let disk = Disk::create_sparse(dir.path(), 1)?;
    disk.write_at(0, &[7; 256 << 10])?;
    let mut dev = Block::new_sync(1, disk, false, 1);
    setup_blk(&mut dev, &ram, &sink, 1, true);
    let config = dev.state.device_off;
    for (at, value) in [(36, MAX_SPAN), (40, 1), (44, 128), (48, MAX_SPAN), (52, 1)] {
        assert_eq!(dev.io(&ram, config + at, 4, None, &sink), value);
    }
    assert_eq!(dev.io(&ram, config + 56, 1, None, &sink), 1);
    let sectors = CAPACITY / 512;
    for (slot, (op, at, count, flags, expected)) in [
        (13, 128, 1, 0, 0),
        (13, 130, 1, 1, 0),
        (13, sectors - 8, 8, 0, 0),
        (11, 0, 0, 0, 0),
        // The unmap flag is reserved for zeroing, and others are undefined.
        (11, 0, 8, 1, S_UNSUPP),
        (13, 0, 8, 2, S_UNSUPP),
        (11, sectors - 7, 8, 0, S_IOERR),
        (13, sectors - 7, 8, 0, S_IOERR),
        (13, u64::MAX, 8, 0, S_IOERR),
        (11, 0, MAX_SPAN + 1, 0, S_IOERR),
        // Not a sparse file handle that BlueVM opened, so nothing is lost.
        (11, 0, 8, 0, 0),
    ]
    .into_iter()
    .enumerate()
    {
        let status = span(&mut dev, &ram, slot as u16, op, at, count, flags);
        assert_eq!(status, expected, "request {slot}");
    }
    // Several ranges in one request were never offered.
    let status = request(&ram, 0, 11, 11, 0, 32)?;
    dev.io(&ram, NOTIFY, 2, Some(0), &sink);
    assert_eq!(ram.read::<1>(status)?, [S_IOERR]);
    dev.close()?;
    let mut data = vec![0; 256 << 10];
    Disk::raw(raw()?)?.read_at(0, &mut data)?;
    for (i, sector) in data.as_chunks::<512>().0.iter().enumerate() {
        let value = if matches!(i, 128 | 130) { 0 } else { 7 };
        assert_eq!(sector, &[value; 512], "sector {i}");
    }

    let mut dev = Block::new_sync(2, Disk::raw(raw()?)?, true, 1);
    setup_blk(&mut dev, &ram, &sink, 1, true);
    assert_eq!(
        dev.state.offered & (VIRTIO_BLK_F_DISCARD | VIRTIO_BLK_F_WRITE_ZEROES),
        0
    );
    let config = dev.state.device_off;
    assert_eq!(dev.io(&ram, config + 36, 4, None, &sink), 0);
    for (slot, op) in [(0, 11), (1, 13)] {
        assert_eq!(span(&mut dev, &ram, slot, op, 0, 8, 0), S_IOERR);
    }
    dev.close()
}

#[test]
fn zeroing_keeps_its_place_between_writes() -> Result<()> {
    let (mut dev, commands, _completions) = paused_device(true);
    let ram = Ram::new(8 << 20)?;
    let sink = TestSink::new();
    setup_blk(&mut dev, &ram, &sink, 1, true);
    for (slot, op) in [(0, 1), (1, 1), (2, 13), (3, 1), (4, 11)] {
        request(&ram, 0, slot, op, 0, if op == 1 { 512 } else { 16 })?;
        if op != 1 {
            let payload = 0x100000 + u64::from(slot) * 512;
            ram.put(payload, &0u64.to_le_bytes())?;
            ram.put(payload + 8, &8u64.to_le_bytes())?;
        }
    }
    dev.io(&ram, NOTIFY, 2, Some(0), &sink);
    let batches: Vec<_> = commands
        .try_iter()
        .map(|b| {
            (
                b.op as u8,
                b.requests.len(),
                b.data.len(),
                b.requests[0].span,
            )
        })
        .collect();
    let (write, zero, discard) = (Op::Write as u8, Op::WriteZeroes as u8, Op::Discard as u8);
    assert_eq!(
        batches,
        [
            (write, 2, 1024, 0),
            (zero, 1, 0, 4096),
            (write, 1, 512, 0),
            (discard, 1, 0, 4096),
        ]
    );
    Ok(())
}

/// As for a snapshot of a running VM. The guest does not notice the change.
#[test]
fn disk_can_be_exchanged_between_requests() -> Result<()> {
    let ram = Ram::new(8 << 20)?;
    let sink = TestSink::new();
    let (first, second) = (tempfile::tempfile()?, tempfile::tempfile()?);
    for file in [&first, &second] {
        file.set_len(1 << 20)?;
    }
    let mut dev = Block::new_sync(1, Disk::raw(first.try_clone()?)?, false, 1);
    setup_blk(&mut dev, &ram, &sink, 1, true);
    let write = |dev: &mut Block, slot: u16| -> Result<u8> {
        // Writes the number of the request, from 1.
        let status = request(&ram, 0, slot, 1, 0, 512)?;
        ram.store_index(0x11002, slot + 1)?;
        dev.io(&ram, NOTIFY, 2, Some(0), &sink);
        for _ in 0..1000 {
            dev.poll(&ram, &sink);
            if ram.read::<1>(status)? != [0xff] {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        Ok(ram.read::<1>(status)?[0])
    };
    let start = |file: &File| -> Result<u8> {
        let mut start = [9];
        std::os::windows::fs::FileExt::seek_read(file, &mut start, 0)?;
        Ok(start[0])
    };
    assert_eq!(write(&mut dev, 0)?, 0);
    assert_eq!((start(&first)?, start(&second)?), (1, 0));
    dev.detach()?;
    assert!(dev.detach().is_err());
    dev.attach(
        Disk::raw(second.try_clone()?)?,
        FlushPolicy::Durable,
        Arc::new(|| {}),
    )?;
    first.set_len(0)?;
    first.set_len(1 << 20)?;
    assert_eq!(write(&mut dev, 1)?, 0);
    assert_eq!((start(&first)?, start(&second)?), (0, 2));

    dev.detach()?;
    second.set_len(2 << 20)?;
    let disk = Disk::raw(second)?;
    assert!(
        dev.attach(disk, FlushPolicy::Durable, Arc::new(|| {}))
            .is_err()
    );
    dev.close()
}

/// Announce the descriptors of slot 0 as the next request of queue 0.
fn large_request(ram: &Ram, op: u32, sector: u64, payload: &[(u64, usize)]) -> Result<()> {
    let base = 0x10000;
    let count = payload.len() as u16;
    ram.put(0x3000, &op.to_le_bytes())?;
    ram.put(0x3008, &sector.to_le_bytes())?;
    ram.put(0x5000, &[0xff])?;
    put_desc(ram, base, 0, 0x3000, 16, 1, 1)?;
    for (i, &(addr, len)) in (1..).zip(payload) {
        let flags = if op == 0 { 3 } else { 1 };
        put_desc(ram, base, i, addr, len as u32, flags, i + 1)?;
    }
    put_desc(ram, base, count + 1, 0x5000, 1, 2, 0)?;
    let index = ram.load_index(base + 0x1002)?;
    ram.put(base + 0x1004 + 2 * u64::from(index), &0u16.to_le_bytes())?;
    ram.store_index(base + 0x1002, index + 1)
}

#[test]
fn large_requests_are_split() -> Result<()> {
    const LEN: usize = 2 * MAX_IO + 4096;
    let file = tempfile::tempfile()?;
    file.set_len(16 << 20)?;
    let ram = Ram::new(32 << 20)?;
    let sink = TestSink::new();
    let mut dev = Block::new_sync(1, Disk::raw(file)?, false, 1);
    setup_blk(&mut dev, &ram, &sink, 1, false);
    // The descriptors do not end where the parts do.
    let first = MAX_IO + 700;
    let data: Vec<u8> = (0..LEN / 4)
        .flat_map(|i| (i as u32).wrapping_mul(0x9e37_79b9).to_le_bytes())
        .collect();
    ram.put(0x10_0000, &data[..first])?;
    ram.put(0xc0_0000, &data[first..])?;
    large_request(&ram, 1, 5, &[(0x10_0000, first), (0xc0_0000, LEN - first)])?;
    dev.io(&ram, NOTIFY, 2, Some(0), &sink);
    assert_eq!(ram.read::<1>(0x5000)?, [0]);
    assert_eq!(ram.load_index(0x12002)?, 1);
    assert_eq!(ram.read::<4>(0x12008)?, 1u32.to_le_bytes());

    large_request(&ram, 0, 5, &[(0x120_0000, 900), (0x130_0000, LEN - 900)])?;
    dev.io(&ram, NOTIFY, 2, Some(0), &sink);
    assert_eq!(ram.read::<1>(0x5000)?, [0]);
    assert_eq!(ram.load_index(0x12002)?, 2);
    assert_eq!(ram.read::<4>(0x12010)?, (LEN as u32 + 1).to_le_bytes());
    let mut copy = vec![0; LEN];
    ram.get(0x120_0000, &mut copy[..900])?;
    ram.get(0x130_0000, &mut copy[900..])?;
    assert!(copy == data);
    assert!(dev.idle());
    dev.close()
}

#[test]
fn large_request_waits_for_all_parts_and_keeps_the_first_error() -> Result<()> {
    let (mut dev, commands, completions) = paused_device(true);
    let ram = Ram::new(32 << 20)?;
    let sink = TestSink::new();
    setup_blk(&mut dev, &ram, &sink, 1, false);
    // 20 parts into the same memory: more than may be in flight.
    large_request(&ram, 0, 0, &[(0x100_0000, 16 << 20); 5])?;
    dev.io(&ram, NOTIFY, 2, Some(0), &sink);
    assert_eq!(dev.state.payload_bytes, IN_FLIGHT_BYTES);
    let mut parts = 0;
    while let Ok(mut batch) = commands.try_recv() {
        assert_eq!(batch.requests[0].offset, (parts * MAX_IO) as u64);
        assert_eq!(batch.requests[0].more, parts < 19);
        if parts == 3 {
            batch.requests[0].status = S_IOERR;
        }
        assert!(!dev.idle());
        assert_eq!(ram.load_index(0x12002)?, 0);
        completions.try_send(batch).unwrap();
        dev.poll(&ram, &sink);
        parts += 1;
    }
    assert_eq!(parts, 20);
    assert!(dev.idle());
    assert_eq!(ram.load_index(0x12002)?, 1);
    assert_eq!(ram.read::<1>(0x5000)?, [S_IOERR]);

    // A reset forgets the parts that were not submitted, and later errors.
    large_request(&ram, 0, 0, &[(0x100_0000, 16 << 20); 5])?;
    dev.io(&ram, NOTIFY, 2, Some(0), &sink);
    dev.io(&ram, 20, 1, Some(0), &sink);
    setup_blk(&mut dev, &ram, &sink, 1, false);
    while let Ok(batch) = commands.try_recv() {
        completions.try_send(batch).unwrap();
        dev.poll(&ram, &sink);
    }
    assert!(dev.idle() && dev.state.parts.is_empty());
    assert_eq!(ram.load_index(0x12002)?, 1);
    Ok(())
}

#[test]
fn size_max_at_least_1_mib_and_matches_device_config() -> Result<()> {
    let file = tempfile::tempfile()?;
    file.set_len(8192)?;
    let ram = Ram::new(2 << 20)?;
    let sink = TestSink::new();
    let mut dev = Block::new_sync(1, Disk::raw(file)?, false, 1);
    const { assert!(SIZE_MAX >= 1 << 20) };
    let cfg_size_max = dev.io(&ram, dev.state.device_off + 8, 4, None, &sink);
    assert_eq!(cfg_size_max, SIZE_MAX);
    Ok(())
}
