//! The saved state file. A preamble page is followed by packed non-zero guest
//! pages, device blobs and a JSON header. Disk I/O bypasses the Windows cache
//! so that saving a large VM does not push other programs out of memory.
//!
//! Memory contains secrets, such as the keys of encrypted disks. Since v0.23
//! everything but the preamble is encrypted.
use crate::{lock, pages::PIECE};
use anyhow::{Context, Result, ensure};
use bluevm_core::{
    ENCRYPTED_STATE,
    secret::{Key, Nonce, Tag},
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    fs::{File, OpenOptions},
    ops::Range,
    os::windows::fs::{FileExt, OpenOptionsExt},
    path::Path,
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
        mpsc::{Sender, channel},
    },
    time::Instant,
};
use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_NO_BUFFERING;

// Guest memory is only valid together with exactly the saved devices. A new
// number is needed whenever they or the file layout change.
//
// 2: v0.16 and v0.17. Everything that their states lack has a default.
// 3: v0.18 to v0.22 without firmware
// 4: v0.21 and v0.22 with UEFI firmware
// 5: v0.22 with a Windows guest
// 6: `ENCRYPTED_STATE`, v0.23 for all VMs
// 7: v0.24 and v0.25. Installed guests have a DVD drive.
// 8: v0.26. The sound device can have a microphone.
// 9: v0.27. The guest has a device that returns memory to Windows.
// 10: v0.29. Legacy BIOS firmware (SeaBIOS), VGA text mode, and ELCR state.
const FORMAT: u32 = 10;
const OLDEST_FORMAT: u32 = 2;
const MAGIC: [u8; 8] = *b"BLUEVMST";
const PAGE: usize = 4096;
const CHUNK_PAGES: usize = 1024;
const WORKERS: usize = 3;
/// More threads do not find or return memory any faster.
const SCANNERS: usize = 4;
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
    /// CRC32C of each chunk, if the file is not encrypted.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    chunks: Vec<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    tags: Vec<Tag>,
    state: T,
}

fn is_zero(page: &[u8]) -> bool {
    page.as_chunks::<16>()
        .0
        .iter()
        .fold(0, |acc, &b| acc | u128::from_ne_bytes(b))
        == 0
}

/// Gets each range of memory that contains only zeros, on several threads.
/// Reading a page that nobody has used makes Windows provide memory for it, and
/// this is the chance to return that.
pub type Zeros<'a> = &'a (dyn Fn(Range<usize>) + Sync);

/// Find the pages that have to be saved.
fn scan(memory: &[u8], zeros: Zeros) -> Vec<Run> {
    let work = |part: usize| {
        let first = part * (PIECE / PAGE);
        let pages = memory[part * PIECE..].as_chunks::<PAGE>().0;
        let pages = &pages[..pages.len().min(PIECE / PAGE)];
        let mut runs: Vec<Run> = Vec::new();
        let mut position = 0;
        for same in pages.chunk_by(|a, b| is_zero(a) == is_zero(b)) {
            let start = first + position;
            position += same.len();
            if is_zero(&same[0]) {
                zeros(start * PAGE..(first + position) * PAGE);
            } else {
                runs.push(Run(start as u32, same.len() as u32));
            }
        }
        runs
    };
    let next = AtomicUsize::new(0);
    let mut parts = Vec::new();
    std::thread::scope(|scope| {
        let worker = || {
            let mut parts = Vec::new();
            loop {
                let part = next.fetch_add(1, Ordering::Relaxed);
                if part * PIECE >= memory.len() {
                    return parts;
                }
                parts.push((part, work(part)));
            }
        };
        let threads: Vec<_> = (0..SCANNERS).map(|_| scope.spawn(worker)).collect();
        for thread in threads {
            parts.extend(thread.join().expect("a search for zeros panicked"));
        }
    });
    parts.sort_by_key(|(part, _)| *part);
    let mut runs: Vec<Run> = Vec::new();
    for run in parts.into_iter().flat_map(|(_, runs)| runs) {
        match runs.last_mut() {
            Some(last) if last.0 + last.1 == run.0 => last.1 += run.1,
            _ => runs.push(run),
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

/// Split pages in file order into chunks for the threads: number of the chunk,
/// and its pages.
struct Chunks<I> {
    pages: I,
    next: usize,
    total: usize,
}
impl<I: Iterator> Chunks<I> {
    fn new(pages: I, total: usize) -> Mutex<Self> {
        let next = 0;
        Mutex::new(Self { pages, next, total })
    }
}
impl<I: Iterator> Iterator for Chunks<I> {
    type Item = (usize, Vec<I::Item>);
    fn next(&mut self) -> Option<Self::Item> {
        let left = self.total.checked_sub(self.next * CHUNK_PAGES)?;
        let pages: Vec<_> = self.pages.by_ref().take(left.min(CHUNK_PAGES)).collect();
        self.next += 1;
        (!pages.is_empty()).then(|| (self.next - 1, pages))
    }
}

/// Handle all chunks on several threads, and return the results in order.
/// Encryption then does not hold up the drive.
fn for_each_chunk<I: Iterator + Send, W: Send, R: Send>(
    chunks: &Mutex<Chunks<I>>,
    workers: Vec<W>,
    work: impl Fn(&mut W, usize, Vec<I::Item>) -> Result<R> + Sync,
) -> Result<Vec<R>> {
    let run = |mut worker: W| {
        let mut results = Vec::new();
        loop {
            let chunk = lock(chunks).next();
            let Some((index, pages)) = chunk else {
                return Ok(results);
            };
            match work(&mut worker, index, pages) {
                Ok(result) => results.push((index, result)),
                Err(error) => {
                    // The others need not go on.
                    lock(chunks).total = 0;
                    return Err(error);
                }
            }
        }
    };
    let mut results = std::thread::scope(|scope| {
        let threads: Vec<_> = workers
            .into_iter()
            .map(|worker| scope.spawn(|| run(worker)))
            .collect();
        let mut all = Vec::new();
        for thread in threads {
            all.extend(
                thread
                    .join()
                    .map_err(|_| anyhow::anyhow!("a thread for the saved state panicked"))??,
            );
        }
        anyhow::Ok(all)
    })?;
    results.sort_by_key(|(index, _)| *index);
    Ok(results.into_iter().map(|(_, result)| result).collect())
}

/// The key belongs to one file, so the number of a chunk is only used once.
fn nonce(chunk: u64) -> Nonce {
    let mut nonce = Nonce::default();
    nonce[..8].copy_from_slice(&chunk.to_le_bytes());
    nonce
}
const HEADER: u64 = u64::MAX;

/// Write a complete, flushed file, encrypted with a key that no other file has.
/// The caller renames it into place, and removes it after an error. `progress`
/// receives pages written and in total.
pub fn write<T: Serialize>(
    path: &Path,
    key: &Key,
    memory: &[u8],
    blobs: &[&[u8]],
    state: T,
    zeros: Zeros,
    progress: &(dyn Fn(u64, u64) + Sync),
) -> Result<u64> {
    let (found, rest) = channel();
    let rest = Mutex::new(rest);
    std::thread::scope(|scope| {
        // Returning memory takes longer than finding it, so it goes on during
        // the rest of the work.
        for _ in 0..SCANNERS {
            scope.spawn(|| {
                loop {
                    let Ok(run) = lock(&rest).recv() else {
                        break;
                    };
                    zeros(run);
                }
            });
        }
        write_found(path, key, memory, blobs, state, found, progress)
    })
}

fn write_found<T: Serialize>(
    path: &Path,
    key: &Key,
    memory: &[u8],
    blobs: &[&[u8]],
    state: T,
    found: Sender<Range<usize>>,
    progress: &(dyn Fn(u64, u64) + Sync),
) -> Result<u64> {
    ensure!(memory.len().is_multiple_of(PAGE), "unaligned guest memory");
    let began = Instant::now();
    let runs = scan(memory, &|run| found.send(run).unwrap_or_default());
    drop(found);
    let search = began.elapsed();
    let blob_pages: usize = blobs.iter().map(|b| b.len().div_ceil(PAGE)).sum();
    let pages = runs.iter().map(|r| r.1 as usize).sum::<usize>() + blob_pages;
    let file = open(path, true).context("create the saved state file")?;
    // Reserve the space now, before spending time on a file that cannot fit.
    file.set_len(((pages + 1) * PAGE) as u64)
        .context("reserve disk space for the saved state")?;

    // Every source page in file order. Only a blob's last page can be short.
    let source = runs
        .iter()
        .flat_map(|r| memory[r.0 as usize * PAGE..][..r.1 as usize * PAGE].chunks(PAGE))
        .chain(blobs.iter().flat_map(|b| b.chunks(PAGE)));
    let workers = (0..WORKERS)
        .map(|_| Ok((key.duplicate()?, Buffer::new(CHUNK_PAGES))))
        .collect::<Result<_>>()?;
    let done = Mutex::new(0);
    let tags = for_each_chunk(
        &Chunks::new(source, pages),
        workers,
        |(key, buffer), index, source| {
            let data = buffer.bytes(source.len());
            for (dst, src) in data.as_chunks_mut::<PAGE>().0.iter_mut().zip(&source) {
                dst[..src.len()].copy_from_slice(src);
                dst[src.len()..].fill(0);
            }
            let tag = key.encrypt(nonce(index as u64), &[], data)?;
            let at = (index * CHUNK_PAGES + 1) * PAGE;
            write_all(&file, at as u64, data).context("write the saved state")?;
            let mut done = lock(&done);
            *done += source.len() as u64;
            progress(*done, pages as u64);
            Ok(tag)
        },
    )?;
    tracing::debug!(?search, write = ?began.elapsed() - search, "wrote the memory");

    let header = serde_json::to_vec(&Header {
        memory: memory.len() as u64,
        runs,
        blobs: blobs.iter().map(|b| b.len() as u64).collect(),
        chunks: Vec::new(),
        tags,
        state,
    })?;
    let mut buffer = Buffer::new(header.len().div_ceil(PAGE).max(1));
    let count = buffer.0.len();
    let at = ((pages + 1) * PAGE) as u64;
    let mut first = Buffer::new(1);
    let page = first.bytes(1);
    page[..8].copy_from_slice(&MAGIC);
    page[8..12].copy_from_slice(&FORMAT.to_le_bytes());
    page[16..24].copy_from_slice(&at.to_le_bytes());
    page[24..32].copy_from_slice(&(header.len() as u64).to_le_bytes());
    let data = &mut buffer.bytes(count)[..header.len()];
    data.copy_from_slice(&header);
    let tag = key.encrypt(nonce(HEADER), &page[..32], data)?;
    page[32..48].copy_from_slice(&tag);
    let stored = key.stored();
    page[48..52].copy_from_slice(&(stored.len() as u32).to_le_bytes());
    page[52..]
        .get_mut(..stored.len())
        .context("the key is too long")?
        .copy_from_slice(stored);
    write_all(&file, at, buffer.bytes(count)).context("write the saved state")?;
    file.sync_all().context("flush the saved state")?;
    // Without this page the file is not recognized, so it goes last.
    write_all(&file, 0, first.bytes(1)).context("write the saved state")?;
    file.sync_all().context("flush the saved state")?;
    Ok(at + (count * PAGE) as u64)
}

pub struct Reader<T> {
    file: File,
    header: Header<T>,
    /// For encrypted files.
    key: Option<Key>,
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
        let bytes = &mut buffer.bytes(pages as usize)[..size as usize];
        let key = if word(8) >= ENCRYPTED_STATE {
            let stored = page[52..].get(..word(48) as usize).context(DAMAGED)?;
            let key = Key::open(stored).context("the saved state is encrypted")?;
            let tag = page[32..48].try_into().unwrap();
            key.decrypt(nonce(HEADER), &page[..32], bytes, &tag)
                .context(DAMAGED)?;
            Some(key)
        } else {
            ensure!(crc32c::crc32c(bytes) == crc, DAMAGED);
            None
        };
        let header: Header<T> = serde_json::from_slice(bytes).context(DAMAGED)?;
        let checks = match key {
            Some(_) => header.tags.len(),
            None => header.chunks.len(),
        };
        ensure!(
            at == (header.pages() + 1) * PAGE as u64
                && checks as u64 == header.pages().div_ceil(CHUNK_PAGES as u64),
            DAMAGED
        );
        Ok(Self { file, header, key })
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
        let target = targets.into_iter().flat_map(|t| t.chunks_mut(PAGE));
        let (tags, sums) = (&header.tags, &header.chunks);
        let workers = (0..WORKERS)
            .map(|_| {
                let key = self.key.as_ref().map(Key::duplicate).transpose()?;
                Ok((key, Buffer::new(CHUNK_PAGES)))
            })
            .collect::<Result<_>>()?;
        for_each_chunk(
            &Chunks::new(target, header.pages() as usize),
            workers,
            |(key, buffer), index, target| {
                let data = buffer.bytes(target.len());
                let at = (index * CHUNK_PAGES + 1) * PAGE;
                read_all(file, at as u64, data).context("read the saved state")?;
                match key {
                    Some(key) => key
                        .decrypt(nonce(index as u64), &[], data, &tags[index])
                        .context(DAMAGED)?,
                    None => ensure!(crc32c::crc32c(data) == sums[index], DAMAGED),
                }
                for (src, dst) in data.as_chunks::<PAGE>().0.iter().zip(target) {
                    dst.copy_from_slice(&src[..dst.len()]);
                }
                Ok(())
            },
        )?;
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
    use std::sync::atomic::AtomicU64;

    fn write<T: Serialize>(
        path: &Path,
        key: &Key,
        memory: &[u8],
        blobs: &[&[u8]],
        state: T,
        progress: &(dyn Fn(u64, u64) + Sync),
    ) -> Result<u64> {
        super::write(path, key, memory, blobs, state, &|_| (), progress)
    }

    #[test]
    fn finds_every_page_on_several_threads() {
        // The last part is short, and data and zeros cross the borders.
        let mut memory = vec![0u8; 3 * PIECE + 7 * PAGE];
        for page in [
            0..1,
            PIECE / PAGE - 2..PIECE / PAGE + 3,
            PIECE / PAGE + 9..PIECE / PAGE + 10,
            3 * PIECE / PAGE + 5..3 * PIECE / PAGE + 7,
        ]
        .into_iter()
        .flatten()
        {
            memory[page * PAGE + 4095] = 1;
        }
        let zeros = Mutex::new(Vec::new());
        let runs = scan(&memory, &|run| lock(&zeros).push(run));
        let border = (PIECE / PAGE) as u32;
        let expected = [
            Run(0, 1),
            Run(border - 2, 5),
            Run(border + 9, 1),
            Run(3 * border + 5, 2),
        ];
        assert_eq!(runs, expected);
        let mut zeros = zeros.into_inner().unwrap();
        zeros.sort_by_key(|run| run.start);
        let left = crate::pages::join(zeros);
        for run in expected {
            let (start, end) = (run.0 as usize * PAGE, (run.0 + run.1) as usize * PAGE);
            // Together, both kinds are everything.
            let before = left.iter().filter(|z| z.end == start).count();
            let after = left.iter().filter(|z| z.start == end).count();
            assert_eq!(before, usize::from(start != 0), "{run:?}");
            assert_eq!(after, usize::from(end != memory.len()), "{run:?}");
        }
        assert_eq!(left.len(), 3);
        assert!(scan(&[], &|_| ()).is_empty());
    }

    fn image() -> Vec<u8> {
        let mut memory = vec![0u8; 3000 * PAGE];
        // Scattered pages, a run across a chunk boundary, and the last page.
        for page in (0..400).step_by(2).chain(600..1900).chain([2999]) {
            let i = page * PAGE + page % PAGE;
            memory[i] = page as u8 | 1;
        }
        memory
    }

    /// What v0.16 to v0.22 wrote.
    fn write_old<T: Serialize>(
        path: &Path,
        format: u32,
        memory: &[u8],
        blobs: &[&[u8]],
        state: T,
    ) -> Result<()> {
        let runs = scan(memory, &|_| ());
        let mut data = Vec::new();
        for run in &runs {
            data.extend(&memory[run.0 as usize * PAGE..][..run.1 as usize * PAGE]);
        }
        for blob in blobs {
            data.extend(*blob);
            data.resize(data.len().next_multiple_of(PAGE), 0);
        }
        #[derive(Serialize)]
        struct Old<T> {
            memory: u64,
            runs: Vec<Run>,
            blobs: Vec<u64>,
            chunks: Vec<u32>,
            state: T,
        }
        let header = serde_json::to_vec(&Old {
            memory: memory.len() as u64,
            runs,
            blobs: blobs.iter().map(|b| b.len() as u64).collect(),
            chunks: data
                .chunks(CHUNK_PAGES * PAGE)
                .map(crc32c::crc32c)
                .collect(),
            state,
        })?;
        let mut file = vec![0; PAGE];
        file[..8].copy_from_slice(&MAGIC);
        file[8..12].copy_from_slice(&format.to_le_bytes());
        file[12..16].copy_from_slice(&crc32c::crc32c(&header).to_le_bytes());
        file[16..24].copy_from_slice(&((PAGE + data.len()) as u64).to_le_bytes());
        file[24..32].copy_from_slice(&(header.len() as u64).to_le_bytes());
        file.extend(data);
        file.extend(header);
        file.resize(file.len().next_multiple_of(PAGE), 0);
        Ok(std::fs::write(path, file)?)
    }

    #[test]
    fn round_trip() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("state");
        let memory = image();
        let blobs = [vec![7u8; 10_000], vec![], vec![9; PAGE]];
        let slices: Vec<&[u8]> = blobs.iter().map(Vec::as_slice).collect();
        let seen = AtomicU64::new(0);
        let state = "devices".to_string();
        let key = Key::create()?;
        let size = write(&path, &key, &memory, &slices, state.clone(), &|n, _| {
            seen.fetch_max(n, Ordering::Relaxed);
        })?;
        assert_eq!(size, std::fs::metadata(&path)?.len());
        assert_eq!(seen.load(Ordering::Relaxed), 200 + 1300 + 1 + 3 + 1);
        // Zero pages cost nothing.
        assert!(size < 1600 * PAGE as u64);
        let check = |path: &Path| -> Result<()> {
            let reader = Reader::<String>::open(path)?;
            assert_eq!(reader.state(), "devices");
            let mut loaded = vec![0; memory.len()];
            let (state, loaded_blobs) = reader.load(&mut loaded)?;
            assert_eq!((state.as_str(), &loaded_blobs[..]), ("devices", &blobs[..]));
            assert!(loaded == memory);
            Ok(())
        };
        check(&path)?;
        let reader = Reader::<String>::open(&path)?;
        assert!(reader.load(&mut vec![0; PAGE]).is_err());
        // An existing file is never replaced.
        assert!(write(&path, &key, &memory, &[], (), &|_, _| ()).is_err());

        for format in 2..=5 {
            let path = dir.path().join(format!("old-{format}"));
            write_old(&path, format, &memory, &slices, state.clone())?;
            check(&path).with_context(|| format!("format {format}"))?;
        }
        Ok(())
    }

    #[test]
    fn empty_memory() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state");
        let key = Key::create().unwrap();
        write(&path, &key, &[0; 4 * PAGE], &[], 5u32, &|_, _| ()).unwrap();
        let reader = Reader::<u32>::open(&path).unwrap();
        let mut loaded = vec![0; 4 * PAGE];
        assert_eq!(reader.load(&mut loaded).unwrap(), (5, vec![]));
        assert_eq!(loaded, vec![0; 4 * PAGE]);
        // The mark of a used state.
        let file = File::options().write(true).open(&path).unwrap();
        file.seek_write(b"BLUEVMXX", 0).unwrap();
        drop(file);
        assert!(Reader::<u32>::open(&path).is_err());
    }

    #[test]
    fn secrets_are_not_in_the_file() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("state");
        let mut memory = vec![0; 3 * PAGE];
        memory[PAGE + 100..][..16].copy_from_slice(b"secret in memory");
        let blob: &[u8] = b"secret in a blob";
        let state = "secret in a device".to_string();
        write(&path, &Key::create()?, &memory, &[blob], state, &|_, _| ())?;
        let file = std::fs::read(&path)?;
        assert!(!file.windows(9).any(|w| w == b"secret in"));
        Ok(())
    }

    #[test]
    fn damage_is_detected() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state");
        let memory = image();
        let load = |bytes: &[u8]| -> Result<()> {
            std::fs::write(&path, bytes)?;
            Reader::<()>::open(&path)?.load(&mut vec![0; memory.len()])?;
            Ok(())
        };
        for encrypted in [false, true] {
            if encrypted {
                std::fs::remove_file(&path).unwrap();
                let key = Key::create().unwrap();
                write(&path, &key, &memory, &[], (), &|_, _| ()).unwrap();
            } else {
                write_old(&path, 3, &memory, &[], ()).unwrap();
            }
            let good = std::fs::read(&path).unwrap();
            load(&good).unwrap();
            let damaged = |bytes: &[u8], what: &dyn std::fmt::Display| {
                let error = format!("{:#}", load(bytes).expect_err(&what.to_string()));
                assert!(error.contains("damaged"), "{what}: {error}");
            };
            // First data page, second chunk, and the header.
            for at in [PAGE + 9, 1200 * PAGE, good.len() - PAGE] {
                let mut bad = good.clone();
                bad[at] ^= 1;
                damaged(&bad, &at);
            }
            for len in [0, 100, PAGE, good.len() - PAGE] {
                damaged(&good[..len], &len);
            }
            // One page of the first chunk in the second one, and vice versa.
            let mut swapped = good.clone();
            let (first, second) = swapped.split_at_mut((1 + CHUNK_PAGES) * PAGE);
            first[PAGE..2 * PAGE].swap_with_slice(&mut second[..PAGE]);
            damaged(&swapped, &"swapped");
            let mut unfinished = good.clone();
            unfinished[..PAGE].fill(0);
            damaged(&unfinished, &"unfinished");
            for format in [OLDEST_FORMAT as u8 - 1, FORMAT as u8 + 1] {
                let mut other = good.clone();
                other[8] = format;
                let error = load(&other).unwrap_err().to_string();
                assert!(error.contains("another version"), "{error}");
            }
            if encrypted {
                // No unencrypted file can take the place of an encrypted one.
                let mut older = good.clone();
                older[8] = 5;
                damaged(&older, &"older");
                // Another user cannot get the key.
                let mut foreign = good;
                foreign[52 + 60] ^= 1;
                let error = format!("{:#}", load(&foreign).unwrap_err());
                assert!(error.contains("on the same PC"), "{error}");
            }
        }
    }

    /// Whole chunks at each other's place are valid by themselves.
    #[test]
    fn chunks_have_an_order() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("state");
        let memory: Vec<u8> = (0..2 * CHUNK_PAGES * PAGE)
            .map(|i| (i / 1000) as u8 | 1)
            .collect();
        write(&path, &Key::create()?, &memory, &[], (), &|_, _| ())?;
        let mut file = std::fs::read(&path)?;
        let size = CHUNK_PAGES * PAGE;
        let (first, second) = file[PAGE..][..2 * size].split_at_mut(size);
        first.swap_with_slice(second);
        std::fs::write(&path, file)?;
        let reader = Reader::<()>::open(&path)?;
        let error = reader.load(&mut vec![0; memory.len()]).unwrap_err();
        assert_eq!(error.to_string(), DAMAGED);
        Ok(())
    }
}
