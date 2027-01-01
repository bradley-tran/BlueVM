//! Read-only ISO 9660 reader for installation media. It understands the Rock
//! Ridge names that Linux images use. All fields come from an untrusted file.
use crate::bootcfg::BootFs;
use anyhow::{Context, Result, bail, ensure};
use std::{
    fs::File,
    io::{Read, Seek, SeekFrom},
};

/// Largest kernel or initrd BlueVM loads. Fedora 45 ships a 262 MiB initrd.
pub const MAX_BOOT_FILE: usize = 512 << 20;
pub(crate) const SECTOR: u64 = 2048;
const MAX_DIRECTORY: usize = 4 << 20;

pub(crate) fn u32_at(d: &[u8], i: usize) -> u32 {
    u32::from_le_bytes(d[i..i + 4].try_into().unwrap())
}

pub struct Iso<'a> {
    file: &'a File,
    root: Entry,
    label: String,
    blocks: u32,
}

#[derive(Clone)]
struct Entry {
    /// Rock Ridge name, if the image has one.
    long: Option<Vec<u8>>,
    /// Plain ISO 9660 name without its version suffix.
    plain: Vec<u8>,
    directory: bool,
    sector: u32,
    len: u32,
}

impl Entry {
    fn new(rec: &[u8], long: Option<Vec<u8>>) -> Self {
        let raw = &rec[33..33 + rec[32] as usize];
        let plain = raw.split(|&c| c == b';').next().unwrap();
        Self {
            long,
            plain: plain.strip_suffix(b".").unwrap_or(plain).to_vec(),
            directory: rec[25] & 2 != 0,
            sector: u32_at(rec, 2),
            len: u32_at(rec, 10),
        }
    }
}

impl<'a> Iso<'a> {
    pub fn open(file: &'a File) -> Result<Self> {
        let pvd = read(file, 16 * SECTOR, 2048).context("read the ISO9660 primary descriptor")?;
        ensure!(
            &pvd[..6] == b"\x01CD001",
            "invalid ISO9660 primary descriptor"
        );
        let label: String = String::from_utf8_lossy(&pvd[40..72])
            .chars()
            .filter(|c| !c.is_control() && *c != char::REPLACEMENT_CHARACTER)
            .collect();
        let mut root = Entry::new(&pvd[156..190], None);
        root.directory = true;
        Ok(Self {
            file,
            root,
            label: label.trim().to_owned(),
            blocks: u32_at(&pvd, 80),
        })
    }

    /// Volume label, such as `Fedora-WS-Live-45`. It can be empty.
    pub fn label(&self) -> &str {
        &self.label
    }

    /// The descriptor records the image size, so a partial download is short.
    pub fn check_complete(&self) -> Result<()> {
        let expected = u64::from(self.blocks) * SECTOR;
        let actual = self.file.metadata()?.len();
        ensure!(
            expected != 0 && actual >= expected,
            "This ISO is incomplete ({actual} of {expected} bytes). Download it again."
        );
        Ok(())
    }

    /// Whether UEFI firmware finds a boot loader. BlueVM attaches the image as
    /// a disk, so the firmware looks for an EFI system partition, as on a USB
    /// drive.
    pub fn has_efi_partition(&self) -> Result<bool> {
        /// MBR type of such a partition.
        const EFI: u8 = 0xef;
        /// GPT type c12a7328-f81f-11d2-ba4b-00a0c93ec93b.
        const EFI_GUID: [u8; 16] = [
            0x28, 0x73, 0x2a, 0xc1, 0x1f, 0xf8, 0xd2, 0x11, 0xba, 0x4b, 0x00, 0xa0, 0xc9, 0x3e,
            0xc9, 0x3b,
        ];
        // The first two sectors have 512 bytes each.
        let start = read(self.file, 0, 1024)?;
        if start[510..512] != [0x55, 0xaa] {
            return Ok(false);
        }
        let mut slots = start[446..510].as_chunks::<16>().0.iter();
        if slots.any(|slot| slot[4] == EFI && u32_at(slot, 12) != 0) {
            return Ok(true);
        }
        let header = &start[512..];
        if &header[..8] != b"EFI PART" {
            return Ok(false);
        }
        let first = u64::from(u32_at(header, 72)); // Real tables start early.
        let (count, size) = (u32_at(header, 80) as usize, u32_at(header, 84) as usize);
        ensure!(
            u32_at(header, 76) == 0 && (1..=1024).contains(&count) && (128..=1024).contains(&size),
            "invalid partition table on the ISO"
        );
        let entries = read(self.file, first * 512, count * size)?;
        Ok(entries.chunks(size).any(|entry| entry[..16] == EFI_GUID))
    }

    /// Whether UEFI firmware finds a boot loader, either in a hybrid MBR/GPT
    /// EFI system partition or in an El Torito UEFI boot catalog entry (0xef).
    pub fn has_efi_boot(&self) -> Result<bool> {
        Ok(self.has_efi_partition()? || el_torito_platforms(self.file)?.1)
    }

    /// Whether legacy BIOS firmware finds an El Torito boot image (platform 0).
    pub fn has_bios_boot(&self) -> Result<bool> {
        Ok(el_torito_platforms(self.file)?.0)
    }

    /// Join the Rock Ridge `NM` fields of one directory record.
    fn long_name(&self, rec: &[u8]) -> Result<Option<Vec<u8>>> {
        let name_len = rec[32] as usize;
        // A pad byte keeps the system use area on an even offset.
        let start = (33 + name_len + usize::from(name_len.is_multiple_of(2))).min(rec.len());
        let mut area = rec[start..].to_vec();
        let mut name: Option<Vec<u8>> = None;
        // Bounded, because continuation areas can point at each other.
        for _ in 0..8 {
            let mut next = None;
            let mut rest = area.as_slice();
            while rest.len() >= 4 {
                let len = rest[2] as usize;
                if len < 4 || len > rest.len() {
                    break;
                }
                let field = &rest[..len];
                match &field[..2] {
                    // Flags 2 and 4 stand for the current and parent directory.
                    b"NM" if len >= 5 && field[4] & 6 == 0 => {
                        name.get_or_insert_default().extend_from_slice(&field[5..])
                    }
                    b"CE" if len >= 28 => {
                        next = Some((u32_at(field, 4), u32_at(field, 12), u32_at(field, 20)));
                    }
                    b"ST" => break,
                    _ => (),
                }
                rest = &rest[len..];
            }
            let Some((sector, offset, len)) = next else {
                break;
            };
            ensure!(
                u64::from(offset) + u64::from(len) <= SECTOR,
                "invalid ISO record continuation"
            );
            area = read(
                self.file,
                u64::from(sector) * SECTOR + u64::from(offset),
                len as usize,
            )?;
        }
        Ok(name)
    }

    fn entries(&self, dir: &Entry) -> Result<Vec<Entry>> {
        ensure!(dir.directory, "not a directory on the ISO");
        ensure!(
            dir.len as usize <= MAX_DIRECTORY,
            "ISO directory is too large"
        );
        let data = read(self.file, u64::from(dir.sector) * SECTOR, dir.len as usize)?;
        let mut entries = Vec::new();
        // Records never cross a sector. A zero length ends the sector.
        for mut d in data.chunks(SECTOR as usize) {
            while !d.is_empty() && d[0] != 0 {
                let n = d[0] as usize;
                ensure!(
                    n >= 34 && n <= d.len() && 33 + d[32] as usize <= n,
                    "invalid ISO record"
                );
                let rec = &d[..n];
                // The names 0 and 1 are the directory itself and its parent.
                if !matches!(&rec[33..33 + rec[32] as usize], [0] | [1]) {
                    entries.push(Entry::new(rec, self.long_name(rec)?));
                }
                d = &d[n..];
            }
        }
        Ok(entries)
    }

    fn find(&self, path: &str) -> Result<Option<Entry>> {
        let mut at = self.root.clone();
        for part in path.split('/').filter(|p| !p.is_empty()) {
            if !at.directory {
                return Ok(None);
            }
            let entries = self.entries(&at)?;
            let found = entries
                .iter()
                .find(|e| e.long.as_deref() == Some(part.as_bytes()))
                .or_else(|| {
                    entries
                        .iter()
                        .find(|e| e.plain.eq_ignore_ascii_case(part.as_bytes()))
                });
            let Some(entry) = found else { return Ok(None) };
            at = entry.clone();
        }
        Ok(Some(at))
    }

    /// Names of subdirectories directly under `dir`.
    pub(crate) fn dirs(&self, dir: &str) -> Result<Vec<String>> {
        let Some(entry) = self.find(dir)?.filter(|e| e.directory) else {
            return Ok(Vec::new());
        };
        Ok(self
            .entries(&entry)?
            .into_iter()
            .filter(|e| e.directory)
            .filter_map(|e| String::from_utf8(e.long.unwrap_or(e.plain)).ok())
            .collect())
    }

    /// Read a file that the media must contain.
    pub fn require(&self, path: &str) -> Result<Vec<u8>> {
        self.read(path, MAX_BOOT_FILE)?
            .with_context(|| format!("missing {path} on live ISO"))
    }
}

impl BootFs for Iso<'_> {
    fn read(&self, path: &str, cap: usize) -> Result<Option<Vec<u8>>> {
        let Some(entry) = self.find(path)? else {
            return Ok(None);
        };
        ensure!(!entry.directory, "{path} is a directory on the ISO");
        ensure!(entry.len as usize <= cap, "{path} on the ISO is too large");
        read(
            self.file,
            u64::from(entry.sector) * SECTOR,
            entry.len as usize,
        )
        .with_context(|| format!("read {path} from the ISO"))
        .map(Some)
    }

    fn is_file(&self, path: &str) -> Result<bool> {
        Ok(self.find(path)?.is_some_and(|e| !e.directory && e.len != 0))
    }

    fn list(&self, dir: &str) -> Result<Vec<String>> {
        let Some(entry) = self.find(dir)?.filter(|e| e.directory) else {
            return Ok(Vec::new());
        };
        Ok(self
            .entries(&entry)?
            .into_iter()
            .filter(|e| !e.directory)
            .filter_map(|e| String::from_utf8(e.long.unwrap_or(e.plain)).ok())
            .collect())
    }
}

/// Inspect an ISO's El Torito boot catalog and return `(bios, efi)`.
pub(crate) fn el_torito_platforms(file: &File) -> Result<(bool, bool)> {
    let len = file.metadata()?.len();
    if len < 18 * SECTOR {
        return Ok((false, false));
    }
    let record = read(file, 17 * SECTOR, SECTOR as usize)?;
    if !record.starts_with(b"\0CD001\x01EL TORITO SPECIFICATION") {
        return Ok((false, false));
    }
    let catalog = u64::from(u32_at(&record, 0x47)) * SECTOR;
    if catalog.checked_add(SECTOR).is_none_or(|end| end > len) {
        return Ok((false, false));
    }
    let data = read(file, catalog, SECTOR as usize)?;
    let entries = data.as_chunks::<32>().0;
    let validation = entries[0];
    if validation[0] != 0x01 || validation[30..32] != [0x55, 0xaa] {
        return Ok((false, false));
    }
    let checksum = validation
        .as_chunks::<2>()
        .0
        .iter()
        .fold(0u16, |sum, &pair| {
            sum.wrapping_add(u16::from_le_bytes(pair))
        });
    if checksum != 0 {
        return Ok((false, false));
    }
    let (mut bios, mut efi) = (false, false);
    let mut record_platform = |platform: u8, bootable: bool| {
        if bootable {
            match platform {
                0x00 => bios = true,
                0xef => efi = true,
                _ => (),
            }
        }
    };
    record_platform(validation[1], entries[1][0] == 0x88);
    let mut i = 2;
    while i < entries.len() {
        let header = entries[i];
        if !matches!(header[0], 0x90 | 0x91) {
            break;
        }
        let platform = header[1];
        let count = usize::from(u16::from_le_bytes([header[2], header[3]]));
        i += 1;
        for _ in 0..count {
            let Some(entry) = entries.get(i) else {
                break;
            };
            record_platform(platform, entry[0] == 0x88);
            i += 1;
        }
        if header[0] == 0x91 {
            break;
        }
    }
    Ok((bios, efi))
}

pub(crate) fn read(mut file: &File, pos: u64, n: usize) -> Result<Vec<u8>> {
    // Check before allocating. A damaged record can claim up to 4 GiB.
    let end = pos.checked_add(n as u64);
    if n > MAX_BOOT_FILE {
        bail!("boot file too large");
    }
    ensure!(
        end.is_some_and(|end| file.metadata().is_ok_and(|m| end <= m.len())),
        "the ISO ends too early"
    );
    let mut v = vec![0; n];
    file.seek(SeekFrom::Start(pos))?;
    file.read_exact(&mut v)?;
    Ok(v)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::io::Write;

    fn record(name: &[u8], long: Option<&str>, dir: bool, sector: u32, len: u32) -> Vec<u8> {
        let mut rec = vec![0u8; 33];
        rec[2..6].copy_from_slice(&sector.to_le_bytes());
        rec[10..14].copy_from_slice(&len.to_le_bytes());
        rec[25] = if dir { 2 } else { 0 };
        rec[32] = name.len() as u8;
        rec.extend_from_slice(name);
        if name.len().is_multiple_of(2) {
            rec.push(0);
        }
        // Split the long name in two, as a real image does when it runs long.
        if let Some(long) = long {
            let (a, b) = long.as_bytes().split_at(long.len() / 2);
            for (part, more) in [(a, 1), (b, 0)] {
                rec.extend_from_slice(b"NM");
                rec.extend_from_slice(&[5 + part.len() as u8, 1, more]);
                rec.extend_from_slice(part);
            }
        }
        rec[0] = rec.len() as u8;
        rec
    }

    /// Build an image from full paths. Plain names are deliberately useless.
    pub(crate) fn image(label: &str, files: &[(&str, &[u8])]) -> Result<File> {
        #[derive(Default)]
        struct Dir<'a> {
            dirs: Vec<(String, Dir<'a>)>,
            files: Vec<(String, &'a [u8])>,
        }
        fn write(dir: &Dir, out: &mut Vec<(u32, Vec<u8>)>, next: &mut u32) -> (u32, u32) {
            let mut data = record(&[0], None, true, 0, 0);
            data.extend(record(&[1], None, true, 0, 0));
            let mut put = |rec: Vec<u8>| {
                let room = SECTOR as usize - data.len() % SECTOR as usize;
                if rec.len() > room {
                    data.resize(data.len() + room, 0);
                }
                data.extend(rec);
            };
            for (i, (name, sub)) in dir.dirs.iter().enumerate() {
                let (sector, len) = write(sub, out, next);
                put(record(
                    format!("D{i}").as_bytes(),
                    Some(name),
                    true,
                    sector,
                    len,
                ));
            }
            for (i, (name, contents)) in dir.files.iter().enumerate() {
                let sector = *next;
                *next += contents.len().div_ceil(SECTOR as usize).max(1) as u32;
                out.push((sector, contents.to_vec()));
                put(record(
                    format!("F{i}.;1").as_bytes(),
                    Some(name),
                    false,
                    sector,
                    contents.len() as u32,
                ));
            }
            let sector = *next;
            let len = data.len().next_multiple_of(SECTOR as usize);
            data.resize(len, 0);
            *next += (len / SECTOR as usize) as u32;
            out.push((sector, data));
            (sector, len as u32)
        }
        let mut root = Dir::default();
        for (path, contents) in files {
            let mut parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
            let name = parts.pop().unwrap();
            let mut at = &mut root;
            for part in parts {
                let i = at.dirs.iter().position(|d| d.0 == part);
                let i = i.unwrap_or_else(|| {
                    at.dirs.push((part.into(), Dir::default()));
                    at.dirs.len() - 1
                });
                at = &mut at.dirs[i].1;
            }
            at.files.push((name.into(), contents));
        }
        // Reserve sectors 17..19 for tests that attach an El Torito boot record and catalog.
        let (mut out, mut next) = (Vec::new(), 19);
        let (sector, len) = write(&root, &mut out, &mut next);
        let mut pvd = vec![0u8; SECTOR as usize];
        pvd[..6].copy_from_slice(b"\x01CD001");
        pvd[40..72].fill(b' ');
        pvd[40..40 + label.len()].copy_from_slice(label.as_bytes());
        pvd[80..84].copy_from_slice(&next.to_le_bytes());
        pvd[156..190].copy_from_slice(&record(&[0], None, true, sector, len));
        out.push((16, pvd));
        let mut f = tempfile::tempfile()?;
        f.set_len(u64::from(next) * SECTOR)?;
        for (sector, data) in out {
            f.seek(SeekFrom::Start(u64::from(sector) * SECTOR))?;
            f.write_all(&data)?;
        }
        Ok(f)
    }

    /// Write an MBR with a partition of this type, and a GPT if there is one.
    pub(crate) fn partition(mut f: &File, mbr: u8, gpt: Option<[u8; 16]>) -> Result<()> {
        let mut start = vec![0; 3 * 512];
        start[450] = mbr;
        start[458] = 8;
        start[510..512].copy_from_slice(&[0x55, 0xaa]);
        if let Some(kind) = gpt {
            start[512..520].copy_from_slice(b"EFI PART");
            for (at, value) in [(72, 2u32), (80, 4), (84, 128)] {
                start[512 + at..516 + at].copy_from_slice(&value.to_le_bytes());
            }
            start.resize(1024 + 4 * 128, 0);
            start[1024 + 128..1024 + 144].copy_from_slice(&kind);
        }
        f.rewind()?;
        Ok(f.write_all(&start)?)
    }

    /// Write a valid El Torito boot catalog with the given sections.
    pub(crate) fn el_torito(
        mut f: &File,
        default_platform: u8,
        default_bootable: bool,
        sections: &[(u8, bool)],
    ) -> Result<()> {
        let mut br = vec![0u8; SECTOR as usize];
        br[..30].copy_from_slice(b"\0CD001\x01EL TORITO SPECIFICATION");
        br[0x47..0x4b].copy_from_slice(&18u32.to_le_bytes());

        let mut cat = vec![0u8; SECTOR as usize];
        let mut entry0 = [0u8; 32];
        entry0[0] = 0x01;
        entry0[1] = default_platform;
        entry0[30..32].copy_from_slice(&[0x55, 0xaa]);
        let sum = entry0
            .as_chunks::<2>()
            .0
            .iter()
            .fold(0u16, |s, &pair| s.wrapping_add(u16::from_le_bytes(pair)));
        entry0[28..30].copy_from_slice(&sum.wrapping_neg().to_le_bytes());
        cat[..32].copy_from_slice(&entry0);
        if default_bootable {
            cat[32] = 0x88;
        }
        let mut slot = 2;
        for (i, &(platform, bootable)) in sections.iter().enumerate() {
            let last = i + 1 == sections.len();
            cat[slot * 32..slot * 32 + 4].copy_from_slice(&[
                if last { 0x91 } else { 0x90 },
                platform,
                1,
                0,
            ]);
            slot += 1;
            if bootable {
                cat[slot * 32] = 0x88;
            }
            slot += 1;
        }
        if f.metadata()?.len() < 19 * SECTOR {
            f.set_len(19 * SECTOR)?;
        }
        f.seek(SeekFrom::Start(17 * SECTOR))?;
        f.write_all(&br)?;
        f.write_all(&cat)?;
        Ok(())
    }

    #[test]
    fn el_torito_boot_platforms() -> Result<()> {
        let f = image("Test", &[("/a", b"x")])?;
        assert_eq!(el_torito_platforms(&f)?, (false, false));
        assert!(!Iso::open(&f)?.has_bios_boot()?);

        el_torito(&f, 0x00, true, &[])?;
        assert_eq!(el_torito_platforms(&f)?, (true, false));
        assert!(Iso::open(&f)?.has_bios_boot()?);

        el_torito(&f, 0xef, true, &[])?;
        assert_eq!(el_torito_platforms(&f)?, (false, true));
        assert!(!Iso::open(&f)?.has_bios_boot()?);
        assert!(!Iso::open(&f)?.has_efi_partition()?);
        assert!(Iso::open(&f)?.has_efi_boot()?);

        el_torito(&f, 0x00, true, &[(0xef, true)])?;
        assert_eq!(el_torito_platforms(&f)?, (true, true));
        assert!(Iso::open(&f)?.has_bios_boot()?);

        el_torito(&f, 0x00, false, &[(0xef, false)])?;
        assert_eq!(el_torito_platforms(&f)?, (false, false));

        // Corrupt checksum is ignored safely.
        (&f).seek(SeekFrom::Start(18 * SECTOR + 28))?;
        (&f).write_all(&[0xaa, 0xaa])?;
        assert_eq!(el_torito_platforms(&f)?, (false, false));
        Ok(())
    }

    #[test]
    fn efi_boot_loaders() -> Result<()> {
        let f = image("Test", &[("/a", b"x")])?;
        assert!(!Iso::open(&f)?.has_efi_partition()?);
        let esp = *b"\x28\x73\x2a\xc1\x1f\xf8\xd2\x11\xba\x4b\x00\xa0\xc9\x3e\xc9\x3b";
        for (mbr, gpt, expected) in [
            (0x17, None, false),
            (0xef, None, true),
            (0xee, None, false),
            (0xee, Some(esp), true),
            (0xee, Some([7; 16]), false),
            (0xef, Some([7; 16]), true),
        ] {
            partition(&f, mbr, gpt)?;
            assert_eq!(
                Iso::open(&f)?.has_efi_partition()?,
                expected,
                "{mbr:#x} {gpt:?}"
            );
        }
        // Damaged tables end the search instead of reading far too much.
        for (at, value) in [(72, u32::MAX), (76, 1), (80, 0), (80, 1 << 20), (84, 16)] {
            partition(&f, 0xee, Some(esp))?;
            (&f).seek(SeekFrom::Start(512 + at))?;
            (&f).write_all(&value.to_le_bytes())?;
            assert!(
                Iso::open(&f)?.has_efi_partition().is_err(),
                "{at} {value:#x}"
            );
        }
        Ok(())
    }

    #[test]
    fn long_names_paths_and_labels() -> Result<()> {
        // Enough entries to spill the directory into a second sector.
        let names: Vec<String> = (0..60).map(|i| format!("/boot/filler-{i:02}")).collect();
        let mut files: Vec<(&str, &[u8])> = names.iter().map(|n| (n.as_str(), &b"x"[..])).collect();
        files.push(("/arch/boot/x86_64/vmlinuz-linux", b"kernel"));
        files.push(("/boot/last", b"end"));
        let f = image("ARCH_202612", &files)?;
        let iso = Iso::open(&f)?;
        assert_eq!(iso.label(), "ARCH_202612");
        iso.check_complete()?;
        assert_eq!(iso.require("/arch/boot/x86_64/vmlinuz-linux")?, b"kernel");
        assert_eq!(iso.require("boot/last")?, b"end");
        assert_eq!(iso.list("/boot")?.len(), 61);
        assert!(iso.is_file("/boot/filler-59")?);
        // Long names are exact. Only plain names ignore case.
        assert!(!iso.is_file("/boot/LAST")?);
        assert!(iso.is_file("/arch/boot/x86_64/f0")?);
        assert!(!iso.is_file("/boot")? && !iso.is_file("/boot/last/deeper")?);
        assert!(iso.list("/missing")?.is_empty());
        assert!(iso.read("/boot/last", 2).is_err());
        assert!(iso.require("/missing").is_err());
        Ok(())
    }

    #[test]
    fn partial_and_damaged_images_are_refused() -> Result<()> {
        let f = image("X", &[("/a", b"abc")])?;
        let len = f.metadata()?.len();
        f.set_len(len - 1)?;
        assert!(Iso::open(&f)?.check_complete().is_err());
        f.set_len(20)?;
        assert!(Iso::open(&f).is_err());
        assert!(Iso::open(&tempfile::tempfile()?).is_err());

        // The root directory claims more data than the image holds.
        for (sector, len) in [(17, u32::MAX), (u32::MAX, 2048), (17, 5 << 20)] {
            let mut f = image("X", &[("/a", b"abc")])?;
            f.seek(SeekFrom::Start(16 * SECTOR + 156))?;
            f.write_all(&record(&[0], None, true, sector, len))?;
            assert!(Iso::open(&f)?.list("/").is_err());
        }
        // Bad record and name lengths must not index out of bounds.
        for bad in [[33u8, 0], [40, 255], [255, 1]] {
            let mut f = tempfile::tempfile()?;
            f.set_len(18 * SECTOR)?;
            f.seek(SeekFrom::Start(16 * SECTOR))?;
            f.write_all(b"\x01CD001")?;
            f.seek(SeekFrom::Start(16 * SECTOR + 156))?;
            f.write_all(&record(&[0], None, true, 17, 60))?;
            f.seek(SeekFrom::Start(17 * SECTOR))?;
            f.write_all(&bad[..1])?;
            f.seek(SeekFrom::Start(17 * SECTOR + 32))?;
            f.write_all(&bad[1..])?;
            assert!(Iso::open(&f)?.list("/").is_err(), "{bad:?}");
        }
        Ok(())
    }

    #[test]
    fn continuation_loops_end() -> Result<()> {
        let mut f = tempfile::tempfile()?;
        f.set_len(20 * SECTOR)?;
        let mut ce = b"CE\x1c\x01".to_vec();
        for v in [18u32, 0, 28] {
            ce.extend_from_slice(&v.to_le_bytes());
            ce.extend_from_slice(&v.to_be_bytes());
        }
        let mut rec = record(b"F.;1", None, false, 19, 1);
        rec.extend_from_slice(&ce);
        rec[0] = rec.len() as u8;
        for (sector, offset, data) in [
            (16, 0, &b"\x01CD001"[..]),
            (16, 156, &record(&[0], None, true, 17, 2048)[..]),
            (17, 0, &rec[..]),
            (18, 0, &ce[..]),
        ] {
            f.seek(SeekFrom::Start(sector * SECTOR + offset))?;
            f.write_all(data)?;
        }
        assert_eq!(Iso::open(&f)?.list("/")?, ["F"]);
        Ok(())
    }
}
