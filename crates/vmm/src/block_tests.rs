use super::*;
use crate::{pci::Function, queue::PAGE};

fn descriptor(ram: &Ram, index: u16, data: u64, len: u32, flags: u16, next: u16) -> Result<()> {
    let base = PAGE + u64::from(index) * 16;
    ram.put(base, &data.to_le_bytes())?;
    ram.put(base + 8, &len.to_le_bytes())?;
    ram.put(base + 12, &flags.to_le_bytes())?;
    ram.put(base + 14, &next.to_le_bytes())
}

#[test]
fn virtqueue_write_flush_read_and_interrupt() -> Result<()> {
    let file = tempfile::tempfile()?;
    file.set_len(4096)?;
    let mut block = Function::block(Disk::raw(file)?, false);
    let ram = Ram::new(8 << 20)?;
    block.io(&ram, 8, 4, Some(1))?;
    let avail = PAGE + u64::from(Q) * 16;
    descriptor(&ram, 0, 0x3000, 16, 1, 1)?;
    descriptor(&ram, 1, 0x4000, 512, 1, 2)?;
    descriptor(&ram, 2, 0x5000, 1, 2, 0)?;
    ram.put(0x3000, &1u32.to_le_bytes())?;
    ram.put(0x3008, &7u64.to_le_bytes())?;
    ram.put(0x4000, &[42; 512])?;
    ram.put(0x5000, &[0xff])?;
    ram.put(avail + 2, &1u16.to_le_bytes())?;
    block.io(&ram, 16, 2, Some(0))?;
    assert_eq!(ram.read::<1>(0x5000)?, [0]);
    assert_eq!(block.io(&ram, 19, 1, None)?, 1);
    assert_eq!(block.io(&ram, 19, 1, None)?, 0);
    assert_eq!(u16::from_le_bytes(ram.read(2 * PAGE + 2)?), 1);
    ram.put(0x3000, &4u32.to_le_bytes())?;
    descriptor(&ram, 0, 0x3000, 16, 1, 2)?;
    ram.put(avail + 2, &2u16.to_le_bytes())?;
    block.io(&ram, 16, 2, Some(0))?;
    descriptor(&ram, 0, 0x3000, 16, 1, 1)?;
    descriptor(&ram, 1, 0x4000, 512, 3, 2)?;
    ram.put(0x3000, &0u32.to_le_bytes())?;
    ram.put(0x4000, &[0; 512])?;
    ram.put(avail + 2, &3u16.to_le_bytes())?;
    block.io(&ram, 16, 2, Some(0))?;
    assert_eq!(ram.read::<512>(0x4000)?, [42; 512]);
    assert_eq!(u32::from_le_bytes(ram.read(2 * PAGE + 24)?), 513);
    Ok(())
}

#[test]
fn maximum_advertised_read_leaves_room_for_header_and_status() -> Result<()> {
    let ram = Ram::new(8 << 20)?;
    for ro in [true, false] {
        let file = tempfile::tempfile()?;
        file.set_len(MAX_IO as u64)?;
        let mut block = Function::block(Disk::raw(file)?, ro);
        let flags = block.io(&ram, 0, 4, None)?;
        assert_eq!(flags & 6, 6);
        block.io(&ram, 4, 4, Some(flags))?;
        assert_eq!(block.io(&ram, 28, 4, None)?, SIZE_MAX);
        assert_eq!(block.io(&ram, 32, 4, None)?, SEG_MAX);
        block.io(&ram, 8, 4, Some(1))?;
        descriptor(&ram, 0, 0x3000, 16, 1, 1)?;
        for i in 0..SEG_MAX as u16 {
            descriptor(
                &ram,
                i + 1,
                0x5000 + u64::from(i) * u64::from(SIZE_MAX),
                SIZE_MAX,
                3,
                i + 2,
            )?;
        }
        descriptor(&ram, SEG_MAX as u16 + 1, 0x4000, 1, 2, 0)?;
        ram.put(0x4000, &[0xff])?;
        let avail = PAGE + u64::from(Q) * 16;
        ram.put(avail + 2, &1u16.to_le_bytes())?;
        block.io(&ram, 16, 2, Some(0))?;
        assert_eq!(ram.read::<1>(0x4000)?, [0]);
        assert_eq!(
            u32::from_le_bytes(ram.read(2 * PAGE + 8)?),
            MAX_IO as u32 + 1
        );
    }
    Ok(())
}

#[test]
fn reject_invalid_io_and_cycles() -> Result<()> {
    let file = tempfile::tempfile()?;
    file.set_len(512)?;
    let mut block = Block::new(Disk::raw(file)?, true);
    let ram = Ram::new(8 << 20)?;
    let chain = [
        Desc {
            addr: 0x3000,
            len: 16,
            write: false,
        },
        Desc {
            addr: 0x4000,
            len: 512,
            write: false,
        },
    ];
    ram.put(0x3000, &1u32.to_le_bytes())?;
    assert!(block.request(&ram, &chain).is_err());
    block.ro = false;
    ram.put(0x3008, &u64::MAX.to_le_bytes())?;
    assert!(block.request(&ram, &chain).is_err());
    let mut q = Queue { pfn: 1, last: 0 };
    ram.put(PAGE + u64::from(Q) * 16 + 2, &1u16.to_le_bytes())?;
    descriptor(&ram, 0, 0x3000, 16, 1, 0)?;
    assert!(block.process(&ram, &mut q).is_err());
    Ok(())
}
