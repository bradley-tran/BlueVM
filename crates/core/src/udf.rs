//! Read-only reader for the UDF file system (ECMA-167) of Windows images. They
//! show only a note to programs that read ISO 9660. All fields come from an
//! untrusted file.
use crate::iso::{SECTOR, read, u32_at};
use anyhow::{Context, Result, bail, ensure};
use std::fs::File;

const MAX_DIRECTORY: u64 = 4 << 20;
/// Descriptors of the volume, and pieces of one file.
const MAX_DESCRIPTORS: u32 = 64;

fn u16_at(d: &[u8], i: usize) -> u16 {
    u16::from_le_bytes(d[i..i + 2].try_into().unwrap())
}

fn u64_at(d: &[u8], i: usize) -> u64 {
    u64::from_le_bytes(d[i..i + 8].try_into().unwrap())
}

/// The kind of a descriptor, if it has a valid tag.
fn tag(d: &[u8]) -> Option<u16> {
    let sum = d[..16].iter().fold(0u8, |sum, &v| sum.wrapping_add(v));
    (sum.wrapping_sub(d[4]) == d[4]).then(|| u16_at(d, 0))
}

pub struct Udf<'a> {
    file: &'a File,
    /// Byte position and length of the partition.
    start: u64,
    len: u64,
    root: Node,
}

/// A file or directory.
#[derive(Clone)]
pub struct Node {
    pub directory: bool,
    pub len: u64,
    data: Data,
}

#[derive(Clone)]
enum Data {
    /// Small files are stored in their own descriptor.
    Inside(Vec<u8>),
    /// Byte positions in the image and lengths.
    Pieces(Vec<(u64, u64)>),
}

impl Node {
    /// Where a file lies in the image, if it is in one piece.
    pub fn position(&self) -> Option<u64> {
        match &self.data {
            Data::Pieces(p) if p.len() == 1 => Some(p[0].0),
            _ => None,
        }
    }
}

impl<'a> Udf<'a> {
    /// `None` if the image has no such file system.
    pub fn open(file: &'a File) -> Result<Option<Self>> {
        let size = file.metadata()?.len();
        if size < 257 * SECTOR {
            return Ok(None);
        }
        let anchor = read(file, 256 * SECTOR, SECTOR as usize)?;
        if tag(&anchor) != Some(2) || u32_at(&anchor, 12) != 256 {
            return Ok(None);
        }
        let (count, first) = (u32_at(&anchor, 16) / SECTOR as u32, u32_at(&anchor, 20));
        let (mut partition, mut volume) = (None, None);
        for i in 0..count.min(MAX_DESCRIPTORS) {
            let d = read(file, (u64::from(first) + u64::from(i)) * SECTOR, 2048)?;
            match tag(&d) {
                Some(5) => partition = Some((u32_at(&d, 188), u32_at(&d, 192))),
                Some(6) => volume = Some(d),
                Some(8) | None => break,
                _ => (),
            }
        }
        let (Some((start, blocks)), Some(volume)) = (partition, volume) else {
            bail!("the ISO's UDF volume is incomplete");
        };
        // Kinds other than 1 rearrange blocks, as rewritable media need it.
        ensure!(
            u64::from(u32_at(&volume, 212)) == SECTOR && volume[440] == 1,
            "unsupported UDF volume on the ISO"
        );
        let nothing = Node {
            directory: true,
            len: 0,
            data: Data::Inside(Vec::new()),
        };
        let mut udf = Self {
            file,
            start: u64::from(start) * SECTOR,
            len: u64::from(blocks) * SECTOR,
            root: nothing,
        };
        let set = udf.block(u32_at(&volume, 252))?;
        ensure!(tag(&set) == Some(256), "invalid UDF file set on the ISO");
        udf.root = udf.node(u32_at(&set, 404))?;
        ensure!(udf.root.directory, "invalid UDF root directory on the ISO");
        Ok(Some(udf))
    }

    /// Byte position in the image of a part of the partition.
    fn place(&self, block: u32, len: u64) -> Result<u64> {
        let at = u64::from(block) * SECTOR;
        ensure!(
            at + len <= self.len,
            "a UDF block is outside of its partition"
        );
        Ok(self.start + at)
    }

    fn block(&self, block: u32) -> Result<Vec<u8>> {
        read(self.file, self.place(block, SECTOR)?, SECTOR as usize)
    }

    /// Read the descriptor of a file.
    fn node(&self, block: u32) -> Result<Node> {
        let d = self.block(block)?;
        let header = match tag(&d) {
            Some(261) => 176,
            Some(266) => 216,
            _ => bail!("invalid UDF file descriptor on the ISO"),
        };
        let len = u64_at(&d, 56);
        let attributes = u32_at(&d, header - 8) as usize;
        let size = u32_at(&d, header - 4) as usize;
        let list = attributes
            .checked_add(header)
            .and_then(|start| d.get(start..start.checked_add(size)?))
            .context("invalid UDF file descriptor on the ISO")?;
        let step = match d[34] & 7 {
            0 => 8,
            1 => 16,
            3 => {
                ensure!(len <= size as u64, "invalid UDF file size on the ISO");
                return Ok(Node {
                    directory: d[27] == 4,
                    len,
                    data: Data::Inside(list[..len as usize].to_vec()),
                });
            }
            _ => bail!("unsupported UDF file on the ISO"),
        };
        let mut pieces: Vec<(u64, u64)> = Vec::new();
        let mut total = 0;
        for piece in list.chunks_exact(step) {
            let word = u32_at(piece, 0);
            let (kind, bytes) = (word >> 30, u64::from(word & 0x3fff_ffff));
            if bytes == 0 {
                break;
            }
            ensure!(kind == 0, "unsupported UDF file on the ISO");
            let at = self.place(u32_at(piece, 4), bytes)?;
            total += bytes;
            match pieces.last_mut() {
                Some(last) if last.0 + last.1 == at => last.1 += bytes,
                _ => pieces.push((at, bytes)),
            }
        }
        ensure!(total >= len, "invalid UDF file size on the ISO");
        Ok(Node {
            directory: d[27] == 4,
            len,
            data: Data::Pieces(pieces),
        })
    }

    /// Read `n` bytes of a file.
    pub fn read(&self, node: &Node, mut at: u64, mut n: usize) -> Result<Vec<u8>> {
        ensure!(
            at.checked_add(n as u64).is_some_and(|end| end <= node.len),
            "a file on the ISO ends too early"
        );
        let pieces = match &node.data {
            Data::Inside(data) => return Ok(data[at as usize..][..n].to_vec()),
            Data::Pieces(pieces) => pieces,
        };
        let mut out = Vec::new();
        for &(place, len) in pieces {
            if n == 0 {
                break;
            }
            if at >= len {
                at -= len;
                continue;
            }
            let part = n.min(usize::try_from(len - at).unwrap_or(n));
            out.extend(read(self.file, place + at, part)?);
            (at, n) = (0, n - part);
        }
        Ok(out)
    }

    /// Names in a directory and the blocks of their descriptors.
    fn entries(&self, dir: &Node) -> Result<Vec<(String, u32)>> {
        ensure!(dir.len <= MAX_DIRECTORY, "ISO directory is too large");
        let data = self.read(dir, 0, dir.len as usize)?;
        let mut rest = data.as_slice();
        let mut entries = Vec::new();
        while rest.len() >= 38 {
            ensure!(tag(rest) == Some(257), "invalid UDF directory on the ISO");
            let start = 38 + u16_at(rest, 36) as usize;
            let end = start + rest[19] as usize;
            let name = rest
                .get(start..end)
                .context("invalid UDF directory on the ISO")?;
            // Not for deleted entries and the parent directory.
            if rest[18] & 0xc == 0 {
                entries.push((decode(name), u32_at(rest, 24)));
            }
            rest = rest.get(end.next_multiple_of(4)..).unwrap_or_default();
        }
        Ok(entries)
    }

    /// Look a path up without regard to case, as Windows does.
    pub fn find(&self, path: &str) -> Result<Option<Node>> {
        let mut at = self.root.clone();
        for part in path.split('/') {
            if !at.directory {
                return Ok(None);
            }
            let entries = self.entries(&at)?;
            let found = entries
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case(part));
            let Some(&(_, block)) = found else {
                return Ok(None);
            };
            at = self.node(block)?;
        }
        Ok(Some(at))
    }
}

/// The first byte gives the size of a character in bits.
fn decode(name: &[u8]) -> String {
    match name.split_first() {
        Some((8, text)) => text.iter().map(|&c| c as char).collect(),
        Some((16, text)) => {
            let units = text.as_chunks::<2>().0.iter();
            String::from_utf16_lossy(&units.map(|&c| u16::from_be_bytes(c)).collect::<Vec<_>>())
        }
        _ => String::new(),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::io::{Seek, SeekFrom, Write};

    const PARTITION: u32 = 260;

    /// Fill in the tag of a descriptor.
    fn seal(d: &mut [u8], kind: u16, location: u32) {
        d[..2].copy_from_slice(&kind.to_le_bytes());
        d[2] = 2;
        d[12..16].copy_from_slice(&location.to_le_bytes());
        d[4] = 0;
        d[4] = d[..16].iter().fold(0, |sum: u8, &v| sum.wrapping_add(v));
    }

    fn put(d: &mut [u8], at: usize, value: u32) {
        d[at..at + 4].copy_from_slice(&value.to_le_bytes());
    }

    /// Descriptor of a file. Small ones contain their data.
    fn descriptor(block: u32, directory: bool, data: &[u8], place: u32) -> Vec<u8> {
        let mut d = vec![0; SECTOR as usize];
        d[27] = if directory { 4 } else { 5 };
        d[56..64].copy_from_slice(&(data.len() as u64).to_le_bytes());
        let attributes = 24;
        put(&mut d, 168, attributes);
        let list = 176 + attributes as usize;
        if data.len() < 1000 {
            d[34] = 3;
            put(&mut d, 172, data.len() as u32);
            d[list..list + data.len()].copy_from_slice(data);
        } else {
            // Two pieces, because one holds less than 1 GiB in real images.
            put(&mut d, 172, 16);
            put(&mut d, list, SECTOR as u32);
            put(&mut d, list + 4, place);
            put(&mut d, list + 8, data.len() as u32 - SECTOR as u32);
            put(&mut d, list + 12, place + 1);
        }
        seal(&mut d, 261, block);
        d
    }

    /// An image with these files. Paths have at most one directory level per
    /// separator, and parents come first.
    pub(crate) fn image(files: &[(&str, &[u8])]) -> Vec<u8> {
        #[derive(Default)]
        struct Dir {
            entries: Vec<(String, u32)>,
        }
        let mut blocks: Vec<u8> = vec![0; 2 * SECTOR as usize];
        let mut next = 2u32;
        let mut dirs = std::collections::BTreeMap::<String, (u32, Dir)>::new();
        dirs.insert(String::new(), (1, Dir::default()));
        let write = |blocks: &mut Vec<u8>, at: u32, data: &[u8]| {
            let at = at as usize * SECTOR as usize;
            let end = at + data.len().next_multiple_of(SECTOR as usize);
            blocks.resize(blocks.len().max(end), 0);
            blocks[at..at + data.len()].copy_from_slice(data);
        };
        for (path, data) in files {
            let parts: Vec<_> = path.split('/').collect();
            let mut parent = String::new();
            for part in &parts[..parts.len() - 1] {
                let path = format!("{parent}/{part}");
                if !dirs.contains_key(&path) {
                    let entry = (part.to_string(), next);
                    dirs.get_mut(&parent).unwrap().1.entries.push(entry);
                    dirs.insert(path.clone(), (next, Dir::default()));
                    next += 1;
                }
                parent = path;
            }
            let entry = (parts[parts.len() - 1].to_string(), next);
            dirs.get_mut(&parent).unwrap().1.entries.push(entry);
            write(&mut blocks, next, &descriptor(next, false, data, next + 1));
            if data.len() >= 1000 {
                write(&mut blocks, next + 1, data);
                next += data.len().div_ceil(SECTOR as usize) as u32;
            }
            next += 1;
        }
        for (block, dir) in dirs.values() {
            let mut data = Vec::new();
            let mut entry = |name: &[u8], flags: u8, block: u32| {
                let mut d = vec![0; (38 + name.len()).next_multiple_of(4)];
                d[18] = flags;
                d[19] = name.len() as u8;
                put(&mut d, 24, block);
                d[38..38 + name.len()].copy_from_slice(name);
                seal(&mut d, 257, 0);
                data.extend(d);
            };
            entry(&[], 0xa, 1);
            entry(b"\x08deleted", 4, 0xffff);
            for (i, (name, block)) in dir.entries.iter().enumerate() {
                // Both forms of names.
                let raw: Vec<u8> = if i % 2 == 0 {
                    [8].into_iter().chain(name.bytes()).collect()
                } else {
                    let wide = name.encode_utf16().flat_map(u16::to_be_bytes);
                    [16].into_iter().chain(wide).collect()
                };
                entry(&raw, 0, *block);
            }
            write(&mut blocks, *block, &descriptor(*block, true, &data, next));
            if data.len() >= 1000 {
                write(&mut blocks, next, &data);
                next += data.len().div_ceil(SECTOR as usize) as u32;
            }
        }
        // The file set.
        let mut set = vec![0; SECTOR as usize];
        put(&mut set, 404, 1);
        seal(&mut set, 256, 0);
        write(&mut blocks, 0, &set);

        let mut out = vec![0; PARTITION as usize * SECTOR as usize];
        let mut descriptor = |at: u32, kind: u16, values: &[(usize, u32)]| {
            let d = &mut out[at as usize * SECTOR as usize..][..SECTOR as usize];
            for &(place, value) in values {
                put(d, place, value);
            }
            seal(d, kind, at);
        };
        descriptor(256, 2, &[(16, 3 * SECTOR as u32), (20, 257)]);
        let size = (blocks.len() / SECTOR as usize) as u32;
        descriptor(257, 5, &[(188, PARTITION), (192, size)]);
        descriptor(
            258,
            6,
            &[
                (212, SECTOR as u32),
                (248, SECTOR as u32),
                (252, 0),
                (440, 0x601),
            ],
        );
        descriptor(259, 8, &[]);
        out.extend(blocks);
        out
    }

    pub(crate) fn file(image: &[u8]) -> Result<File> {
        let mut file = tempfile::tempfile()?;
        file.write_all(image)?;
        file.seek(SeekFrom::Start(0))?;
        Ok(file)
    }

    #[test]
    fn files_in_all_forms() -> Result<()> {
        let large: Vec<u8> = (0..9000u32).flat_map(|v| v.to_le_bytes()).collect();
        let names: Vec<_> = (0..60).map(|i| format!("many/file{i}")).collect();
        let mut files = vec![
            ("Small.txt", &b"text"[..]),
            ("a/B/large.bin", &large),
            ("a/empty", b""),
        ];
        files.extend(names.iter().map(|n| (n.as_str(), n.as_bytes())));
        let file = file(&image(&files))?;
        let udf = Udf::open(&file)?.unwrap();
        for (name, data) in &files {
            let node = udf.find(&name.to_uppercase())?.unwrap();
            assert!(!node.directory, "{name}");
            assert_eq!(udf.read(&node, 0, data.len())?, *data);
        }
        let node = udf.find("a/b/large.bin")?.unwrap();
        // Adjacent pieces count as one.
        let at = node.position().unwrap();
        assert_eq!(read(&file, at, large.len())?, large);
        assert_eq!(udf.read(&node, 2000, 3000)?, large[2000..5000]);
        assert!(udf.read(&node, 35_999, 2).is_err());
        assert!(udf.find("a/b")?.unwrap().directory);
        for missing in ["b", "a/c", "small.txt/x", "deleted", "a/b/large"] {
            assert!(udf.find(missing)?.is_none(), "{missing}");
        }
        Ok(())
    }

    #[test]
    fn damaged_images_end_in_errors() -> Result<()> {
        let data = vec![7; 5000];
        let good = image(&[("a/file", &data), ("small", b"x")]);
        let look = |image: &[u8]| -> Result<()> {
            let file = file(image)?;
            if let Some(udf) = Udf::open(&file)? {
                for name in ["a/file", "small", "a"] {
                    if let Some(node) = udf.find(name)? {
                        udf.read(&node, 0, node.len.min(1 << 20) as usize)?;
                    }
                }
            }
            Ok(())
        };
        look(&good)?;
        assert!(Udf::open(&file(&good[..100_000])?)?.is_none());
        assert!(look(&good[..good.len() - 4096]).is_err());
        // Change bytes in all descriptors. Repaired tags let more of them pass.
        let mut seed = 1u32;
        let mut random = |n: usize| {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (seed >> 8) as usize % n
        };
        let mut errors = 0;
        for _ in 0..3000 {
            let mut bad = good.clone();
            let sector = 256 + random(good.len() / 2048 - 256);
            for _ in 0..1 + random(4) {
                bad[sector * 2048 + random(460)] = random(256) as u8;
            }
            let d = &mut bad[sector * 2048..][..2048];
            let (kind, at) = (
                u16_at(&good, sector * 2048),
                u32_at(&good, sector * 2048 + 12),
            );
            seal(d, kind, at);
            errors += usize::from(look(&bad).is_err());
        }
        assert!(errors > 100, "{errors}");
        Ok(())
    }
}
