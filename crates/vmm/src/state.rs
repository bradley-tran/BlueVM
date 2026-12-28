//! The saved state file. A preamble page is followed by packed non-zero guest
//! pages, device blobs and a JSON header. Disk I/O bypasses the Windows cache
//! so that saving a large VM does not push other programs out of memory.
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    fs::{File, OpenOptions},
    os::windows::fs::{FileExt, OpenOptionsExt},
    path::Path,
    sync::mpsc::sync_channel,
};
use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_NO_BUFFERING;

/// Change this whenever a saved device or the file layout changes. Guest
/// memory is only valid together with exactly these devices.
const FORMAT: u32 = 3;
/// v0.16 and v0.17. Everything that their states lack has a default.
const OLDEST_FORMAT: u32 = 2;
const MAGIC: [u8; 8] = *b"BLUEVMST";
const USED: [u8; 8] = *b"BLUEVMXX";
const PAGE: usize = 4096;
const CHUNK_PAGES: usize = 1024;
const BUFFERS: usize = 3;
const MAX_HEADER: u64 = 1 << 30;

#[derive(Clone)]
#[repr(C, align(4096))]
struct Page([u8; PAGE]);

/// Sector-aligned memory, as unbuffered file access requires.
struct Buffer(Vec<Page>);
impl Buffer {
    fn new(pages: usize) -> Self {
        Self(vec![Page([0; PAGE]); pages])
    }
    fn bytes(&mut self, pages: usize) -> &mut [u8] {
        let len = self.0[..pages].len() * PAGE;
        // SAFETY: Page is plain bytes without padding.
        unsafe { std::slice::from_raw_parts_mut(self.0.as_mut_ptr().cast(), len) }
    }
}

/// Consecutive non-zero guest pages: first page and page count.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
struct Run(u32, u32);

#[derive(Serialize, Deserialize)]
struct Header<T> {
    memory: u64,
    runs: Vec<Run>,
    blobs: Vec<u64>,
    chunks: Vec<u32>,
    state: T,
}

fn is_zero(page: &[u8]) -> bool {
    page.as_chunks::<16>()
        .0
        .iter()
        .fold(0, |acc, &b| acc | u128::from_ne_bytes(b))
        == 0
}

fn scan(memory: &[u8]) -> Vec<Run> {
    let mut runs: Vec<Run> = Vec::new();
    for (i, page) in memory.as_chunks::<PAGE>().0.iter().enumerate() {
        if is_zero(page) {
            continue;
        }
        match runs.last_mut() {
            Some(run) if (run.0 + run.1) as usize == i => run.1 += 1,
            _ => runs.push(Run(i as u32, 1)),
        }
    }
    runs
}

fn open(path: &Path, write: bool) -> Result<File> {
    let mut options = OpenOptions::new();
    if write {
        options.write(true).create_new(true);
    } else {
        options.read(true);
    }
    Ok(options
        .share_mode(0)
        .custom_flags(FILE_FLAG_NO_BUFFERING)
        .open(path)?)
}

fn write_all(file: &File, mut at: u64, mut data: &[u8]) -> std::io::Result<()> {
    while !data.is_empty() {
        let n = file.seek_write(data, at)?;
        if n == 0 || !n.is_multiple_of(PAGE) {
            return Err(std::io::ErrorKind::WriteZero.into());
        }
        at += n as u64;
        data = &data[n..];
    }
    Ok(())
}

fn read_all(file: &File, mut at: u64, mut data: &mut [u8]) -> std::io::Result<()> {
    while !data.is_empty() {
        let n = file.seek_read(data, at)?;
        if n == 0 || !n.is_multiple_of(PAGE) {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        at += n as u64;
        data = &mut data[n..];
    }
    Ok(())
}

/// Write a complete, flushed file. The caller renames it into place, and
/// removes it after an error. `progress` receives pages written and in total.
pub fn write<T: Serialize>(
    path: &Path,
    memory: &[u8],
    blobs: &[&[u8]],
    state: T,
    progress: &(dyn Fn(u64, u64) + Sync),
) -> Result<u64> {
    ensure!(memory.len().is_multiple_of(PAGE), "unaligned guest memory");
    let runs = scan(memory);
    let blob_pages: usize = blobs.iter().map(|b| b.len().div_ceil(PAGE)).sum();
    let pages = runs.iter().map(|r| r.1 as usize).sum::<usize>() + blob_pages;
    let file = open(path, true).context("create the saved state file")?;
    // Reserve the space now, before spending time on a file that cannot fit.
    file.set_len(((pages + 1) * PAGE) as u64)
        .context("reserve disk space for the saved state")?;

    // Every source page in file order. Only a blob's last page can be short.
    let mut source = runs
        .iter()
        .flat_map(|r| memory[r.0 as usize * PAGE..][..r.1 as usize * PAGE].chunks(PAGE))
        .chain(blobs.iter().flat_map(|b| b.chunks(PAGE)));
    let mut chunks = Vec::with_capacity(pages.div_ceil(CHUNK_PAGES));
    // Gather and checksum pages here while a second thread writes them.
    std::thread::scope(|scope| -> Result<()> {
        let (full_tx, full_rx) = sync_channel::<(Buffer, usize)>(BUFFERS);
        let (free_tx, free_rx) = sync_channel::<Buffer>(BUFFERS);
        for _ in 0..BUFFERS {
            let _ = free_tx.send(Buffer::new(CHUNK_PAGES));
        }
        let file = &file;
        let writer = scope.spawn(move || -> std::io::Result<()> {
            let mut done = 0;
            for (mut buffer, count) in full_rx {
                write_all(file, ((done + 1) * PAGE) as u64, buffer.bytes(count))?;
                done += count;
                progress(done as u64, pages as u64);
                let _ = free_tx.send(buffer);
            }
            Ok(())
        });
        let mut left = pages;
        while left != 0 {
            let count = left.min(CHUNK_PAGES);
            // The writer drops its end after an error, which join reports.
            let Ok(mut buffer) = free_rx.recv() else {
                break;
            };
            let data = buffer.bytes(count);
            for (dst, src) in data.as_chunks_mut::<PAGE>().0.iter_mut().zip(&mut source) {
                dst[..src.len()].copy_from_slice(src);
                dst[src.len()..].fill(0);
            }
            chunks.push(crc32c::crc32c(data));
            if full_tx.send((buffer, count)).is_err() {
                break;
            }
            left -= count;
        }
        drop(full_tx);
        writer
            .join()
            .map_err(|_| anyhow::anyhow!("saved state writer panicked"))?
            .context("write the saved state")
    })?;

    let header = serde_json::to_vec(&Header {
        memory: memory.len() as u64,
        runs,
        blobs: blobs.iter().map(|b| b.len() as u64).collect(),
        chunks,
        state,
    })?;
    let mut buffer = Buffer::new(header.len().div_ceil(PAGE).max(1));
    let count = buffer.0.len();
    let at = ((pages + 1) * PAGE) as u64;
    buffer.bytes(count)[..header.len()].copy_from_slice(&header);
    write_all(&file, at, buffer.bytes(count)).context("write the saved state")?;
    // Without this page the file is not recognized, so it goes last.
    let mut first = Buffer::new(1);
    let page = first.bytes(1);
    page[..8].copy_from_slice(&MAGIC);
    page[8..12].copy_from_slice(&FORMAT.to_le_bytes());
    page[12..16].copy_from_slice(&crc32c::crc32c(&header).to_le_bytes());
    page[16..24].copy_from_slice(&at.to_le_bytes());
    page[24..32].copy_from_slice(&(header.len() as u64).to_le_bytes());
    file.sync_all().context("flush the saved state")?;
    write_all(&file, 0, first.bytes(1)).context("write the saved state")?;
    file.sync_all().context("flush the saved state")?;
    Ok(at + (count * PAGE) as u64)
}

/// Make sure that a state cannot be read again, even after a power cut.
pub fn mark_used(path: &Path) -> Result<()> {
    let file = OpenOptions::new()
        .write(true)
        .share_mode(0)
        .custom_flags(FILE_FLAG_NO_BUFFERING)
        .open(path)
        .context("open the saved state")?;
    let mut page = Buffer::new(1);
    page.bytes(1)[..8].copy_from_slice(&USED);
    write_all(&file, 0, page.bytes(1)).context("invalidate the saved state")?;
    file.sync_all().context("invalidate the saved state")?;
    Ok(())
}

pub fn is_used(path: &Path) -> Result<bool> {
    let mut magic = [0; 8];
    let file = File::open(path).context("open the saved state")?;
    let n = file.seek_read(&mut magic, 0)?;
    Ok(n == magic.len() && magic == USED)
}

pub struct Reader<T> {
    file: File,
    header: Header<T>,
}

const DAMAGED: &str = "the saved state is damaged";

impl<T: DeserializeOwned> Reader<T> {
    pub fn open(path: &Path) -> Result<Self> {
        let file = open(path, false).context("open the saved state")?;
        let len = file.metadata()?.len();
        ensure!(len >= PAGE as u64, DAMAGED);
        let mut first = Buffer::new(1);
        read_all(&file, 0, first.bytes(1)).context("read the saved state")?;
        let page = first.bytes(1);
        let word = |at: usize| u32::from_le_bytes(page[at..at + 4].try_into().unwrap());
        let long = |at: usize| u64::from_le_bytes(page[at..at + 8].try_into().unwrap());
        ensure!(page[..8] == MAGIC, DAMAGED);
        ensure!(
            (OLDEST_FORMAT..=FORMAT).contains(&word(8)),
            "another version of BlueVM saved this state. Resume it with that version"
        );
        let (crc, at, size) = (word(12), long(16), long(24));
        let pages = size.div_ceil(PAGE as u64);
        ensure!(
            at.is_multiple_of(PAGE as u64)
                && size <= MAX_HEADER
                && at.checked_add(pages * PAGE as u64) == Some(len),
            DAMAGED
        );
        let mut buffer = Buffer::new(pages as usize);
        read_all(&file, at, buffer.bytes(pages as usize)).context("read the saved state")?;
        let bytes = &buffer.bytes(pages as usize)[..size as usize];
        ensure!(crc32c::crc32c(bytes) == crc, DAMAGED);
        let header: Header<T> = serde_json::from_slice(bytes).context(DAMAGED)?;
        ensure!(
            at == (header.pages() + 1) * PAGE as u64
                && header.chunks.len() as u64 == header.pages().div_ceil(CHUNK_PAGES as u64),
            DAMAGED
        );
        Ok(Self { file, header })
    }

    pub fn state(&self) -> &T {
        &self.header.state
    }

    /// Fill zeroed guest memory. Returns the state and the blobs in their saved
    /// order, and closes the file.
    pub fn load(self, memory: &mut [u8]) -> Result<(T, Vec<Vec<u8>>)> {
        let (file, header) = (&self.file, &self.header);
        ensure!(
            header.memory == memory.len() as u64,
            "guest memory size mismatch"
        );
        let mut blobs: Vec<Vec<u8>> = header
            .blobs
            .iter()
            .map(|&len| vec![0; len as usize])
            .collect();
        // Disjoint target pages in file order.
        let mut targets = Vec::with_capacity(header.runs.len() + blobs.len());
        let (mut rest, mut position) = (memory, 0usize);
        for run in &header.runs {
            let start = run.0 as usize * PAGE;
            let len = run.1 as usize * PAGE;
            ensure!(
                start >= position && start - position + len <= rest.len(),
                DAMAGED
            );
            let (run, after) = rest[start - position..].split_at_mut(len);
            targets.push(run);
            (rest, position) = (after, start + len);
        }
        targets.extend(blobs.iter_mut().map(Vec::as_mut_slice));
        let mut target = targets.into_iter().flat_map(|t| t.chunks_mut(PAGE));
        let total = header.pages();
        std::thread::scope(|scope| -> Result<()> {
            let (full_tx, full_rx) = sync_channel::<(Buffer, usize)>(BUFFERS);
            let (free_tx, free_rx) = sync_channel::<Buffer>(BUFFERS);
            for _ in 0..BUFFERS {
                let _ = free_tx.send(Buffer::new(CHUNK_PAGES));
            }
            let reader = scope.spawn(move || -> std::io::Result<()> {
                let mut done = 0;
                while done != total {
                    let count = (total - done).min(CHUNK_PAGES as u64);
                    let Ok(mut buffer) = free_rx.recv() else {
                        break;
                    };
                    let bytes = buffer.bytes(count as usize);
                    read_all(file, (done + 1) * PAGE as u64, bytes)?;
                    done += count;
                    if full_tx.send((buffer, count as usize)).is_err() {
                        break;
                    }
                }
                Ok(())
            });
            let mut done = 0;
            let mut damaged = false;
            for (&crc, (mut buffer, count)) in header.chunks.iter().zip(&full_rx) {
                let data = buffer.bytes(count);
                if crc32c::crc32c(data) != crc {
                    damaged = true;
                    break;
                }
                for (src, dst) in data.as_chunks::<PAGE>().0.iter().zip(&mut target) {
                    dst.copy_from_slice(&src[..dst.len()]);
                }
                done += count as u64;
                let _ = free_tx.send(buffer);
            }
            // Unblock the reader before waiting for it.
            drop((full_rx, free_tx));
            reader
                .join()
                .map_err(|_| anyhow::anyhow!("saved state reader panicked"))?
                .context("read the saved state")?;
            ensure!(!damaged && done == total, DAMAGED);
            Ok(())
        })?;
        Ok((self.header.state, blobs))
    }
}

impl<T> Header<T> {
    fn pages(&self) -> u64 {
        self.runs.iter().map(|r| u64::from(r.1)).sum::<u64>()
            + self
                .blobs
                .iter()
                .map(|len| len.div_ceil(PAGE as u64))
                .sum::<u64>()
    }
}

/// Name the plain fields of a device that belong in a state file. Generates a
/// struct for them and the methods that copy them out of and into the device.
macro_rules! saved {
    ($(#[$doc:meta])* $vis:vis struct $name:ident of $device:ty { $($(#[$attr:meta])* $field:ident: $ty:ty),* $(,)? }) => {
        $(#[$doc])*
        #[derive(serde::Serialize, serde::Deserialize)]
        $vis struct $name { $($(#[$attr])* $field: $ty),* }
        impl $device {
            fn save_fields(&self) -> $name {
                $name { $($field: self.$field.clone()),* }
            }
            fn load_fields(&mut self, saved: $name) {
                $(self.$field = saved.$field;)*
            }
        }
    };
}
pub(crate) use saved;

/// Serde support for byte arrays with more than 32 elements.
pub mod array {
    use serde::{Deserialize, Deserializer, Serialize, Serializer, de::Error};
    pub fn serialize<const N: usize, S: Serializer>(v: &[u8; N], s: S) -> Result<S::Ok, S::Error> {
        v.as_slice().serialize(s)
    }
    pub fn deserialize<'de, const N: usize, D: Deserializer<'de>>(
        d: D,
    ) -> Result<[u8; N], D::Error> {
        let bytes = Vec::<u8>::deserialize(d)?;
        bytes
            .try_into()
            .map_err(|_| D::Error::custom("wrong array length"))
    }
}

/// Send a device's state through JSON, as the state file does.
#[cfg(test)]
pub(crate) fn reload<T: Serialize + DeserializeOwned>(saved: T) -> T {
    serde_json::from_slice(&serde_json::to_vec(&saved).unwrap()).unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn image() -> Vec<u8> {
        let mut memory = vec![0u8; 3000 * PAGE];
        // Scattered pages, a run across a chunk boundary, and the last page.
        for page in (0..400).step_by(2).chain(600..1900).chain([2999]) {
            let i = page * PAGE + page % PAGE;
            memory[i] = page as u8 | 1;
        }
        memory
    }

    #[test]
    fn round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state");
        let memory = image();
        let blobs = [vec![7u8; 10_000], vec![], vec![9; PAGE]];
        let slices: Vec<&[u8]> = blobs.iter().map(Vec::as_slice).collect();
        let seen = AtomicU64::new(0);
        let size = write(&path, &memory, &slices, "devices".to_string(), &|n, _| {
            seen.store(n, Ordering::Relaxed)
        })
        .unwrap();
        assert_eq!(size, std::fs::metadata(&path).unwrap().len());
        assert_eq!(seen.load(Ordering::Relaxed), 200 + 1300 + 1 + 3 + 1);
        // Zero pages cost nothing.
        assert!(size < 1600 * PAGE as u64);
        let reader = Reader::<String>::open(&path).unwrap();
        assert_eq!(reader.state(), "devices");
        let mut loaded = vec![0; memory.len()];
        let (state, loaded_blobs) = reader.load(&mut loaded).unwrap();
        assert_eq!((state.as_str(), &loaded_blobs[..]), ("devices", &blobs[..]));
        assert!(loaded == memory);
        let reader = Reader::<String>::open(&path).unwrap();
        assert!(reader.load(&mut vec![0; PAGE]).is_err());
        // An existing file is never replaced.
        assert!(write(&path, &memory, &[], (), &|_, _| ()).is_err());
    }

    #[test]
    fn empty_memory() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state");
        write(&path, &[0; 4 * PAGE], &[], 5u32, &|_, _| ()).unwrap();
        let reader = Reader::<u32>::open(&path).unwrap();
        let mut loaded = vec![0; 4 * PAGE];
        assert_eq!(reader.load(&mut loaded).unwrap(), (5, vec![]));
        assert_eq!(loaded, vec![0; 4 * PAGE]);
        assert!(!is_used(&path).unwrap());
        mark_used(&path).unwrap();
        assert!(is_used(&path).unwrap() && Reader::<u32>::open(&path).is_err());
    }

    #[test]
    fn damage_is_detected() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state");
        let memory = image();
        write(&path, &memory, &[], (), &|_, _| ()).unwrap();
        let good = std::fs::read(&path).unwrap();
        let load = |bytes: &[u8]| -> Result<()> {
            std::fs::write(&path, bytes)?;
            Reader::<()>::open(&path)?.load(&mut vec![0; memory.len()])?;
            Ok(())
        };
        load(&good).unwrap();
        // First data page, second chunk, and the header.
        for at in [PAGE + 9, 1200 * PAGE, good.len() - 2 * PAGE] {
            let mut bad = good.clone();
            bad[at] ^= 1;
            assert!(load(&bad).is_err(), "{at}");
        }
        for len in [0, 100, PAGE, good.len() - PAGE] {
            assert!(load(&good[..len]).is_err(), "{len}");
        }
        let mut unfinished = good.clone();
        unfinished[..PAGE].fill(0);
        assert!(load(&unfinished).is_err());
        for format in [OLDEST_FORMAT as u8 - 1, FORMAT as u8 + 1] {
            let mut other = good.clone();
            other[8] = format;
            let error = load(&other).unwrap_err().to_string();
            assert!(error.contains("another version"), "{error}");
        }
        let mut older = good;
        older[8] = OLDEST_FORMAT as u8;
        load(&older).unwrap();
    }
}
