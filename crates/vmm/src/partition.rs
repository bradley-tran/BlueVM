//! Partition tables: where the guest's file systems are, and how its root takes
//! over the new space of a disk that has grown.
use anyhow::{Context, Result, bail, ensure};
use bluevm_core::{Disk, Uuid};

const SECTOR: u64 = 512;
/// Partitions that BlueVM moves start on this boundary, in sectors (1 MiB).
const ALIGN: u64 = 2048;
/// A swap partition's first page holds its size, UUID and signature.
const PAGE: usize = 4096;
/// Disks grow by whole GiB, and a file system can leave out a short end.
const SLACK: u64 = 256 << 20;
const PROTECTIVE: u8 = 0xee;
/// MBR type of a partition for a Linux file system.
const LINUX: u8 = 0x83;
/// MBR types of partitions that hold logical partitions.
const EXTENDED: [u8; 3] = [0x05, 0x0f, 0x85];
/// MBR types of FAT and LVM, where a `/boot` can be as well.
const OTHERS: [u8; 5] = [0x0b, 0x0c, 0x0e, 0xef, 0x8e];
/// Linux numbers fewer logical partitions than this.
const MAX_LOGICAL: usize = 128;

#[cfg(test)]
#[path = "partition_tests.rs"]
mod tests;

pub fn u32_at(d: &[u8], i: usize) -> u32 {
    u32::from_le_bytes(d[i..i + 4].try_into().unwrap())
}
fn u64_at(d: &[u8], i: usize) -> u64 {
    u64::from_le_bytes(d[i..i + 8].try_into().unwrap())
}
fn put(d: &mut [u8], i: usize, value: u64) {
    d[i..i + 8].copy_from_slice(&value.to_le_bytes());
}

/// A used entry of the partition table, in sectors.
#[derive(Clone, Copy)]
struct Slot {
    index: usize,
    /// MBR type. GPT entries have none.
    kind: Option<u8>,
    start: u64,
    len: u64,
}
impl Slot {
    fn end(&self) -> u64 {
        self.start + self.len
    }
}

struct Gpt {
    header: [u8; SECTOR as usize],
    entries: Vec<u8>,
}
impl Gpt {
    fn read(disk: &Disk, at: u64) -> Result<Option<Self>> {
        let mut header = [0; SECTOR as usize];
        disk.read_at(at * SECTOR, &mut header)?;
        if &header[..8] != b"EFI PART" {
            return Ok(None);
        }
        let start = u64_at(&header, 72);
        let (count, size) = (u32_at(&header, 80) as usize, u32_at(&header, 84) as usize);
        ensure!(
            start < disk.capacity() / SECTOR
                && (1..=1024).contains(&count)
                && (128..=1024).contains(&size),
            "invalid GPT"
        );
        let mut entries = vec![0; count * size];
        disk.read_at(start * SECTOR, &mut entries)?;
        Ok(Some(Self { header, entries }))
    }

    fn entry_size(&self) -> usize {
        u32_at(&self.header, 84) as usize
    }

    /// Sectors that one copy of the entries takes.
    fn sectors(&self) -> u64 {
        (self.entries.len() as u64).div_ceil(SECTOR)
    }

    fn checksum(&self) -> Option<u32> {
        let size = u32_at(&self.header, 12) as usize;
        let mut header = self.header.get(..size).filter(|h| h.len() >= 92)?.to_vec();
        header[16..20].fill(0);
        Some(crc32fast::hash(&header))
    }

    /// Whether this copy is complete and was written for this sector.
    fn is_valid(&self, at: u64) -> bool {
        self.checksum() == Some(u32_at(&self.header, 16))
            && u32_at(&self.header, 88) == crc32fast::hash(&self.entries)
            && u64_at(&self.header, 24) == at
    }

    /// Point the header to its place, its entries and the other copy.
    fn sign(&mut self, at: u64, entries: u64, other: u64) {
        for (i, value) in [(24, at), (32, other), (72, entries)] {
            put(&mut self.header, i, value);
        }
        let entries = crc32fast::hash(&self.entries);
        self.header[88..92].copy_from_slice(&entries.to_le_bytes());
        let sum = self.checksum().unwrap_or_default();
        self.header[16..20].copy_from_slice(&sum.to_le_bytes());
    }
}

struct Table {
    mbr: [u8; SECTOR as usize],
    gpt: Option<Gpt>,
}
impl Table {
    fn read(disk: &Disk) -> Result<Option<Self>> {
        let Some(mbr) = Self::mbr(disk)? else {
            return Ok(None);
        };
        let gpt = Gpt::read(disk, 1)?;
        Ok(Some(Self { mbr, gpt }))
    }

    fn mbr(disk: &Disk) -> Result<Option<[u8; SECTOR as usize]>> {
        let mut mbr = [0; SECTOR as usize];
        disk.read_at(0, &mut mbr)?;
        Ok((mbr[510..] == [0x55, 0xaa]).then_some(mbr))
    }

    fn mbr_slots(mbr: &[u8]) -> Vec<Slot> {
        let entries = mbr[446..510].as_chunks::<16>().0.iter().enumerate();
        entries
            .filter(|(_, e)| e[4] != 0)
            .map(|(index, e)| Slot {
                index,
                kind: Some(e[4]),
                start: u32_at(e, 8).into(),
                len: u32_at(e, 12).into(),
            })
            .collect()
    }

    /// Whether the MBR only reserves the disk for a GPT.
    fn is_protective(mbr: &[u8]) -> bool {
        matches!(
            Self::mbr_slots(mbr)[..],
            [Slot {
                kind: Some(PROTECTIVE),
                start: 1,
                ..
            }]
        )
    }

    fn slots(&self, sectors: u64) -> Result<Vec<Slot>> {
        let Some(gpt) = &self.gpt else {
            return Ok(Self::mbr_slots(&self.mbr));
        };
        let mut slots = Vec::new();
        for (index, entry) in gpt.entries.chunks_exact(gpt.entry_size()).enumerate() {
            if entry[..16] == [0; 16] {
                continue;
            }
            let (first, last) = (u64_at(entry, 32), u64_at(entry, 40));
            ensure!(
                first > 0 && first <= last && last < sectors,
                "GPT outside disk"
            );
            slots.push(Slot {
                index,
                kind: None,
                start: first,
                len: last - first + 1,
            });
        }
        Ok(slots)
    }

    /// The sectors that partitions can use on a disk of this size, if the table
    /// is intact and one that BlueVM can rewrite.
    fn usable(&self, sectors: u64) -> Option<std::ops::Range<u64>> {
        let Some(gpt) = &self.gpt else {
            return Some(1..sectors.min(1 << 32));
        };
        let first = 2 + gpt.sectors();
        let intact = Self::is_protective(&self.mbr)
            && gpt.is_valid(1)
            && u64_at(&gpt.header, 72) == 2
            && u64_at(&gpt.header, 40) >= first
            && gpt.entries.len().is_multiple_of(SECTOR as usize);
        // The last sector holds the other header, after its entries.
        intact.then_some(first..sectors.checked_sub(1 + gpt.sectors())?)
    }

    fn set(&mut self, slot: &Slot, start: u64, end: u64) {
        if let Some(gpt) = &mut self.gpt {
            let at = slot.index * gpt.entry_size();
            put(&mut gpt.entries, at + 32, start);
            put(&mut gpt.entries, at + 40, end - 1);
            return;
        }
        let entry = &mut self.mbr[446 + slot.index * 16..][..16];
        // Cylinders, heads and sectors end at 8 GiB. This stands for "beyond".
        const BEYOND: [u8; 3] = [0xfe, 0xff, 0xff];
        if start != slot.start {
            entry[1..4].copy_from_slice(&BEYOND);
        }
        entry[5..8].copy_from_slice(&BEYOND);
        entry[8..12].copy_from_slice(&(start as u32).to_le_bytes());
        entry[12..16].copy_from_slice(&((end - start) as u32).to_le_bytes());
    }

    /// Writes that store this table on a disk of this size. A crash between or
    /// during them leaves either table, or a GPT that `restore` can repair.
    fn write(mut self, sectors: u64) -> Vec<Step> {
        let mut steps = Vec::new();
        let mut table = self.mbr.to_vec();
        if let Some(gpt) = &mut self.gpt {
            let last = sectors - 1;
            let entries = last - gpt.sectors();
            put(&mut gpt.header, 48, entries - 1);
            gpt.sign(last, entries, 1);
            let backup = [&gpt.entries[..], &gpt.header].concat();
            steps.push(Step::Write(entries * SECTOR, backup));
            gpt.sign(1, 2, last);
            for entry in table[446..510].as_chunks_mut::<16>().0 {
                if entry[4] == PROTECTIVE {
                    entry[12..].copy_from_slice(&(last.min(u32::MAX.into()) as u32).to_le_bytes());
                }
            }
            table.extend_from_slice(&gpt.header);
            table.extend_from_slice(&gpt.entries);
        }
        steps.extend([Step::Flush, Step::Write(0, table), Step::Flush]);
        steps
    }
}

/// A partition that can hold a `/boot`, in bytes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Partition {
    pub start: u64,
    pub len: u64,
    /// Meant for a Linux file system, as far as the table tells.
    pub linux: bool,
}

/// The partitions that can hold a `/boot`. Logical ones come last.
pub fn partitions(disk: &Disk) -> Result<Vec<Partition>> {
    let sectors = disk.capacity() / SECTOR;
    let Some(table) = Table::read(disk)? else {
        return Ok(Vec::new());
    };
    let slots = table.slots(sectors)?;
    let wanted = |slot: &Slot| {
        slot.kind
            .is_none_or(|kind| kind == LINUX || OTHERS.contains(&kind))
    };
    let mut found = Vec::new();
    for slot in slots.iter().filter(|slot| wanted(slot)) {
        let inside = slot.start > 0 && slot.end() <= sectors;
        let linux = slot.kind.is_none_or(|kind| kind == LINUX);
        ensure!(inside || !linux, "MBR outside disk");
        if inside {
            found.push(*slot);
        }
    }
    for slot in &slots {
        if slot.kind.is_some_and(|kind| EXTENDED.contains(&kind)) && slot.end() <= sectors {
            match logical(disk, slot) {
                Ok(more) => found.extend(more.into_iter().filter(wanted)),
                Err(e) => tracing::warn!("skipping logical partitions: {e:#}"),
            }
        }
    }
    let partition = |slot: Slot| Partition {
        start: slot.start * SECTOR,
        len: slot.len * SECTOR,
        linux: slot.kind.is_none_or(|kind| kind == LINUX),
    };
    Ok(found.into_iter().map(partition).collect())
}

/// Logical partitions form a chain: each table holds one of them, relative to
/// itself, and the place of the next table, relative to the extended partition.
fn logical(disk: &Disk, extended: &Slot) -> Result<Vec<Slot>> {
    let mut found = Vec::new();
    let mut tables = vec![extended.start];
    while let Some(&at) = tables.last() {
        let mut table = [0; SECTOR as usize];
        disk.read_at(at * SECTOR, &mut table)?;
        if table[510..] != [0x55, 0xaa] {
            break;
        }
        let mut next = None;
        for slot in Table::mbr_slots(&table) {
            if slot.kind.is_some_and(|kind| EXTENDED.contains(&kind)) {
                next = next.or(Some(extended.start + slot.start));
            } else {
                let start = at + slot.start;
                if slot.start > 0 && start + slot.len <= extended.end() {
                    found.push(Slot { start, ..slot });
                }
            }
        }
        match next {
            Some(next)
                if next < extended.end()
                    && !tables.contains(&next)
                    && tables.len() < MAX_LOGICAL =>
            {
                tables.push(next);
            }
            _ => break,
        }
    }
    Ok(found)
}

/// The UUID and size in bytes of a file system that Linux can grow in use.
fn file_system(disk: &Disk, slot: &Slot) -> Result<Option<(Uuid, u64)>> {
    let mut d = vec![0; 0x10200];
    if slot.len * SECTOR < d.len() as u64 {
        return Ok(None);
    }
    disk.read_at(slot.start * SECTOR, &mut d)?;
    let uuid = |at: usize| Uuid::from_bytes(d[at..at + 16].try_into().unwrap());
    let (ext4, btrfs) = (&d[1024..], &d[0x10000..]);
    Ok(if ext4[56..58] == [0x53, 0xef] {
        // Larger file systems store the high half of the block count.
        let wide = u32_at(ext4, 96) & 0x80 != 0;
        let high = if wide { u32_at(ext4, 0x150) } else { 0 };
        let blocks = u64::from(high) << 32 | u64::from(u32_at(ext4, 4));
        let size = 1024u64.checked_shl(u32_at(ext4, 24)).unwrap_or(0);
        Some((uuid(1024 + 104), blocks.saturating_mul(size)))
    } else if &btrfs[64..72] == b"_BHRfS_M" {
        let devices = u64_at(btrfs, 0x88);
        (devices == 1).then(|| (uuid(0x10020), u64_at(btrfs, 0x70)))
    } else if &d[..4] == b"XFSB" {
        let size = u32::from_be_bytes(d[4..8].try_into()?);
        let blocks = u64::from_be_bytes(d[8..16].try_into()?);
        Some((uuid(32), blocks.saturating_mul(size.into())))
    } else {
        None
    })
}

/// One change to the disk. They only work in order.
pub enum Step {
    Write(u64, Vec<u8>),
    Flush,
    Discard(u64, u64),
}
impl Step {
    pub fn apply(&self, disk: &Disk) -> Result<()> {
        match self {
            Self::Write(at, data) => disk.write_at(*at, data),
            Self::Flush => disk.flush(),
            Self::Discard(at, len) => disk.discard(*at, *len),
        }
    }
}

/// What the guest's root needs to use the whole disk.
pub enum Plan {
    /// Nothing. The file system fills its partition, and that fills the disk.
    Done,
    /// The guest grows its file system, because only it can do that in use.
    Guest,
    /// The guest's memory is in the swap partition, which has to stay in place.
    Hibernated,
    /// The partitions change first.
    Change(Vec<Step>),
}

/// Find out how the root named by these kernel arguments can use the whole
/// disk. An error explains a layout that BlueVM leaves alone.
pub fn plan(disk: &Disk, args: &str) -> Result<Plan> {
    let sectors = disk.capacity() / SECTOR;
    let mut table = Table::read(disk)?.context("it has no partition table")?;
    let usable = table
        .usable(sectors)
        .context("its partition table is damaged or has an unusual format")?;
    let mut slots = table.slots(sectors)?;
    slots.sort_by_key(|slot| slot.start);
    ensure!(
        slots.first().is_some_and(|slot| slot.start >= usable.start)
            && slots
                .iter()
                .all(|slot| slot.len > 0 && slot.end() <= usable.end)
            && slots.windows(2).all(|pair| pair[0].end() <= pair[1].start),
        "its partitions overlap or lie outside the disk"
    );

    let id = args
        .split_whitespace()
        .filter_map(|arg| arg.strip_prefix("root="))
        .next_back()
        .and_then(|root| root.trim_matches('"').strip_prefix("UUID="))
        .and_then(|id| Uuid::parse_str(id).ok())
        .context("the guest does not start its root file system by UUID")?;
    let mut found = Vec::new();
    for (i, slot) in slots.iter().enumerate() {
        if slot.kind.is_none_or(|kind| kind == LINUX)
            && let Some((uuid, size)) = file_system(disk, slot)?
            && uuid == id
        {
            found.push((i, size));
        }
    }
    let [(i, size)] = found[..] else {
        bail!("its root is not on a single ext4, Btrfs or XFS partition");
    };
    let root = slots[i];

    let mut steps = Vec::new();
    let (end, gained) = match slots[i + 1..] {
        [] => {
            let end = usable.end / ALIGN * ALIGN;
            (end, end.saturating_sub(root.end()))
        }
        [swap] if swap.len * SECTOR >= PAGE as u64 => {
            let mut page = vec![0; PAGE];
            disk.read_at(swap.start * SECTOR, &mut page)?;
            match &page[PAGE - 10..] {
                b"SWAPSPACE2" => (),
                b"S1SUSPEND\0" => return Ok(Plan::Hibernated),
                _ => bail!("a partition other than swap follows the root partition"),
            }
            // Swap keeps its size and its header, so the guest still finds it.
            // The rest of its contents means nothing while the guest is off.
            let start = (usable.end - swap.len) / ALIGN * ALIGN;
            table.set(&swap, start, start + swap.len);
            steps.push(Step::Write(start * SECTOR, page));
            (start, start.saturating_sub(swap.start))
        }
        _ => bail!("other partitions follow the root partition"),
    };
    if gained < ALIGN {
        let missing = (root.len * SECTOR).saturating_sub(size);
        return Ok(if missing < SLACK {
            Plan::Done
        } else {
            Plan::Guest
        });
    }
    table.set(&root, root.start, end);
    steps.extend(table.write(sectors));
    if let [swap] = slots[i + 1..] {
        // Its old place is free now, except for a header that moved into it.
        let header = end + PAGE as u64 / SECTOR;
        for (from, to) in [(swap.start, swap.end().min(end)), (header, swap.end())] {
            if from < to {
                steps.push(Step::Discard(from * SECTOR, (to - from) * SECTOR));
            }
        }
    }
    Ok(Plan::Change(steps))
}

/// Repair a GPT whose first copy was cut off while the root was extended. The
/// second copy is written before it, at the new end of the disk.
pub fn restore(disk: &Disk) -> Result<()> {
    let last = disk.capacity() / SECTOR - 1;
    let Some(mbr) = Table::mbr(disk)?.filter(|mbr| Table::is_protective(mbr)) else {
        return Ok(());
    };
    let valid = |at| {
        let gpt = Gpt::read(disk, at).ok().flatten();
        gpt.filter(|gpt| gpt.is_valid(at))
    };
    if valid(1).is_none()
        && let Some(gpt) = valid(last)
    {
        tracing::warn!("restoring the partition table from its second copy");
        let table = Table {
            mbr,
            gpt: Some(gpt),
        };
        for step in table.write(last + 1) {
            step.apply(disk)?;
        }
    }
    Ok(())
}
