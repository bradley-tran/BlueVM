use super::*;
use crate::boot::{Boot, Installed, installed};
use bluevm_core::{InstallerId, iso::MAX_BOOT_FILE};
use std::time::{Duration, Instant};
use tempfile::TempDir;

const START: u64 = 1 << 20;
/// Made by `tests/volumes/make.sh`.
const XFS: &[u8] = include_bytes!("tests/volumes/xfs.zst");
const XFS_LOG: &[u8] = include_bytes!("tests/volumes/xfs-log.zst");
const BTRFS: &[u8] = include_bytes!("tests/volumes/btrfs.zst");
const BTRFS_AT: &[u8] = include_bytes!("tests/volumes/btrfs-at.zst");
const FAT: &[u8] = include_bytes!("tests/volumes/fat.zst");
const LVM: &[u8] = include_bytes!("tests/volumes/lvm.zst");
const ALL: [(&str, &[u8], u8); 6] = [
    ("XFS", XFS, 0x83),
    ("XFS with a log", XFS_LOG, 0x83),
    ("Btrfs", BTRFS, 0x83),
    ("Btrfs with @", BTRFS_AT, 0x83),
    ("FAT", FAT, 0x0c),
    ("LVM", LVM, 0x8e),
];

/// Used blocks of a volume, by their offset.
type Blocks = Vec<(u64, Vec<u8>)>;

fn unpack(image: &[u8]) -> Result<Blocks> {
    let mut data = Vec::new();
    ruzstd::decoding::StreamingDecoder::new(image)?.read_to_end(&mut data)?;
    let mut rest = &data[..];
    let mut blocks = Vec::new();
    while let Some((head, tail)) = rest.split_first_chunk::<12>() {
        let at = u64::from_le_bytes(head[..8].try_into()?);
        let len = u32::from_le_bytes(head[8..].try_into()?) as usize;
        blocks.push((at, tail[..len].to_vec()));
        rest = &tail[len..];
    }
    Ok(blocks)
}

/// A file's contents as `make.sh` writes them.
fn data(name: &str, len: usize) -> Vec<u8> {
    let lines = (0..).map(|i| format!("{name} {i:08}\n"));
    let mut data: Vec<u8> = lines
        .take(len / 9 + 1)
        .flat_map(String::into_bytes)
        .collect();
    data.truncate(len);
    data
}

struct Fixture {
    disk: Arc<Disk>,
    _dir: TempDir,
}

/// A disk with an MBR and these volumes on partitions of 640 MiB.
fn disk(volumes: &[(u8, &Blocks)]) -> Result<Fixture> {
    const LEN: u64 = 640 << 20;
    let dir = tempfile::tempdir()?;
    let disk = Disk::create_sparse(dir.path(), 3)?;
    let mut mbr = [0; 512];
    for (i, (kind, blocks)) in volumes.iter().enumerate() {
        let start = START + i as u64 * LEN;
        let entry = &mut mbr[446 + 16 * i..][..16];
        entry[4] = *kind;
        entry[8..12].copy_from_slice(&((start / 512) as u32).to_le_bytes());
        entry[12..].copy_from_slice(&((LEN / 512) as u32).to_le_bytes());
        for (at, data) in blocks.iter() {
            disk.write_at(start + at, data)?;
        }
    }
    mbr[510..].copy_from_slice(&[0x55, 0xaa]);
    disk.write_at(0, &mbr)?;
    Ok(Fixture {
        disk: Arc::new(disk),
        _dir: dir,
    })
}

fn volume(fixture: &Fixture) -> Result<(Volume, Kind)> {
    let partitions = crate::partition::partitions(&fixture.disk)?;
    let volume = Volume::new(&fixture.disk, &partitions[0]);
    let kind = volume.kind()?.context("unknown volume")?;
    Ok((volume, kind))
}

fn boot(fixture: &Fixture, id: InstallerId) -> Result<Boot> {
    match installed(&fixture.disk, id)? {
        Installed::System(boot) => Ok(boot),
        Installed::Missing(reason) => Err(anyhow!("nothing to start: {reason:?}")),
    }
}

#[test]
fn installed_systems_start_from_every_volume() -> Result<()> {
    let args = [
        "root=/dev/mapper/almalinux-root ro rd.lvm.lv=almalinux/root",
        "root=/dev/mapper/almalinux-root ro rd.lvm.lv=almalinux/root",
        "root=UUID=0b1c security=selinux",
        "root=UUID=0b1c rw rootflags=subvol=@ loglevel=3",
        "root=PARTUUID=0b1c zswap.enabled=0 rw rootfstype=ext4",
        "root=/dev/mapper/bluevmtest-root ro",
    ];
    for ((name, image, kind), args) in ALL.into_iter().zip(args) {
        let fixture = disk(&[(kind, &unpack(image)?)])?;
        for id in [
            InstallerId::Other,
            InstallerId::Fedora,
            InstallerId::Ubuntu,
            InstallerId::Debian,
        ] {
            let boot = boot(&fixture, id).context(name)?;
            assert!(boot.kernel == data("kernel", 300000), "{name}");
            let initrd = match kind {
                0x8e => data("initrd", 9000000),
                _ if name == "Btrfs" => data("initrd", 900000),
                _ => data("initramfs", 900000),
            };
            assert!(boot.initrd == initrd, "{name}");
            assert_eq!(boot.args, args, "{name}");
        }
    }
    Ok(())
}

#[test]
fn an_ext4_boot_volume_comes_first() -> Result<()> {
    // The logical volume in this image is an ext4 volume with a menu.
    let ext4 = {
        let fixture = disk(&[(0x8e, &unpack(LVM)?)])?;
        let (volume, _) = volume(&fixture)?;
        let mut found = Vec::new();
        for logical in volume.logical()?.into_iter().flatten() {
            if logical.kind()? == Some(Kind::Ext4) {
                let mut all = vec![0; logical.len as usize];
                logical.read_at(0, &mut all)?;
                found.push((0, all));
            }
        }
        assert_eq!(found.len(), 1);
        found
    };
    for id in [InstallerId::Other, InstallerId::Ubuntu] {
        // Ubuntu's own search needs a root, and then the order decides.
        let first = disk(&[(0x83, &ext4), (0x83, &unpack(XFS)?)])?;
        assert!(boot(&first, id)?.args.contains("bluevmtest"));
        let last = disk(&[(0x83, &unpack(XFS)?), (0x83, &ext4)])?;
        let expected = match id {
            InstallerId::Other => "bluevmtest",
            _ => "almalinux",
        };
        assert!(boot(&last, id)?.args.contains(expected));
    }
    Ok(())
}

#[test]
fn links_stay_on_the_volume() -> Result<()> {
    for image in [XFS, XFS_LOG] {
        let fixture = disk(&[(0x83, &unpack(image)?)])?;
        let (volume, kind) = volume(&fixture)?;
        assert_eq!(kind, Kind::Xfs);
        let fs = &volume.trees(kind)?[0];
        let logged = image == XFS_LOG;
        let read = |path: &str| fs.read(path, 2 << 20);
        // The log renames the file that all of these lead to.
        let found = (!logged).then(|| b"found\n".to_vec());
        for path in [
            "/many/last",
            "/a/b/up",
            "/a/absolute",
            "/long",
            "/../..//a/./b/../b/up",
        ] {
            assert_eq!(read(path)?, found, "{path}");
            assert_eq!(fs.is_file(path)?, !logged, "{path}");
        }
        assert_eq!(read("/many/moved")?.is_some(), logged);
        assert_eq!(read("/vmlinuz-new")?, logged.then(|| data("kernel", 5000)));
        assert_eq!(fs.list("/many")?.len(), 3001);
        for path in ["/dangling", "/many/last/file", "/none/at/all", "/a\0b"] {
            assert_eq!(read(path)?, None, "{path}");
            assert!(!fs.is_file(path)?);
        }
        assert!(read("/loop").unwrap_err().to_string().contains("links"));
        assert!(read("/many").is_err() && !fs.is_file("/many")?);
        assert!(fs.list("/vmlinuz")?.is_empty() && fs.list("/none")?.is_empty());

        let sparse = read("/sparse")?.unwrap();
        assert_eq!(sparse.len(), (1 << 20) + 3);
        assert!(sparse.ends_with(b"\0end") && sparse[..1 << 20].iter().all(|b| *b == 0));
        assert!(
            fs.read("/huge", MAX_BOOT_FILE)
                .unwrap_err()
                .to_string()
                .contains("oversized")
        );
    }
    Ok(())
}

#[test]
fn btrfs_follows_the_default_subvolume() -> Result<()> {
    let fixture = disk(&[(0x83, &unpack(BTRFS)?)])?;
    let (volume, kind) = volume(&fixture)?;
    let trees = volume.trees(kind)?;
    // The snapshot, then `@`, then the top level.
    assert_eq!(trees.len(), 3);
    let fs = &trees[0];
    let read = |path: &str| Ok::<_, anyhow::Error>(fs.read(path, 2 << 20)?.unwrap_or_default());
    for name in ["zlib", "lzo", "zstd"] {
        assert!(read(&format!("/{name}"))? == data(name, 200000), "{name}");
    }
    assert_eq!(read("/small")?, b"small\n");
    assert!(read("/sparse")?.ends_with(b"\0end"));
    // Three links, one of them out of its directory.
    assert!(read("/boot/vmlinuz")? == data("kernel", 300000));
    // Paths from the top level work as well.
    assert!(fs.is_file("/@/.snapshots/1/snapshot/boot/initrd-7.0.3-1-default")?);
    assert!(!trees[1].is_file("/boot/vmlinuz")?);
    assert_eq!(trees[2].list("/")?, ["@"]);

    let fixture = disk(&[(0x83, &unpack(BTRFS_AT)?)])?;
    let (volume, kind) = self::volume(&fixture)?;
    let trees = volume.trees(kind)?;
    assert_eq!(trees.len(), 2);
    assert_eq!(trees[0].list("/")?, ["@", "@home"]);
    assert_eq!(trees[1].list("/boot")?.len(), 3);
    Ok(())
}

#[test]
fn fat_ignores_the_case_of_names() -> Result<()> {
    let fixture = disk(&[(0x0c, &unpack(FAT)?)])?;
    let (volume, kind) = volume(&fixture)?;
    let fs = &volume.trees(kind)?[0];
    for path in [
        "/grub/grub.cfg",
        "/GRUB/Grub.cfg",
        "//grub/../grub/grub.cfg",
    ] {
        assert!(fs.is_file(path)?, "{path}");
    }
    assert!(!fs.is_file("/grub")? && !fs.is_file("/none/grub.cfg")?);
    assert_eq!(fs.list("/many")?.len(), 202);
    assert!(
        fs.list("/many")?
            .contains(&"file-with-a-longer-name-00200".into())
    );
    assert_eq!(fs.read("/none", 10)?, None);
    assert!(fs.read("/vmlinuz-linux", 1000).is_err());
    Ok(())
}

#[test]
fn logical_volumes_are_optional() -> Result<()> {
    let fixture = disk(&[(0x8e, &unpack(LVM)?)])?;
    let (volume, kind) = volume(&fixture)?;
    assert_eq!(kind, Kind::Lvm);
    let volumes = volume.logical()?;
    let kinds: Vec<_> = volumes.iter().flatten().map(|v| v.kind()).collect();
    // The root and the swap volume. A thin volume is not readable.
    assert_eq!(kinds.len(), 2, "{volumes:?}", volumes = volumes.len());
    assert!(volumes.len() > 2);
    Ok(())
}

/// The same numbers in every run.
struct Random(u64);
impl Random {
    fn below(&mut self, limit: usize) -> usize {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (self.0 >> 33) as usize % limit
    }
}

/// Make the checksums of a changed block right again, so that the change gets
/// to the code behind them.
fn sign(name: &str, block: &mut [u8]) {
    let put = |block: &mut [u8], at: usize| {
        block[at..at + 4].fill(0);
        let sum = crc32c::crc32c(block);
        block[at..at + 4].copy_from_slice(&sum.to_le_bytes());
    };
    if name.starts_with("Btrfs") {
        let sum = crc32c::crc32c(&block[32..]);
        block[..4].copy_from_slice(&sum.to_le_bytes());
    } else if name.starts_with("XFS") {
        match &block[..4] {
            b"XFSB" => put(&mut block[..512], 224),
            b"XDB3" | b"XDD3" => put(block, 4),
            b"BMA3" => put(block, 64),
            b"XSLM" => put(block, 12),
            _ => (),
        }
        for inode in block.as_chunks_mut::<512>().0 {
            if inode.starts_with(b"IN") {
                put(inode, 100);
            }
        }
    }
}

/// Damage the blocks that a start depends on. Only the time and the absence of a
/// panic count, because some damage does not matter.
fn damage(name: &str, image: &[u8], kind: u8, rounds: usize) -> Result<()> {
    let blocks = unpack(image)?;
    let fixture = disk(&[(kind, &blocks)])?;
    let size = match name.starts_with("Btrfs") {
        true => 16384,
        false => 4096,
    };
    let write = |places: &[u64], data: &[u8]| -> Result<()> {
        let mut places = places.iter();
        places.try_for_each(|at| fixture.disk.write_at(START + at, data))
    };
    let starts = || {
        let start = Instant::now();
        let result = installed(&fixture.disk, InstallerId::Other);
        assert!(start.elapsed() < Duration::from_secs(20), "{name}");
        matches!(result, Ok(Installed::System(_)))
    };
    // Btrfs has two copies of its metadata, so damage both of them.
    let mut places = std::collections::BTreeMap::<&[u8], Vec<u64>>::new();
    for (at, data) in &blocks {
        for (i, data) in data.chunks(size).enumerate() {
            // Not the contents of files, which no reader has to understand.
            let text = data.iter().take(64).filter(|b| b.is_ascii_graphic());
            if text.count() < 40 {
                places.entry(data).or_default().push(at + (i * size) as u64);
            }
        }
    }
    let mut needed = Vec::new();
    for (data, at) in places {
        write(&at, &vec![0; data.len()])?;
        if !starts() {
            needed.push((at.clone(), data));
        }
        write(&at, data)?;
    }
    assert!(starts() && needed.len() >= 3, "{name}: {}", needed.len());

    let mut random = Random(name.len() as u64);
    let mut stopped = 0;
    for round in 0..rounds {
        let mut damaged = Vec::new();
        for _ in 0..=random.below(2) {
            let (at, data) = &needed[random.below(needed.len())];
            let mut block = data.to_vec();
            for _ in 0..=random.below(12) {
                // Most structures are at the start or the end of a block.
                let len = block.len();
                let at = match random.below(4) {
                    0 => random.below(len),
                    1 => len - 1 - random.below(len.min(512)),
                    _ => random.below(len.min(512)),
                };
                block[at] = match random.below(4) {
                    0 => 0,
                    1 => 0xff,
                    2 => block[at] ^ 1 << random.below(8),
                    _ => random.below(256) as u8,
                };
            }
            if round % 4 != 0 {
                sign(name, &mut block);
            }
            write(at, &block)?;
            damaged.push((at, data));
        }
        stopped += usize::from(!starts());
        for (at, data) in damaged {
            write(at, data)?;
        }
    }
    assert!(starts() && stopped > rounds / 10, "{name}: {stopped}");
    // Cut off at different places.
    for part in 1..8 {
        let rest = blocks[..blocks.len() * part / 8].to_vec();
        let _ = installed(&disk(&[(kind, &rest)])?.disk, InstallerId::Other);
    }
    Ok(())
}

#[test]
fn damaged_volumes_do_no_harm() {
    std::thread::scope(|scope| {
        for (name, image, kind) in ALL {
            scope.spawn(move || damage(name, image, kind, 200).unwrap());
        }
    });
}

#[test]
fn a_fat_directory_can_be_a_loop() -> Result<()> {
    let mut blocks = unpack(FAT)?;
    let mut at = |at: u64, len: usize, change: Option<&[u8]>| -> Vec<u8> {
        let holds = |(start, data): &&mut (u64, Vec<u8>)| {
            *start <= at && at + len as u64 <= *start + data.len() as u64
        };
        let (start, data) = blocks.iter_mut().find(holds).unwrap();
        let bytes = &mut data[(at - *start) as usize..][..len];
        let before = bytes.to_vec();
        if let Some(change) = change {
            bytes.copy_from_slice(change);
        }
        before
    };
    let boot = at(0, 512, None);
    let word = |at: usize| u64::from(u16::from_le_bytes([boot[at], boot[at + 1]]));
    let long = |at: usize| u64::from(u32::from_le_bytes(boot[at..at + 4].try_into().unwrap()));
    let fat = word(14) * 512;
    let (clusters, root) = (fat + u64::from(boot[16]) * long(36) * 512, long(44));
    // The root directory only has deleted entries, and it follows itself.
    at(fat + root * 4, 4, Some(&(root as u32).to_le_bytes()));
    at(clusters + (root - 2) * 512, 512, Some(&[0xe5; 512]));

    let fixture = disk(&[(0x0c, &blocks)])?;
    let (volume, kind) = volume(&fixture)?;
    let start = Instant::now();
    assert!(volume.trees(kind)?[0].list("/").is_err());
    assert!(start.elapsed() < Duration::from_secs(20));
    Ok(())
}

#[test]
fn systems_start_from_logical_partitions() -> Result<()> {
    let (xfs, fat) = (unpack(XFS)?, unpack(FAT)?);
    let fixture = disk(&[(0x83, &xfs)])?;
    let sector = |at: u64| -> Result<[u8; 512]> {
        let mut sector = [0; 512];
        fixture.disk.read_at(at * 512, &mut sector)?;
        Ok(sector)
    };
    let entry = |sector: &mut [u8; 512], i: usize, kind: u8, start: u64, len: u64| {
        let entry = &mut sector[446 + 16 * i..][..16];
        entry[4] = kind;
        entry[8..12].copy_from_slice(&(start as u32).to_le_bytes());
        entry[12..].copy_from_slice(&(len as u32).to_le_bytes());
        sector[510..].copy_from_slice(&[0x55, 0xaa]);
    };
    const MIB: u64 = 2048;
    // An extended partition with a FAT volume and then the XFS one that is
    // already on the disk. The second table comes before the first.
    let mut mbr = sector(0)?;
    entry(&mut mbr, 0, 0x05, MIB / 2, 2900 * MIB);
    let mut first = [0; 512];
    entry(&mut first, 0, 0x0c, 2000 * MIB, 64 * MIB);
    entry(&mut first, 1, 0x05, 8, 641 * MIB);
    let mut second = [0; 512];
    entry(&mut second, 0, 0x83, MIB / 2 - 8, 640 * MIB);
    fixture.disk.write_at(0, &mbr)?;
    fixture.disk.write_at(MIB / 2 * 512, &first)?;
    fixture.disk.write_at((MIB / 2 + 8) * 512, &second)?;
    for (at, data) in &fat {
        let start = (2000 * MIB + MIB / 2) * 512;
        fixture.disk.write_at(start + at, data)?;
    }
    let found = crate::partition::partitions(&fixture.disk)?;
    assert_eq!(found.len(), 2);
    assert!(!found[0].linux && found[1].linux && found[1].start == START);
    // In the order of the table, but a Linux partition with a menu can also
    // be the second one.
    assert!(
        boot(&fixture, InstallerId::Other)?
            .args
            .contains("PARTUUID")
    );
    first[446 + 4] = 0x82;
    fixture.disk.write_at(MIB / 2 * 512, &first)?;
    assert!(
        boot(&fixture, InstallerId::Other)?
            .args
            .contains("almalinux")
    );

    // A chain that loops or leads out of the extended partition just ends.
    for next in [0, 8, 2900 * MIB, u32::MAX.into()] {
        entry(&mut second, 1, 0x05, next, MIB);
        fixture.disk.write_at((MIB / 2 + 8) * 512, &second)?;
        assert_eq!(crate::partition::partitions(&fixture.disk)?.len(), 1);
    }
    Ok(())
}

#[test]
fn firmware_needs_a_loader_on_the_disk() -> Result<()> {
    use crate::boot::has_efi_loader;
    // Used blocks of a FAT volume with these files.
    let fat = |files: &[&str]| -> Result<Blocks> {
        let mut image = io::Cursor::new(vec![0; 64 << 20]);
        fatfs::format_volume(&mut image, fatfs::FormatVolumeOptions::new())?;
        let fs = fatfs::FileSystem::new(&mut image, fatfs::FsOptions::new())?;
        for file in files {
            let (dir, name) = file.rsplit_once('/').unwrap();
            let mut at = fs.root_dir();
            for part in dir.split('/') {
                at = at.create_dir(part)?;
            }
            at.create_file(name)?.write_all(b"MZ")?;
        }
        drop(fs);
        let blocks = image.get_ref().chunks(1 << 16).enumerate();
        Ok(blocks
            .filter(|(_, block)| block.iter().any(|&byte| byte != 0))
            .map(|(i, block)| ((i as u64) << 16, block.to_vec()))
            .collect())
    };
    let found = |files: &[&str]| has_efi_loader(&disk(&[(0xef, &fat(files)?)])?.disk);
    assert!(!found(&[])?);
    assert!(!found(&["EFI/debian/grub.cfg", "boot/shimx64.efi"])?);
    assert!(found(&["EFI/debian/grub.cfg", "EFI/debian/shimx64.efi"])?);
    assert!(found(&["efi/Boot/BOOTX64.EFI"])?);
    assert!(found(&["EFI/Linux/arch-linux.efi"])?);
    // Other volumes do not count, and an unreadable one is not in the way.
    let mut damaged = fat(&["EFI/debian/shimx64.efi"])?;
    damaged.truncate(1);
    damaged[0].1[512..].fill(0xe5);
    let loader = fat(&["EFI/BOOT/BOOTX64.EFI"])?;
    let fixture = disk(&[(0xef, &damaged), (0x83, &unpack(XFS)?), (0xef, &loader)])?;
    assert!(has_efi_loader(&fixture.disk)?);
    let fixture = disk(&[(0xef, &damaged), (0x83, &unpack(XFS)?)])?;
    assert!(!has_efi_loader(&fixture.disk)?);
    Ok(())
}
