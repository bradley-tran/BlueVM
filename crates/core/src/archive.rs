//! The format of exported VMs: a header, and records with the parts of files.
//! It knows nothing about VMs. All input is untrusted.
//!
//! The header has the key of the file, which a password protects. Each record is
//! encrypted on its own, and its number is the nonce, so a record that is
//! changed, moved, repeated or missing does not go unnoticed. Without a password
//! the key is readable, and the encryption only detects damage.
//!
//! The first record is the manifest. Parts of files follow in ascending order,
//! without areas that are zero. The last record says that nothing is missing.
use crate::{
    pipeline,
    secret::{self, Key, Nonce, Tag},
};
use anyhow::{Context, Result, bail, ensure};
use argon2::{Algorithm, Argon2, Params};
use serde::{Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use std::{
    io::{ErrorKind, Read, Write},
    sync::Mutex,
};

const MAGIC: [u8; 8] = *b"BLUEVMEX";
const VERSION: u32 = 1;
/// Most bytes of a file in one record.
pub const PART: usize = 1 << 20;
const MAX_MANIFEST: usize = 16 << 20;

const DAMAGED: &str = "the exported file is damaged";
pub const INCOMPLETE: &str = "the exported file is incomplete";
pub const WRONG_PASSWORD: &str = "wrong password";
pub const NEEDS_PASSWORD: &str = "the exported file needs a password";

/// How much work it is to try a password: KiB of memory and passes over it.
/// This takes about half a second.
const COST: (u32, u32) = if cfg!(test) { (64, 1) } else { (256 << 10, 3) };
/// A file must not make BlueVM use more than this.
const MAX_COST: (u32, u32) = (2 << 20, 20);

const PLAIN: u32 = 0;
const ARGON2ID: u32 = 1;
const HEADER: usize = 112;
const CHECKSUM: usize = 16;

/// Reads the header of a file, which everybody can.
pub struct Header([u8; HEADER]);

impl Header {
    /// Make the key of a new file.
    fn new(password: Option<&str>) -> Result<(Self, Key)> {
        let mut bytes = [0; secret::KEY];
        secret::random(&mut bytes)?;
        let key = Key::new(&bytes)?;
        let mut header = [0; HEADER];
        header[..8].copy_from_slice(&MAGIC);
        header[8..12].copy_from_slice(&VERSION.to_le_bytes());
        let kind = if password.is_some() { ARGON2ID } else { PLAIN };
        header[12..16].copy_from_slice(&kind.to_le_bytes());
        if let Some(password) = password {
            header[16..20].copy_from_slice(&COST.0.to_le_bytes());
            header[20..24].copy_from_slice(&COST.1.to_le_bytes());
            secret::random(&mut header[24..40])?;
            let outer = password_key(&header, password)?;
            // The salt is new, so this key has no other use.
            let tag = outer.encrypt(Nonce::default(), &header[..40], &mut bytes)?;
            header[72..88].copy_from_slice(&tag);
        }
        header[40..72].copy_from_slice(&bytes);
        let mut header = Self(header);
        let sum = header.checksum();
        header.0[HEADER - CHECKSUM..].copy_from_slice(&sum);
        Ok((header, key))
    }

    /// This only tells a damaged header from a wrong password.
    fn checksum(&self) -> [u8; CHECKSUM] {
        let sum = Sha256::digest(&self.0[..HEADER - CHECKSUM]);
        sum[..CHECKSUM].try_into().unwrap()
    }

    pub fn read(file: &mut impl Read) -> Result<Self> {
        let mut header = Self([0; HEADER]);
        let mut at = 0;
        while at < HEADER {
            match file.read(&mut header.0[at..]) {
                Ok(0) => break,
                Ok(n) => at += n,
                Err(e) if e.kind() == ErrorKind::Interrupted => (),
                Err(e) => return Err(e).context("read the exported file"),
            }
        }
        ensure!(header.0[..8] == MAGIC, "this is not an exported VM");
        ensure!(at == HEADER, INCOMPLETE);
        ensure!(
            header.word(8) <= VERSION,
            "a newer version of BlueVM exported this VM"
        );
        ensure!(
            header.checksum() == header.0[HEADER - CHECKSUM..]
                && header.word(8) != 0
                && header.word(12) <= ARGON2ID,
            DAMAGED
        );
        Ok(header)
    }

    fn word(&self, at: usize) -> u32 {
        word(&self.0, at)
    }

    pub fn needs_password(&self) -> bool {
        self.word(12) != PLAIN
    }

    fn key(&self, password: Option<&str>) -> Result<Key> {
        let mut bytes: [u8; secret::KEY] = self.0[40..72].try_into().unwrap();
        if self.needs_password() {
            let password = password.context(NEEDS_PASSWORD)?;
            let tag = self.0[72..88].try_into().unwrap();
            password_key(&self.0, password)?
                .decrypt(Nonce::default(), &self.0[..40], &mut bytes, &tag)
                .map_err(|_| anyhow::anyhow!(WRONG_PASSWORD))?;
        }
        Key::new(&bytes)
    }
}

fn word(data: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(data[at..at + 4].try_into().unwrap())
}

fn password_key(header: &[u8; HEADER], password: &str) -> Result<Key> {
    let (memory, passes) = (word(header, 16), word(header, 20));
    ensure!(memory <= MAX_COST.0 && passes <= MAX_COST.1, DAMAGED);
    let mut key = [0; secret::KEY];
    let failed = |e| anyhow::anyhow!("cannot use the password: {e}");
    let params = Params::new(memory, passes, 1, Some(key.len())).map_err(failed)?;
    Argon2::new(Algorithm::Argon2id, argon2::Version::V0x13, params)
        .hash_password_into(password.as_bytes(), &header[24..40], &mut key)
        .map_err(failed)?;
    Key::new(&key)
}

const MANIFEST: u8 = 0;
const DATA: u8 = 1;
const END: u8 = 2;
/// In front of the data: kind, whether it is compressed, number of the file,
/// position in it and length.
const HEAD: usize = 1 + 1 + 4 + 8 + 4;
const COMPRESSED: u8 = 1;
/// In front of each record: its length without this and the tag.
const LENGTH: usize = 4;
const TAG: usize = size_of::<Tag>();

/// A part of a file.
#[derive(Debug, PartialEq, Eq)]
pub struct Part {
    /// Its position in the manifest.
    pub file: u32,
    pub at: u64,
    pub data: Vec<u8>,
}

fn nonce(number: u64) -> Nonce {
    let mut nonce = Nonce::default();
    nonce[..8].copy_from_slice(&number.to_le_bytes());
    nonce
}

struct Sealer<'a> {
    key: Key,
    zstd: zstd::bulk::Compressor<'a>,
}

impl Sealer<'_> {
    fn new(key: &Key) -> Result<Self> {
        Ok(Self {
            key: key.duplicate()?,
            // Higher levels take several times as long for a few percent.
            zstd: zstd::bulk::Compressor::new(1)?,
        })
    }

    /// The complete record.
    fn seal(&mut self, number: u64, kind: u8, part: &Part) -> Result<Vec<u8>> {
        let len = part.data.len();
        let mut record = vec![0; LENGTH + HEAD + len];
        // Without room for the result, it would not be smaller.
        let packed = self
            .zstd
            .compress_to_buffer(&part.data, &mut record[LENGTH + HEAD..]);
        let (flag, size) = match packed {
            Ok(size) if size < len => (COMPRESSED, size),
            _ => {
                record[LENGTH + HEAD..].copy_from_slice(&part.data);
                (0, len)
            }
        };
        record.truncate(LENGTH + HEAD + size);
        let head = &mut record[LENGTH..];
        (head[0], head[1]) = (kind, flag);
        head[2..6].copy_from_slice(&part.file.to_le_bytes());
        head[6..14].copy_from_slice(&part.at.to_le_bytes());
        head[14..18].copy_from_slice(&(len as u32).to_le_bytes());
        let length = ((HEAD + size) as u32).to_le_bytes();
        record[..LENGTH].copy_from_slice(&length);
        let tag = self
            .key
            .encrypt(nonce(number), &length, &mut record[LENGTH..])?;
        record.extend(tag);
        Ok(record)
    }
}

struct Opener<'a> {
    key: Key,
    zstd: zstd::bulk::Decompressor<'a>,
}

impl Opener<'_> {
    fn new(key: &Key) -> Result<Self> {
        Ok(Self {
            key: key.duplicate()?,
            zstd: zstd::bulk::Decompressor::new()?,
        })
    }

    fn open(&mut self, number: u64, mut record: Vec<u8>) -> Result<(u8, Part)> {
        let (length, body) = record.split_at_mut(LENGTH);
        let (body, tag) = body.split_at_mut(body.len() - TAG);
        let tag = Tag::try_from(&*tag).unwrap();
        self.key
            .decrypt(nonce(number), length, body, &tag)
            .context(DAMAGED)?;
        let (head, data) = body.split_at(HEAD);
        let len = word(head, 14) as usize;
        let max = if head[0] == MANIFEST {
            MAX_MANIFEST
        } else {
            PART
        };
        ensure!(len <= max, DAMAGED);
        let data = match head[1] {
            0 => data.to_vec(),
            COMPRESSED => self.zstd.decompress(data, len).context(DAMAGED)?,
            _ => bail!(DAMAGED),
        };
        ensure!(data.len() == len, DAMAGED);
        let part = Part {
            file: word(head, 2),
            at: u64::from_le_bytes(head[6..14].try_into().unwrap()),
            data,
        };
        Ok((head[0], part))
    }
}

/// Write everything. `parts` hands over the parts in ascending order and stops
/// when that returns false. `progress` receives the bytes of each part.
pub fn write(
    mut file: impl Write,
    password: Option<&str>,
    manifest: &impl Serialize,
    parts: impl FnOnce(&mut dyn FnMut(Part) -> bool) -> Result<()> + Send,
    mut progress: impl FnMut(u64) -> Result<()>,
) -> Result<()> {
    const WRITE: &str = "write the exported file";
    let (header, key) = Header::new(password)?;
    file.write_all(&header.0).context(WRITE)?;
    let manifest = Part {
        file: 0,
        at: 0,
        data: serde_json::to_vec(manifest)?,
    };
    ensure!(manifest.data.len() <= MAX_MANIFEST, "too many snapshots");
    let mut sealer = Sealer::new(&key)?;
    file.write_all(&sealer.seal(0, MANIFEST, &manifest)?)
        .context(WRITE)?;
    let mut count = 1;
    pipeline::run(
        |job| {
            let mut number = 0;
            parts(&mut |part| {
                number += 1;
                job((number, part))
            })
        },
        || {
            let mut sealer = Sealer::new(&key)?;
            Ok(move |(number, part): (u64, Part)| {
                debug_assert!(part.data.len() <= PART);
                Ok((sealer.seal(number, DATA, &part)?, part.data.len() as u64))
            })
        },
        |(record, bytes)| {
            file.write_all(&record).context(WRITE)?;
            count += 1;
            progress(bytes)
        },
    )?;
    let end = Part {
        file: 0,
        at: count,
        data: Vec::new(),
    };
    file.write_all(&sealer.seal(count, END, &end)?)
        .context(WRITE)?;
    file.flush().context(WRITE)
}

/// The records of a file one after another, still encrypted.
struct Records<F> {
    file: F,
    number: u64,
}

impl<F: Read> Records<F> {
    /// Nothing is left after the last one.
    fn next(&mut self) -> Result<Option<(u64, Vec<u8>)>> {
        let max = if self.number == 0 { MAX_MANIFEST } else { PART };
        let mut length = [0; LENGTH];
        match self.fill(&mut length)? {
            0 => return Ok(None),
            LENGTH => (),
            _ => bail!(INCOMPLETE),
        }
        let len = u32::from_le_bytes(length) as usize;
        ensure!((HEAD..=HEAD + max).contains(&len), DAMAGED);
        let mut record = vec![0; LENGTH + len + TAG];
        record[..LENGTH].copy_from_slice(&length);
        ensure!(self.fill(&mut record[LENGTH..])? == len + TAG, INCOMPLETE);
        self.number += 1;
        Ok(Some((self.number - 1, record)))
    }

    fn fill(&mut self, data: &mut [u8]) -> Result<usize> {
        let mut at = 0;
        while at < data.len() {
            match self.file.read(&mut data[at..]) {
                Ok(0) => break,
                Ok(n) => at += n,
                Err(e) if e.kind() == ErrorKind::Interrupted => (),
                Err(e) => return Err(e).context("read the exported file"),
            }
        }
        Ok(at)
    }
}

/// An open file whose manifest has been read.
pub struct Reader<F> {
    records: Mutex<Records<F>>,
    key: Key,
}

impl<F: Read + Send> Reader<F> {
    pub fn open<M: DeserializeOwned>(
        header: &Header,
        file: F,
        password: Option<&str>,
    ) -> Result<(Self, M)> {
        let key = header.key(password)?;
        let mut records = Records { file, number: 0 };
        let (number, record) = records.next()?.context(INCOMPLETE)?;
        let (kind, part) = Opener::new(&key)?.open(number, record)?;
        ensure!(kind == MANIFEST, DAMAGED);
        let manifest = serde_json::from_slice(&part.data)
            .context("a newer version of BlueVM exported this VM, or the file is damaged")?;
        let records = Mutex::new(records);
        Ok((Self { records, key }, manifest))
    }

    /// Hand over all parts. `size` returns the size of a file in the manifest.
    /// Only after success is it certain that nothing is missing. `progress`
    /// receives the bytes that each part takes in the exported file.
    pub fn parts(
        self,
        size: impl Fn(u32) -> Option<u64>,
        mut take: impl FnMut(Part) -> Result<()>,
        mut progress: impl FnMut(u64) -> Result<()>,
    ) -> Result<()> {
        let mut records = self.records.into_inner().unwrap();
        let mut after = (0, 0);
        let mut count = 1;
        let mut ended = false;
        pipeline::run(
            move |job| {
                while let Some(record) = records.next()? {
                    if !job(record) {
                        break;
                    }
                }
                Ok(())
            },
            || {
                let mut opener = Opener::new(&self.key)?;
                Ok(move |(number, record): (u64, Vec<u8>)| {
                    let bytes = record.len() as u64;
                    Ok((opener.open(number, record)?, bytes))
                })
            },
            |((kind, part), bytes)| {
                ensure!(!ended, DAMAGED);
                match kind {
                    DATA => {
                        // No part can overwrite another one.
                        let end = part.at.checked_add(part.data.len() as u64);
                        let end = end.context(DAMAGED)?;
                        ensure!(
                            (part.file, part.at) >= after
                                && !part.data.is_empty()
                                && size(part.file).is_some_and(|size| end <= size),
                            DAMAGED
                        );
                        after = (part.file, end);
                        count += 1;
                        take(part)?;
                    }
                    END => {
                        ensure!(part.at == count, DAMAGED);
                        ended = true;
                    }
                    _ => bail!(DAMAGED),
                }
                progress(bytes)
            },
        )?;
        ensure!(ended, INCOMPLETE);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type Files = Vec<Vec<u8>>;

    fn part(file: u32, at: u64, data: &[u8]) -> Part {
        Part {
            file,
            at,
            data: data.to_vec(),
        }
    }

    fn export(password: Option<&str>, parts: Vec<Part>) -> Result<Vec<u8>> {
        let mut file = Vec::new();
        write(
            &mut file,
            password,
            &[3 * PART as u64, 100],
            |job| {
                parts.into_iter().all(job);
                Ok(())
            },
            |_| Ok(()),
        )?;
        Ok(file)
    }

    fn import(mut file: &[u8], password: Option<&str>) -> Result<Files> {
        let header = Header::read(&mut file)?;
        let (reader, sizes): (_, Vec<u64>) = Reader::open(&header, file, password)?;
        let mut files: Files = sizes.iter().map(|&size| vec![0; size as usize]).collect();
        reader.parts(
            |file| sizes.get(file as usize).copied(),
            |part| {
                files[part.file as usize][part.at as usize..][..part.data.len()]
                    .copy_from_slice(&part.data);
                Ok(())
            },
            |_| Ok(()),
        )?;
        Ok(files)
    }

    /// Data that compresses, data that does not, and holes.
    fn sample() -> Result<(Vec<Part>, Files)> {
        let mut noise = vec![0; PART];
        secret::random(&mut noise)?;
        let parts = vec![
            part(0, 0, &[7; PART]),
            part(0, PART as u64 + 512, &noise[..PART - 512]),
            part(1, 99, &[1]),
        ];
        let mut files = vec![vec![0; 3 * PART], vec![0; 100]];
        for part in &parts {
            files[part.file as usize][part.at as usize..][..part.data.len()]
                .copy_from_slice(&part.data);
        }
        Ok((parts, files))
    }

    fn error(file: &[u8], password: Option<&str>) -> String {
        format!("{:#}", import(file, password).unwrap_err())
    }

    /// Where each record starts, and the end.
    fn records(file: &[u8]) -> Vec<usize> {
        let mut starts = vec![HEADER];
        while let at = *starts.last().unwrap()
            && at < file.len()
        {
            starts.push(at + LENGTH + word(file, at) as usize + TAG);
        }
        starts
    }

    #[test]
    fn files_survive_with_and_without_a_password() -> Result<()> {
        for password in [None, Some("påss wörd")] {
            let (parts, files) = sample()?;
            let file = export(password, parts)?;
            assert!(file.len() < PART + 1000, "{}", file.len());
            assert_eq!(import(&file, password)?, files);
            let header = Header::read(&mut &file[..])?;
            assert_eq!(header.needs_password(), password.is_some());
        }
        // A VM can also have nothing but zeros.
        let empty = export(None, Vec::new())?;
        assert_eq!(import(&empty, None)?, [vec![0; 3 * PART], vec![0; 100]]);
        Ok(())
    }

    #[test]
    fn a_wrong_password_is_no_damage() -> Result<()> {
        let mut file = export(Some("right"), sample()?.0)?;
        assert_eq!(error(&file, None), NEEDS_PASSWORD);
        for wrong in ["", "Right", "right "] {
            assert_eq!(error(&file, Some(wrong)), WRONG_PASSWORD);
        }
        for at in [12, 16, 30, 50, 80, 100] {
            file[at] ^= 1;
            assert_eq!(error(&file, Some("right")), DAMAGED, "{at}");
            file[at] ^= 1;
        }
        // Everything that the file contains is unreadable.
        let secret = export(Some("right"), vec![part(1, 0, b"BLUEVM-SECRET")])?;
        assert!(!secret.windows(13).any(|w| w == b"BLUEVM-SECRET"));
        Ok(())
    }

    #[test]
    fn a_header_cannot_ask_for_too_much() -> Result<()> {
        let file = export(Some("right"), Vec::new())?;
        for (at, value) in [(16, MAX_COST.0 + 1), (20, MAX_COST.1 + 1), (16, u32::MAX)] {
            let mut header = Header(file[..HEADER].try_into()?);
            header.0[at..at + 4].copy_from_slice(&value.to_le_bytes());
            let sum = header.checksum();
            header.0[HEADER - CHECKSUM..].copy_from_slice(&sum);
            let file = [&header.0[..], &file[HEADER..]].concat();
            assert_eq!(error(&file, Some("right")), DAMAGED);
        }
        Ok(())
    }

    #[test]
    fn other_files_and_versions_explain_themselves() -> Result<()> {
        let mut file = export(None, Vec::new())?;
        assert!(error(b"", None).contains("not an exported VM"));
        assert!(error(&[0; 500], None).contains("not an exported VM"));
        assert_eq!(error(&file[..50], None), INCOMPLETE);
        file[8] = 2;
        assert!(error(&file, None).contains("newer version"));
        Ok(())
    }

    #[test]
    fn records_belong_to_their_place() -> Result<()> {
        let file = export(None, sample()?.0)?;
        let at = records(&file);
        assert_eq!(at.len(), 6);
        let record = |i: usize| &file[at[i]..at[i + 1]];
        let with = |order: &[usize]| -> Vec<u8> {
            let records = order.iter().flat_map(|&i| record(i));
            file[..HEADER].iter().chain(records).copied().collect()
        };
        assert_eq!(with(&[0, 1, 2, 3, 4]), file);
        for order in [
            &[1, 0, 2, 3, 4][..],
            &[0, 2, 1, 3, 4],
            &[0, 1, 1, 2, 3, 4],
            &[0, 1, 2, 4],
            &[0, 1, 2, 3, 4, 4],
            &[0, 1, 2, 3, 4, 1],
        ] {
            assert_eq!(error(&with(order), None), DAMAGED_RECORD, "{order:?}");
        }
        // Another file has another key.
        let other = export(None, sample()?.0)?;
        let mut mixed = file.clone();
        mixed[at[2]..at[3]].copy_from_slice(&other[at[2]..at[3]]);
        assert_eq!(error(&mixed, None), DAMAGED_RECORD);
        for at in (HEADER..file.len())
            .step_by(100_003)
            .chain(at[..5].to_vec())
        {
            let mut changed = file.clone();
            changed[at] ^= 1;
            assert!(import(&changed, None).is_err(), "{at}");
        }
        Ok(())
    }
    const DAMAGED_RECORD: &str = "the exported file is damaged: the file is damaged";

    #[test]
    fn a_file_that_ends_early_is_incomplete() -> Result<()> {
        let file = export(None, sample()?.0)?;
        let at = records(&file);
        for end in [
            HEADER,
            at[1],
            at[2],
            at[4],
            at[2] + 2,
            at[2] + 100,
            file.len() - 1,
        ] {
            assert_eq!(error(&file[..end], None), INCOMPLETE, "{end}");
        }
        // It is too long as well if something follows the end.
        let long = [&file[..], &[0; 40]].concat();
        assert!(import(&long, None).is_err());
        Ok(())
    }

    #[test]
    fn parts_stay_inside_their_files() -> Result<()> {
        for parts in [
            vec![part(2, 0, &[1])],
            vec![part(1, 100, &[1])],
            vec![part(1, 90, &[1; 11])],
            vec![part(0, u64::MAX, &[1])],
            vec![part(1, 5, &[])],
            vec![part(1, 5, &[1; 5]), part(1, 9, &[1])],
            vec![part(1, 5, &[1]), part(0, 5, &[1])],
        ] {
            assert_eq!(error(&export(None, parts)?, None), DAMAGED);
        }
        Ok(())
    }

    #[test]
    fn a_failure_stops_both_directions() -> Result<()> {
        let canceled = || anyhow::anyhow!("canceled");
        let result = write(
            &mut Vec::new(),
            None,
            &0,
            |job| {
                while job(part(0, 0, &[1; 1000])) {}
                Ok(())
            },
            |_| Err(canceled()),
        );
        assert_eq!(result.unwrap_err().to_string(), "canceled");
        let file = export(None, sample()?.0)?;
        let mut rest = &file[..];
        let header = Header::read(&mut rest)?;
        let (reader, sizes): (_, Vec<u64>) = Reader::open(&header, rest, None)?;
        let size = |file| sizes.get(file as usize).copied();
        let result = reader.parts(size, |_| Err(canceled()), |_| Ok(()));
        assert_eq!(result.unwrap_err().to_string(), "canceled");
        Ok(())
    }
}
