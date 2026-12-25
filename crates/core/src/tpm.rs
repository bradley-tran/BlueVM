//! The file with the permanent memory of a VM's TPM. The key of an encrypted
//! guest disk can depend on it, so it must survive a power cut at any time, and
//! no other user can read it.
//!
//! The first page has the key of the file. Two copies of the memory follow, and
//! each write replaces the older one.
use crate::{
    disk,
    secret::{self, Key, Nonce, Tag},
};
use anyhow::{Context, Result, ensure};
use std::{fs::File, os::windows::fs::FileExt, path::Path};

const MAGIC: [u8; 8] = *b"BLUEVTPM";
const VERSION: u32 = 1;
const PAGE: usize = 4096;
/// Size of the TPM's memory.
pub const TPM_MEMORY: usize = 8 * PAGE;
const COPY: usize = PAGE + TPM_MEMORY;
const FILE: usize = PAGE + 2 * COPY;
/// In front of each copy: number of the write, nonce and tag.
const HEAD: usize = 8 + size_of::<Nonce>() + size_of::<Tag>();

pub struct TpmFile {
    file: File,
    key: Key,
    /// Counts the writes. It decides which copy is newer.
    writes: u64,
    tag: Tag,
}

impl TpmFile {
    /// Create the file of a new TPM, which has no memory yet.
    pub fn create(path: &Path) -> Result<()> {
        let key = Key::create()?;
        let stored = key.stored();
        let mut data = vec![0; FILE];
        data[..8].copy_from_slice(&MAGIC);
        data[8..12].copy_from_slice(&VERSION.to_le_bytes());
        data[12..16].copy_from_slice(&(stored.len() as u32).to_le_bytes());
        data[16..PAGE]
            .get_mut(..stored.len())
            .context("the key is too long")?
            .copy_from_slice(stored);
        let file = File::create_new(path).context("create the TPM of this VM")?;
        write_all(&file, &data, 0)?;
        Ok(file.sync_all()?)
    }

    /// Returns the memory as well, unless the TPM is new.
    pub fn open(path: &Path) -> Result<(Self, Option<Vec<u8>>)> {
        disk::regular(path).context("the file with the TPM of this VM is missing")?;
        let data = std::fs::read(path).context("read the TPM of this VM")?;
        ensure!(
            data.len() == FILE && data[..8] == MAGIC,
            "the file with the TPM of this VM is damaged"
        );
        let word = |at: usize| u32::from_le_bytes(data[at..at + 4].try_into().unwrap());
        ensure!(
            word(8) == VERSION,
            "a newer version of BlueVM created the TPM of this VM"
        );
        let stored = data[16..PAGE].get(..word(12) as usize);
        let key = Key::open(stored.context(secret::DAMAGED)?)?;
        let copies = [0, 1].map(|i| &data[PAGE + i * COPY..][..COPY]);
        let writes = copies.map(|copy| u64::from_le_bytes(copy[..8].try_into().unwrap()));
        let newest = usize::from(writes[1] > writes[0]);
        let mut found = (0, Tag::default(), None);
        // An interrupted write leaves the older copy.
        for i in [newest, 1 - newest] {
            let (number, rest) = copies[i].split_at(8);
            let (nonce, rest) = rest.split_at(size_of::<Nonce>());
            let (tag, _) = rest.split_at(size_of::<Tag>());
            let tag = tag.try_into().unwrap();
            let mut memory = copies[i][PAGE..].to_vec();
            if writes[i] != 0
                && key
                    .decrypt(nonce.try_into().unwrap(), number, &mut memory, &tag)
                    .is_ok()
            {
                found = (writes[i], tag, Some(memory));
                break;
            }
        }
        let (writes, tag, memory) = match found {
            // Not even the first write is complete, so nobody used this TPM.
            (_, _, None) if writes[newest] <= 1 => (0, Tag::default(), None),
            (_, _, None) => anyhow::bail!("the file with the TPM of this VM is damaged"),
            found => found,
        };
        let file = Self::handle(path)?;
        let opened = Self {
            file,
            key,
            writes,
            tag,
        };
        Ok((opened, memory))
    }

    fn handle(path: &Path) -> Result<File> {
        let file = File::options().write(true).open(path);
        file.context("open the TPM of this VM")
    }

    /// Replace the memory. It is on the drive once this returns.
    pub fn write(&mut self, memory: &[u8]) -> Result<()> {
        ensure!(memory.len() == TPM_MEMORY, "wrong size of the TPM's memory");
        let writes = self.writes + 1;
        let mut nonce = Nonce::default();
        secret::random(&mut nonce)?;
        let mut data = vec![0; COPY];
        let (head, body) = data.split_at_mut(PAGE);
        body.copy_from_slice(memory);
        let number = writes.to_le_bytes();
        let tag = self.key.encrypt(nonce, &number, body)?;
        head[..HEAD].copy_from_slice(&[&number[..], &nonce, &tag].concat());
        write_all(&self.file, &data, PAGE + (writes % 2) as usize * COPY)?;
        self.file.sync_data().context("save the TPM of this VM")?;
        (self.writes, self.tag) = (writes, tag);
        Ok(())
    }

    /// Differs after each write. A copy of the file has the same one.
    pub fn tag(&self) -> Tag {
        self.tag
    }

    /// Write to this copy of the file from now on.
    pub fn move_to(&mut self, path: &Path) -> Result<()> {
        self.file = Self::handle(path)?;
        Ok(())
    }
}

fn write_all(file: &File, mut data: &[u8], at: usize) -> Result<()> {
    let mut at = at as u64;
    while !data.is_empty() {
        let n = file
            .seek_write(data, at)
            .context("save the TPM of this VM")?;
        ensure!(n > 0, "could not save the TPM of this VM");
        at += n as u64;
        data = &data[n..];
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn memory_survives_an_interrupted_write() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("tpm.bin");
        TpmFile::create(&path)?;
        assert!(TpmFile::create(&path).is_err());
        let (mut file, memory) = TpmFile::open(&path)?;
        assert!(memory.is_none());
        let mut before = fs::read(&path)?;
        for turn in 1..=5u8 {
            file.write(&[turn; TPM_MEMORY])?;
            let after = fs::read(&path)?;
            assert!(!after.windows(16).any(|w| w == [turn; 16]));
            // Any part of the new data can be missing.
            for done in [0, 1, 7, 9, 30, 4096, 5000, COPY - 1, COPY] {
                let at = PAGE + usize::from(turn % 2) * COPY;
                let mut cut = before.clone();
                cut[at..at + done].copy_from_slice(&after[at..at + done]);
                fs::write(&path, &cut)?;
                let expected = match done {
                    COPY => Some(turn),
                    _ => (turn > 1).then(|| turn - 1),
                };
                let (_, memory) = TpmFile::open(&path)?;
                let expected = expected.map(|value| vec![value; TPM_MEMORY]);
                assert!(memory == expected, "{turn} {done}");
            }
            fs::write(&path, &after)?;
            before = after;
        }
        assert!(file.write(&[0; 100]).is_err());
        Ok(())
    }

    #[test]
    fn unusable_files_are_not_replaced() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("tpm.bin");
        let error = |what: &str| {
            let error = format!("{:#}", TpmFile::open(&path).err().unwrap());
            assert!(error.contains(what), "{error}");
        };
        error("missing");
        TpmFile::create(&path)?;
        let (mut file, _) = TpmFile::open(&path)?;
        file.write(&[1; TPM_MEMORY])?;
        file.write(&[2; TPM_MEMORY])?;
        let good = fs::read(&path)?;
        for (at, what) in [(0, "damaged"), (8, "newer version"), (70, "same PC")] {
            let mut bad = good.clone();
            bad[at] ^= 2;
            fs::write(&path, &bad)?;
            error(what);
        }
        let mut bad = good.clone();
        for copy in 0..2 {
            bad[PAGE + copy * COPY + 5000] ^= 1;
        }
        fs::write(&path, &bad)?;
        error("damaged");
        fs::write(&path, &good[..FILE - 1])?;
        error("damaged");
        fs::write(&path, &good)?;
        assert_eq!(TpmFile::open(&path)?.1, Some(vec![2; TPM_MEMORY]));
        Ok(())
    }

    #[test]
    fn copies_are_independent() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let [path, copy] = ["tpm.bin", "copy.bin"].map(|name| dir.path().join(name));
        TpmFile::create(&path)?;
        let (mut file, _) = TpmFile::open(&path)?;
        file.write(&[1; TPM_MEMORY])?;
        fs::copy(&path, &copy)?;
        assert_eq!(TpmFile::open(&copy)?.0.tag(), file.tag());
        file.move_to(&copy)?;
        file.write(&[2; TPM_MEMORY])?;
        let (old, memory) = TpmFile::open(&path)?;
        assert_eq!(memory, Some(vec![1; TPM_MEMORY]));
        assert_ne!(old.tag(), file.tag());
        let (new, memory) = TpmFile::open(&copy)?;
        assert_eq!(memory, Some(vec![2; TPM_MEMORY]));
        assert_eq!(new.tag(), file.tag());
        Ok(())
    }
}
