use super::*;
use tempfile::TempDir;

const GIB: u64 = (1 << 30) / SECTOR;
const ROOT: &str = "1b4e28ba-2fa1-41d2-883f-0016d3cca427";
const ARGS: &str = "root=UUID=1b4e28ba-2fa1-41d2-883f-0016d3cca427 ro rootwait";
const SWAP: &[u8; 10] = b"SWAPSPACE2";

/// Partitions as type, first sector and the sector after the last.
type Parts<'a> = &'a [(u8, u64, u64)];

/// What a default installation of Debian 13 leaves on 32 GiB.
const DEBIAN: Parts = &[(0x83, 2048, 49440399), (0x82, 49440399, 32 * GIB)];
/// Linux Mint 22 on 32 GiB: BIOS boot, EFI and root partitions.
const MINT: Parts = &[
    (1, 2048, 4096),
    (1, 4096, 1054720),
    (1, 1054720, 32 * GIB - 2048),
];

struct Fixture {
    disk: Disk,
    _dir: TempDir,
}

fn blank(gib: u64) -> Result<Fixture> {
    let dir = tempfile::tempdir()?;
    let disk = Disk::create_sparse(dir.path(), gib as u32)?;
    Ok(Fixture { disk, _dir: dir })
}

fn mbr(disk: &Disk, parts: Parts) -> Result<()> {
    let mut sector = [0; 512];
    for (i, &(kind, start, end)) in parts.iter().enumerate() {
        let entry = &mut sector[446 + i * 16..][..16];
        entry[4] = kind;
        entry[8..12].copy_from_slice(&(start as u32).to_le_bytes());
        entry[12..].copy_from_slice(&((end - start) as u32).to_le_bytes());
    }
    sector[510..].copy_from_slice(&[0x55, 0xaa]);
    disk.write_at(0, &sector)
}

/// Both copies of a GPT that was made when the disk had `sectors`. Built
/// without the code under test.
fn gpt(disk: &Disk, sectors: u64, parts: Parts) -> Result<()> {
    mbr(disk, &[(PROTECTIVE, 1, sectors)])?;
    let mut entries = vec![0; 128 * 128];
    for (i, &(_, start, end)) in parts.iter().enumerate() {
        let entry = &mut entries[i * 128..][..128];
        entry[..16].fill(0xaf);
        entry[16..32].fill(i as u8 + 1);
        entry[32..40].copy_from_slice(&start.to_le_bytes());
        entry[40..48].copy_from_slice(&(end - 1).to_le_bytes());
        entry[56] = b'a' + i as u8;
    }
    let last = sectors - 1;
    for (at, other, table) in [(1, last, 2), (last, 1, last - 32)] {
        let mut header = [0; 512];
        header[..12].copy_from_slice(b"EFI PART\0\0\x01\0");
        header[12] = 92;
        for (i, value) in [
            (24, at),
            (32, other),
            (40, 34),
            (48, last - 33),
            (72, table),
        ] {
            header[i..i + 8].copy_from_slice(&value.to_le_bytes());
        }
        header[56..72].fill(0xd1);
        (header[80], header[84]) = (128, 128);
        header[88..92].copy_from_slice(&crc32fast::hash(&entries).to_le_bytes());
        let sum = crc32fast::hash(&header[..92]);
        header[16..20].copy_from_slice(&sum.to_le_bytes());
        disk.write_at(at * 512, &header)?;
        disk.write_at(table * 512, &entries)?;
    }
    Ok(())
}

/// The superblock of an ext4 file system with this many sectors.
fn ext4(disk: &Disk, start: u64, sectors: u64, uuid: &str) -> Result<()> {
    let mut sb = [0; 1024];
    let blocks = sectors / 8;
    sb[4..8].copy_from_slice(&(blocks as u32).to_le_bytes());
    sb[24] = 2; // 4 KiB
    sb[56..58].copy_from_slice(&[0x53, 0xef]);
    sb[96] = 0x80;
    sb[104..120].copy_from_slice(Uuid::parse_str(uuid)?.as_bytes());
    sb[0x150..0x154].copy_from_slice(&((blocks >> 32) as u32).to_le_bytes());
    disk.write_at((start + 2) * 512, &sb)
}

fn swap_page(signature: &[u8; 10]) -> Vec<u8> {
    let mut page = vec![0x5a; PAGE];
    page[PAGE - 10..].copy_from_slice(signature);
    page
}

/// A Debian or Mint disk that has just grown to `gib`.
fn grown(parts: Parts, gib: u64) -> Result<Fixture> {
    let fixture = blank(gib)?;
    let disk = &fixture.disk;
    let root = parts.iter().rfind(|part| part.0 != 0x82).unwrap();
    if parts == DEBIAN {
        mbr(disk, parts)?;
        disk.write_at(parts[1].1 * 512, &swap_page(SWAP))?;
    } else {
        gpt(disk, 32 * GIB, parts)?;
    }
    ext4(disk, root.1, root.2 - root.1, ROOT)?;
    Ok(fixture)
}

/// The used partitions as index, first sector and the sector after the last.
fn layout(disk: &Disk) -> Result<Vec<(usize, u64, u64)>> {
    let sectors = disk.capacity() / 512;
    let table = Table::read(disk)?.context("no table")?;
    if let Some(gpt) = &table.gpt {
        let last = sectors - 1;
        let backup = Gpt::read(disk, last)?.context("no second copy")?;
        assert!(gpt.is_valid(1) && backup.is_valid(last));
        assert_eq!(gpt.entries, backup.entries);
        for (copy, other, entries) in [(gpt, last, 2), (&backup, 1, last - 32)] {
            assert_eq!(u64_at(&copy.header, 32), other);
            assert_eq!(u64_at(&copy.header, 40), 34);
            assert_eq!(u64_at(&copy.header, 48), last - 33);
            assert_eq!(copy.header[56..72], [0xd1; 16]);
            assert_eq!(u64_at(&copy.header, 72), entries);
        }
        for (i, entry) in gpt.entries.chunks(128).take(MINT.len()).enumerate() {
            assert_eq!(entry[..16], [0xaf; 16]);
            assert_eq!(entry[16..32], [i as u8 + 1; 16]);
            assert_eq!(entry[56], b'a' + i as u8);
        }
    }
    let slots = table.slots(sectors)?;
    Ok(slots.iter().map(|s| (s.index, s.start, s.end())).collect())
}

fn steps(disk: &Disk) -> Result<Vec<Step>> {
    match plan(disk, ARGS)? {
        Plan::Change(steps) => Ok(steps),
        _ => bail!("expected changes"),
    }
}

fn apply(disk: &Disk) -> Result<()> {
    steps(disk)?.iter().try_for_each(|step| step.apply(disk))
}

/// The guest has grown its file system.
fn finish(disk: &Disk, root: (usize, u64, u64)) -> Result<()> {
    assert!(matches!(plan(disk, ARGS)?, Plan::Guest));
    ext4(disk, root.1, root.2 - root.1 - 2048, ROOT)?;
    assert!(matches!(plan(disk, ARGS)?, Plan::Done));
    Ok(())
}

#[test]
fn a_last_root_takes_the_new_space() -> Result<()> {
    let test = grown(MINT, 64)?;
    apply(&test.disk)?;
    let root = (2, 1054720, 64 * GIB - 2048);
    assert_eq!(
        layout(&test.disk)?,
        [(0, 2048, 4096), (1, 4096, 1054720), root]
    );
    let mbr = Table::mbr(&test.disk)?.unwrap();
    assert_eq!(Table::mbr_slots(&mbr)[0].len, 64 * GIB - 1);
    finish(&test.disk, root)
}

#[test]
fn swap_moves_out_of_the_way() -> Result<()> {
    // The swap partition takes 8.4 GiB, so it overlaps its old place at first.
    for (gib, start) in [(33, 51535872), (64, 116547584)] {
        let test = grown(DEBIAN, gib)?;
        let disk = &test.disk;
        let old = DEBIAN[1];
        let mut freed = Vec::new();
        for step in steps(disk)? {
            step.apply(disk)?;
            if let Step::Discard(at, len) = step {
                freed.push((at / 512, (at + len) / 512));
            }
        }
        let root = (0, 2048, start);
        assert_eq!(layout(disk)?, [root, (1, start, start + old.2 - old.1)]);
        let mut page = vec![0; PAGE];
        disk.read_at(start * 512, &mut page)?;
        assert_eq!(page, swap_page(SWAP));
        if gib == 33 {
            assert_eq!(freed, [(old.1, start), (start + 8, old.2)]);
        } else {
            assert_eq!(freed, [(old.1, old.2)]);
        }
        finish(disk, root)?;
    }
    Ok(())
}

#[test]
fn an_interrupted_change_recovers() -> Result<()> {
    for parts in [DEBIAN, MINT] {
        let start = || grown(parts, 33);
        let whole = start()?;
        apply(&whole.disk)?;
        let expected = layout(&whole.disk)?;
        let check = |done: usize, torn: Option<std::ops::Range<usize>>| -> Result<()> {
            let test = start()?;
            let disk = &test.disk;
            let steps = steps(disk)?;
            for step in &steps[..done] {
                step.apply(disk)?;
            }
            if let (Some(range), Step::Write(at, data)) = (&torn, &steps[done]) {
                let at = at + range.start as u64 * 512;
                disk.write_at(at, &data[range.start * 512..range.end * 512])?;
            }
            // The next start.
            restore(disk)?;
            let context = || format!("{done} steps, then {torn:?}");
            let root = partitions(disk).with_context(context)?;
            assert!(root.iter().any(|found| {
                let root = parts.iter().rfind(|part| part.0 != 0x82).unwrap();
                found.start == root.1 * 512
            }));
            match plan(disk, ARGS).with_context(context)? {
                Plan::Change(steps) => steps.iter().try_for_each(|step| step.apply(disk))?,
                Plan::Guest => (),
                _ => bail!("the file system cannot have grown"),
            }
            assert_eq!(layout(disk)?, expected, "{}", context());
            if parts == DEBIAN {
                let mut page = vec![0; PAGE];
                disk.read_at(expected[1].1 * 512, &mut page)?;
                assert_eq!(page, swap_page(SWAP));
            }
            Ok(())
        };
        for (i, step) in steps(&start()?.disk)?.iter().enumerate() {
            check(i, None)?;
            if let Step::Write(_, data) = step {
                // The start or the end of the write reached the disk.
                let sectors = data.len() / 512;
                for cut in 1..sectors {
                    check(i, Some(0..cut))?;
                    check(i, Some(cut..sectors))?;
                }
            }
        }
    }
    Ok(())
}

#[test]
fn other_layouts_stay_as_they_are() -> Result<()> {
    let end = 32 * GIB;
    let split = 16 * GIB;
    let other = "00000000-0000-4000-8000-000000000001";
    type Build = Box<dyn Fn(&Disk) -> Result<()>>;
    let table = |parts: Vec<(u8, u64, u64)>| -> Build { Box::new(move |disk| mbr(disk, &parts)) };
    let after = |signature: &'static [u8; 10]| -> Build {
        Box::new(move |disk| {
            mbr(disk, &[(0x83, 2048, split), (0x82, split, end)])?;
            disk.write_at(split * 512, &swap_page(signature))
        })
    };
    let damaged = |at: u64| -> Build {
        Box::new(move |disk| {
            gpt(disk, end, &[(1, 2048, split)])?;
            let mut sector = [0; 512];
            disk.read_at(at / 512 * 512, &mut sector)?;
            sector[(at % 512) as usize] ^= 1;
            disk.write_at(at / 512 * 512, &sector)
        })
    };
    let cases: Vec<(Build, &str)> = vec![
        (Box::new(|_| Ok(())), "no partition table"),
        (table(vec![(0x83, 4096, split)]), "not on a single"),
        (
            table(vec![(0x83, 2048, split), (0x83, split, end)]),
            "other than swap",
        ),
        (
            table(vec![(0x83, 2048, split), (5, split, end)]),
            "other than swap",
        ),
        (
            table(vec![
                (0x83, 2048, split),
                (0x82, split, split + 99),
                (0x83, split + 99, end),
            ]),
            "other partitions",
        ),
        (after(b"ULSUSPEND\0"), "other than swap"),
        (
            table(vec![(0x83, 2048, split), (0x82, split - 1, end)]),
            "overlap",
        ),
        (table(vec![(0x83, 2048, 34 * GIB)]), "outside the disk"),
        (damaged(512 + 60), "damaged"),
        (damaged(1024 + 60), "damaged"),
        (damaged(446 + 16 + 4), "damaged"),
        (
            Box::new(move |disk| {
                mbr(disk, &[(0x83, 2048, split), (0x83, split, end)])?;
                ext4(disk, split, split, ROOT)
            }),
            "not on a single",
        ),
    ];
    for (build, reason) in cases {
        let test = blank(33)?;
        ext4(&test.disk, 2048, split - 2048, ROOT)?;
        build(&test.disk)?;
        let error = plan(&test.disk, ARGS).err().context("not refused")?;
        assert!(error.to_string().contains(reason), "{reason}: {error}");
        restore(&test.disk)?;
        assert!(plan(&test.disk, ARGS).is_err());
    }

    let test = blank(33)?;
    ext4(&test.disk, 2048, split - 2048, ROOT)?;
    after(b"S1SUSPEND\0")(&test.disk)?;
    assert!(matches!(plan(&test.disk, ARGS)?, Plan::Hibernated));

    let test = grown(MINT, 33)?;
    for args in ["ro", "root=/dev/vda3", "root=LABEL=root", "root=UUID=x"] {
        assert!(plan(&test.disk, args).is_err(), "{args}");
    }
    assert!(plan(&test.disk, &format!("root=UUID={other}")).is_err());
    // Linux follows the last argument.
    assert!(plan(&test.disk, &format!("{ARGS} root=UUID={other}")).is_err());
    assert!(plan(&test.disk, &format!("root=/dev/sr0 {ARGS}")).is_ok());
    Ok(())
}

#[test]
fn file_system_sizes() -> Result<()> {
    let test = blank(33)?;
    let disk = &test.disk;
    // An ext4 file system can have more than 2^32 blocks.
    let slot = Slot {
        index: 0,
        kind: None,
        start: 2048,
        len: 32 * GIB,
    };
    let read = || file_system(disk, &slot);
    let id = Uuid::parse_str(ROOT)?;
    assert_eq!(read()?, None);
    ext4(disk, 2048, 9 << 32, ROOT)?;
    assert_eq!(read()?, Some((id, (9 << 32) * 512)));

    let mut btrfs = [0; 512];
    btrfs[0x20..0x30].copy_from_slice(id.as_bytes());
    btrfs[0x40..0x48].copy_from_slice(b"_BHRfS_M");
    btrfs[0x70..0x78].copy_from_slice(&(5u64 << 30).to_le_bytes());
    for (devices, expected) in [(1, Some((id, 5 << 30))), (2, None)] {
        disk.write_at(2048 * 512, &[0; 4096])?;
        btrfs[0x88] = devices;
        disk.write_at(2048 * 512 + 0x10000, &btrfs)?;
        assert_eq!(read()?, expected);
    }

    let mut xfs = [0; 512];
    xfs[..8].copy_from_slice(b"XFSB\0\0\x10\0");
    xfs[8..16].copy_from_slice(&1000u64.to_be_bytes());
    xfs[32..48].copy_from_slice(id.as_bytes());
    disk.write_at(2048 * 512 + 0x10000, &[0; 512])?;
    disk.write_at(2048 * 512, &xfs)?;
    assert_eq!(read()?, Some((id, 4096 * 1000)));
    let small = Slot { len: 64, ..slot };
    assert_eq!(file_system(disk, &small)?, None);
    Ok(())
}

#[test]
fn starting_a_grown_vm_extends_it_or_says_why_not() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let lib = bluevm_core::Library::at(temp.path().into())?;
    let id = Uuid::parse_str(ROOT)?;
    let dir = lib.dir(id);
    std::fs::create_dir(&dir)?;
    let vm = serde_json::json!({
        "version": 1, "id": id, "name": "Grown", "cpus": 2, "memory_mib": 2048,
        "disk_gib": 17, "installer_id": "debian-live-13.8.0-amd64-xfce", "iso": "C:\\unused.iso",
        "installed": true, "expand": true, "network": bluevm_core::Network::offline(),
    });
    std::fs::write(dir.join("vm.json"), vm.to_string())?;
    Disk::create_sparse(&dir, 17)?.close()?;
    let note = dir.join(bluevm_core::ERROR);
    // Start once. Returns whether the guest was asked, and the note.
    let start = |prepare: &dyn Fn(&Disk) -> Result<()>| -> Result<(bool, String)> {
        let _ = std::fs::remove_file(&note);
        let mut lease = lib.acquire(id)?;
        let disk = lease.disk()?;
        prepare(&disk)?;
        let mut args = ARGS.to_owned();
        crate::expand(&mut lease, &disk, &mut args)?;
        disk.close()?;
        Ok((
            args.ends_with(" systemd.wants=systemd-growfs-root.service"),
            std::fs::read_to_string(&note).unwrap_or_default(),
        ))
    };
    let pending = || -> Result<bool> { Ok(lib.get(id)?.expand) };

    let end = 17 * GIB;
    let old = 8 * GIB;
    let (asked, text) = start(&|disk| {
        mbr(disk, &[(0x83, 2048, old)])?;
        ext4(disk, 2048, old - 2048, ROOT)
    })?;
    assert!(asked && text.is_empty() && pending()?, "{text}");
    // The guest did nothing, for example because it lacks the service.
    let (asked, text) = start(&|_| Ok(()))?;
    assert!(asked && pending()? && text.contains("systemd-growfs /"));
    let (asked, text) = start(&|disk| ext4(disk, 2048, end - 2048, ROOT))?;
    assert!(!asked && text.is_empty() && !pending()?, "{text}");

    let mut lease = lib.acquire(id)?;
    lease.vm.expand = true;
    lease.save()?;
    drop(lease);
    let suspended = |disk: &Disk| {
        mbr(disk, &[(0x83, 2048, old), (0x82, old, old * 2)])?;
        disk.write_at(old * 512, &swap_page(b"S1SUSPEND\0"))
    };
    let (asked, text) = start(&suspended)?;
    assert!(!asked && pending()? && text.contains("hibernated"));
    let (asked, text) = start(&|disk| disk.write_at(old * 512, &[0; PAGE]))?;
    assert!(!asked && !pending()? && text.contains("other than swap"));
    assert!(text.starts_with("The virtual disk now has 17 GiB"));
    Ok(())
}
