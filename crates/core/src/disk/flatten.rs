//! Materialize a single read-only disk view into an empty sparse RAW disk.
use super::{Disk, ReadRange, block_on};
use anyhow::{Result, ensure};
use std::{fs::File, ops::Range, os::windows::io::AsRawHandle};
use windows_sys::Win32::System::{
    IO::DeviceIoControl,
    Ioctl::{FILE_ALLOCATED_RANGE_BUFFER, FSCTL_QUERY_ALLOCATED_RANGES},
};

const CHUNK: usize = 1 << 20;
const WINDOW: usize = 32 * CHUNK;
const BLOCK: usize = 64 << 10;
const ZEROES: &[u8; BLOCK] = &[0; BLOCK];

/// Split a buffer into runs that are entirely zero or not, in whole blocks.
pub(super) fn runs(data: &[u8]) -> impl Iterator<Item = (Range<usize>, bool)> {
    let empty = |start: usize| {
        let block = &data[start..data.len().min(start + BLOCK)];
        block == &ZEROES[..block.len()]
    };
    let mut start = 0;
    std::iter::from_fn(move || {
        let first = start;
        let zero = (first < data.len()).then(|| empty(first))?;
        while start < data.len() && empty(start) == zero {
            start = data.len().min(start + BLOCK);
        }
        Some((first..start, zero))
    })
}

/// File system allocation is only a hint. An unsupported query or partial
/// response (including ERROR_MORE_DATA) means we must scan this whole window.
pub(super) fn allocated(file: &File, at: u64, len: u32, mut mark: impl FnMut(u64, u64)) -> bool {
    let request = FILE_ALLOCATED_RANGE_BUFFER {
        FileOffset: at as i64,
        Length: len.into(),
    };
    let mut ranges = [FILE_ALLOCATED_RANGE_BUFFER::default(); 128];
    let mut bytes = 0;
    // SAFETY: the file and both typed buffers live through the synchronous call.
    let ok = unsafe {
        DeviceIoControl(
            file.as_raw_handle(),
            FSCTL_QUERY_ALLOCATED_RANGES,
            std::ptr::from_ref(&request).cast(),
            size_of_val(&request) as u32,
            ranges.as_mut_ptr().cast(),
            size_of_val(&ranges) as u32,
            &mut bytes,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        return false;
    }
    for range in &ranges[..bytes as usize / size_of::<FILE_ALLOCATED_RANGE_BUFFER>()] {
        mark(range.FileOffset as u64, range.Length as u64);
    }
    true
}

impl Disk {
    pub(crate) fn flatten(
        &self,
        dest: &Disk,
        mut report: impl FnMut(u64) -> Result<()>,
    ) -> Result<()> {
        ensure!(
            dest.capacity >= self.capacity && dest.layers.is_empty(),
            "invalid clone destination"
        );
        let mut buf = vec![0; CHUNK];
        let mut ranges = Vec::new();
        for at in (0..self.capacity).step_by(WINDOW) {
            let len = (self.capacity - at).min(WINDOW as u64) as u32;
            let mut chunks = [false; WINDOW / CHUNK];
            // NTFS may round range boundaries. Clip them to this window.
            let mut mark = |offset: u64, size: u64| {
                let first = offset.saturating_sub(at) as usize / CHUNK;
                let end = (offset
                    .saturating_add(size)
                    .saturating_sub(at)
                    .min(len.into()) as usize)
                    .div_ceil(CHUNK);
                if first < end {
                    chunks[first..end].fill(true);
                }
            };
            if allocated(&self.base.0.lock().unwrap().file, at, len, &mut mark) {
                for layer in &self.layers {
                    ranges.clear();
                    let len = layer.disk.disk_size().saturating_sub(at).min(len.into()) as u32;
                    if len == 0 {
                        continue;
                    }
                    let _guard = block_on(layer.disk.resolve_read(at, len, &mut ranges))?;
                    for range in &ranges {
                        if let ReadRange::Data {
                            guest_offset,
                            length,
                            ..
                        } = *range
                        {
                            mark(guest_offset, length.into());
                        }
                    }
                }
            } else {
                chunks.fill(true);
            }
            for (i, &present) in chunks
                .iter()
                .take((len as usize).div_ceil(CHUNK))
                .enumerate()
            {
                let offset = at + (i * CHUNK) as u64;
                if offset != 0 && (i == 0 || present) {
                    report(offset)?;
                }
                if !present {
                    continue;
                }
                // Read the merged view once, so upper-layer zeroes mask data
                // in any lower layer. Coalesce adjacent nonzero writes.
                let data = &mut buf[..(self.capacity - offset).min(CHUNK as u64) as usize];
                self.read_at(offset, data)?;
                for (run, empty) in runs(data) {
                    if !empty {
                        dest.write_at(offset + run.start as u64, &data[run])?;
                    }
                }
            }
        }
        Ok(())
    }
}

#[test]
fn flatten_preserves_holes_and_overlay_only_data() -> Result<()> {
    use super::Sizes;
    use crate::Uuid;
    let src = tempfile::tempdir()?;
    let dst = tempfile::tempdir()?;
    let id = Uuid::new_v4();
    let layer = Uuid::new_v4();
    let sizes = Sizes::same(1 << 30);
    let base = Disk::create_sparse(src.path(), 1)?;
    base.write_at(0, &[9; BLOCK])?;
    base.write_at(WINDOW as u64 - 512, &[1; 1024])?;
    base.child(src.path(), id, layer, 1 << 30, false)?;
    base.close()?;
    let disk = Disk::open(src.path(), id, sizes, &[layer], true, false)?;
    disk.write_at(0, ZEROES)?;
    disk.write_at((1 << 30) - 512, &[2; 512])?;
    disk.close()?;
    let source = Disk::open(src.path(), id, sizes, &[layer], false, false)?;
    let dest = Disk::create_sparse(dst.path(), 1)?;
    source.flatten(&dest, |_| Ok(()))?;
    dest.close()?;
    let file = File::open(dst.path().join(crate::DISK))?;
    let mut bytes = 0;
    assert!(allocated(&file, 0, 1 << 30, |_, len| bytes += len));
    assert!((1..=CHUNK as u64).contains(&bytes));
    let copy = Disk::raw(file)?;
    let mut buf = vec![0; BLOCK];
    copy.read_at(0, &mut buf)?;
    assert_eq!(buf, ZEROES);
    copy.read_at(WINDOW as u64 - 512, &mut buf[..1024])?;
    assert_eq!(buf[..1024], [1; 1024]);
    copy.read_at((1 << 30) - 512, &mut buf[..512])?;
    assert_eq!(buf[..512], [2; 512]);
    Ok(())
}
