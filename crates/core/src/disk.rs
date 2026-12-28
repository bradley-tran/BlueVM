//! The boot reader and the virtio device must see exactly the same bytes.
//! BlueVM owns the chain. Never follow a path supplied by a disk image.
use crate::{DISK, Uuid};
use anyhow::{Context, Result, ensure};
use futures_executor::block_on;
use guid::Guid;
use pal_async::DefaultPool;
use std::{
    borrow::Borrow,
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    ops::RangeInclusive,
    os::windows::{
        fs::{FileExt, MetadataExt, OpenOptionsExt},
        io::AsRawHandle,
    },
    path::Path,
    sync::{Arc, Mutex},
};
use vhdx::{CreateParams, DiskType, ReadRange, VhdxFile, VhdxParent, WriteRange};
use windows_sys::Win32::{
    Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT,
    System::{
        IO::DeviceIoControl,
        Ioctl::{FILE_ZERO_DATA_INFORMATION, FSCTL_SET_SPARSE, FSCTL_SET_ZERO_DATA},
    },
};

mod flatten;
pub(crate) use flatten::{contents, fill};

pub(crate) fn filename(id: Uuid) -> String {
    format!("layer-{id}.vhdx")
}

pub(crate) fn regular(path: &Path) -> Result<()> {
    let info = fs::symlink_metadata(path)?;
    ensure!(
        info.is_file() && info.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0,
        "expected a regular file at {}",
        path.display()
    );
    Ok(())
}

pub(crate) fn exclusive(path: &Path, writable: bool) -> Result<File> {
    regular(path)?;
    Ok(OpenOptions::new()
        .read(true)
        .write(writable)
        .share_mode(0)
        .open(path)?)
}

/// Send a control code that returns no data.
fn control<T>(file: &File, code: u32, input: Option<&T>) -> io::Result<()> {
    let mut bytes = 0;
    // SAFETY: the file and the typed input live through the synchronous call,
    // and there is no output buffer.
    let ok = unsafe {
        DeviceIoControl(
            file.as_raw_handle(),
            code,
            input.map_or(std::ptr::null(), |i| std::ptr::from_ref(i).cast()),
            input.map_or(0, |_| size_of::<T>() as u32),
            std::ptr::null_mut(),
            0,
            &mut bytes,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub(crate) fn set_sparse(file: &File) -> io::Result<()> {
    control::<()>(file, FSCTL_SET_SPARSE, None)
}

// Only a RAW file opened exclusively by Disk::open has a known writer.
// A caller of Disk::raw may have retained another handle. VHDX owns its
// own flush protocol, including its metadata and log tasks.
#[derive(PartialEq, Eq)]
enum RawSync {
    Untracked,
    Dirty,
    Clean,
}

struct Backing {
    file: File,
    raw_sync: RawSync,
    /// Whether zeroed ranges give their space back to Windows.
    sparse: bool,
}

impl Backing {
    fn sync(&self) -> io::Result<()> {
        #[cfg(test)]
        tests::record_sync()?;
        self.file.sync_all()
    }
}

// A Windows positioned write can also move the file cursor. Serialize it
// with seek + read and changes to the flush state under the same lock.
#[derive(Clone)]
struct Image(Arc<Mutex<Backing>>);
impl Image {
    fn new(file: File) -> Self {
        Self(Arc::new(Mutex::new(Backing {
            file,
            raw_sync: RawSync::Untracked,
            sparse: false,
        })))
    }
    /// Copying a VM's folder can lose this flag, and older layers never had it.
    fn make_sparse(&self) {
        let mut backing = self.0.lock().unwrap();
        match set_sparse(&backing.file) {
            Ok(()) => backing.sparse = true,
            Err(error) => tracing::warn!(%error, "cannot free unused disk space"),
        }
    }
    fn is_sparse(&self) -> bool {
        self.0.lock().unwrap().sparse
    }
    /// Zero a range inside the file. NTFS frees its space in units of 64 KiB.
    fn punch(&self, at: u64, len: u64) -> io::Result<()> {
        let mut backing = self.0.lock().unwrap();
        if backing.raw_sync == RawSync::Clean {
            backing.raw_sync = RawSync::Dirty;
        }
        #[cfg(test)]
        tests::check_write_budget()?;
        let range = FILE_ZERO_DATA_INFORMATION {
            FileOffset: at as i64,
            BeyondFinalZero: (at + len) as i64,
        };
        control(&backing.file, FSCTL_SET_ZERO_DATA, Some(&range))
    }
    fn read(&self, at: u64, buf: &mut [u8]) -> io::Result<()> {
        let f = &mut self.0.lock().unwrap().file;
        f.seek(SeekFrom::Start(at))?;
        f.read_exact(buf)
    }
    fn write(&self, at: u64, buf: &[u8]) -> io::Result<()> {
        #[cfg(test)]
        tests::check_write_budget()?;
        let f = &mut self.0.lock().unwrap().file;
        f.seek(SeekFrom::Start(at))?;
        f.write_all(buf)
    }
    fn write_raw(&self, at: u64, buf: &[u8]) -> io::Result<()> {
        let mut backing = self.0.lock().unwrap();
        // Even a failed write can have changed part of the file.
        if backing.raw_sync == RawSync::Clean {
            backing.raw_sync = RawSync::Dirty;
        }
        #[cfg(test)]
        tests::check_write_budget()?;
        write_all_at(at, buf, |offset, data| {
            backing.file.seek_write(data, offset)
        })
    }
    fn flush_raw(&self) -> io::Result<()> {
        let mut backing = self.0.lock().unwrap();
        if backing.raw_sync != RawSync::Clean {
            backing.sync()?;
            if backing.raw_sync == RawSync::Dirty {
                backing.raw_sync = RawSync::Clean;
            }
        }
        Ok(())
    }
    fn sync(&self) -> io::Result<()> {
        self.0.lock().unwrap().sync()
    }
}

fn write_all_at(
    mut at: u64,
    mut data: &[u8],
    mut write: impl FnMut(u64, &[u8]) -> io::Result<usize>,
) -> io::Result<()> {
    while !data.is_empty() {
        match write(at, data) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(n) => {
                at += n as u64;
                data = &data[n..];
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

impl vhdx::AsyncFile for Image {
    type Buffer = Vec<u8>;
    fn alloc_buffer(&self, size: usize) -> Vec<u8> {
        vec![0; size]
    }
    async fn read_into(&self, offset: u64, mut buf: Vec<u8>) -> io::Result<Vec<u8>> {
        self.read(offset, &mut buf)?;
        Ok(buf)
    }
    async fn write_from(
        &self,
        offset: u64,
        buf: impl Borrow<Vec<u8>> + Send + 'static,
    ) -> io::Result<()> {
        self.write(offset, buf.borrow())
    }
    async fn flush(&self) -> io::Result<()> {
        self.sync()
    }
    async fn file_size(&self) -> io::Result<u64> {
        Ok(self.0.lock().unwrap().file.metadata()?.len())
    }
    async fn set_file_size(&self, size: u64) -> io::Result<()> {
        self.0.lock().unwrap().file.set_len(size)
    }
}

fn guid(id: Uuid) -> Guid {
    Guid::from_slice(id.as_bytes())
}

struct Layer {
    file: Image,
    disk: VhdxFile<Image>,
}

impl Layer {
    /// Growing a disk adds a larger layer, so sizes can only increase upwards.
    fn open(
        file: Image,
        id: Uuid,
        parent: Guid,
        sizes: RangeInclusive<u64>,
        recover: bool,
    ) -> Result<Self> {
        let disk = block_on(
            VhdxFile::open(file.clone())
                .allow_replay(recover)
                .read_only(),
        )?;
        ensure!(disk.page_83_data() == guid(id), "wrong layer ID");
        ensure!(
            sizes.contains(&disk.disk_size()) && disk.logical_sector_size() == 512,
            "layer capacity or sector size mismatch"
        );
        let locator = block_on(disk.parent_locator())?.context("missing layer parent")?;
        ensure!(
            locator.vhdx_parent()?.linkage() == parent,
            "incorrect or modified layer parent"
        );
        Ok(Self { file, disk })
    }
    fn writable(&mut self) -> Result<()> {
        self.file.make_sparse();
        // The VHDX cache has two background tasks. close() drains both.
        let (_, driver) = DefaultPool::spawn_on_thread("bluevm-disk");
        self.disk = block_on(VhdxFile::open(self.file.clone()).writable(&driver))?;
        Ok(())
    }

    /// Replace a range with zeros that take no space on the host. The layer
    /// still hides whatever its parents hold there.
    fn zero(&self, at: u64, len: u32) -> Result<()> {
        let mut ranges = Vec::new();
        let guard = block_on(self.disk.resolve_write(at, len, &mut ranges))?;
        for range in ranges {
            let (WriteRange::Data {
                file_offset,
                length,
                ..
            }
            | WriteRange::Zero {
                file_offset,
                length,
            }) = range;
            self.file.punch(file_offset, length.into())?;
        }
        block_on(guard.complete())?;
        Ok(())
    }

    /// Free what this layer stores itself. Snapshots still need the parents.
    fn discard(&self, at: u64, len: u32) -> Result<()> {
        let mut ranges = Vec::new();
        drop(block_on(self.disk.resolve_read(at, len, &mut ranges))?);
        for range in ranges {
            if let ReadRange::Data {
                guest_offset,
                length,
                ..
            } = range
            {
                self.zero(guest_offset, length)?;
            }
        }
        Ok(())
    }

    fn write(&self, at: u64, buf: &[u8]) -> Result<()> {
        let mut ranges = Vec::new();
        let guard = block_on(
            self.disk
                .resolve_write(at, buf.len().try_into()?, &mut ranges),
        )?;
        for range in ranges {
            match range {
                WriteRange::Data {
                    guest_offset,
                    length,
                    file_offset,
                } => {
                    let i = (guest_offset - at) as usize;
                    self.file.write(file_offset, &buf[i..i + length as usize])?;
                }
                WriteRange::Zero {
                    file_offset,
                    length,
                } => {
                    block_on(vhdx::AsyncFile::zero_range(
                        &self.file,
                        file_offset,
                        length.into(),
                    ))?;
                }
            }
        }
        block_on(guard.complete())?;
        Ok(())
    }

    fn copy_changes(&self, dst: &Layer) -> Result<()> {
        // Only walk the allocation tables for holes. Replay changed sectors
        // from oldest to newest, including zeroes that mask the RAW base.
        let mut ranges = Vec::new();
        let mut buf = Vec::new();
        let size = self.disk.disk_size();
        for at in (0..size).step_by(32 << 20) {
            ranges.clear();
            let len = (size - at).min(32 << 20) as u32;
            let _guard = block_on(self.disk.resolve_read(at, len, &mut ranges))?;
            for &range in &ranges {
                match range {
                    ReadRange::Data {
                        guest_offset,
                        length,
                        file_offset,
                    } => {
                        buf.resize(length as usize, 0);
                        self.file.read(file_offset, &mut buf)?;
                        for (run, empty) in flatten::runs(&buf) {
                            let at = guest_offset + run.start as u64;
                            if empty {
                                dst.zero(at, run.len() as u32)?;
                            } else {
                                dst.write(at, &buf[run])?;
                            }
                        }
                    }
                    ReadRange::Zero {
                        guest_offset,
                        length,
                    } => dst.zero(guest_offset, length)?,
                    ReadRange::Unmapped { .. } => (),
                }
            }
        }
        Ok(())
    }
}

pub struct Disk {
    base: Image,
    base_size: u64,
    /// Size of the topmost layer, or of the base without layers.
    capacity: u64,
    layers: Vec<Layer>,
}

/// Sizes in bytes that `vm.json` promises.
#[derive(Clone, Copy)]
pub(crate) struct Sizes {
    pub base: u64,
    pub disk: u64,
}

#[cfg(test)]
impl Sizes {
    fn same(size: u64) -> Self {
        Self {
            base: size,
            disk: size,
        }
    }
}

impl Disk {
    /// Create an empty disk.raw in a new VM directory, never replacing an existing disk.
    pub fn create_sparse(dir: &Path, disk_gib: u32) -> Result<Self> {
        let disk = File::create_new(dir.join(DISK))?;
        set_sparse(&disk).context("sparse disk creation failed, use NTFS")?;
        disk.set_len(u64::from(disk_gib) << 30)?;
        Self::raw(disk)
    }

    /// Lengthen disk.raw. Until `vm.json` follows, `open` ignores the new end.
    pub(crate) fn extend_raw(dir: &Path, sizes: Sizes, size: u64) -> Result<()> {
        let file = exclusive(&dir.join(DISK), true).context("open exclusive virtual disk")?;
        let len = file.metadata()?.len();
        ensure!(len >= sizes.base, "disk size mismatch");
        // An interrupted attempt can have left a longer file behind.
        set_sparse(&file).context("extending the disk needs a sparse file, use NTFS")?;
        if len != size {
            file.set_len(size)?;
        }
        file.sync_all()?;
        Ok(())
    }

    pub fn raw(file: File) -> Result<Self> {
        let capacity = file.metadata()?.len();
        Ok(Self {
            base: Image::new(file),
            base_size: capacity,
            capacity,
            layers: Vec::new(),
        })
    }

    pub(crate) fn open(
        dir: &Path,
        vm: Uuid,
        sizes: Sizes,
        chain: &[Uuid],
        writable: bool,
        recover: bool,
    ) -> Result<Self> {
        let mut disk = Self::raw(
            exclusive(&dir.join(DISK), writable && chain.is_empty())
                .context("open exclusive virtual disk")?,
        )?;
        ensure!(
            disk.capacity >= sizes.base && sizes.base <= sizes.disk,
            "disk size mismatch"
        );
        disk.base_size = sizes.base;
        disk.capacity = sizes.base;
        if writable && chain.is_empty() {
            disk.base.make_sparse();
            disk.base.0.lock().unwrap().raw_sync = RawSync::Dirty;
        }
        for &id in chain {
            let path = dir.join(filename(id));
            let head = chain.last() == Some(&id);
            let file = exclusive(&path, head && (writable || recover))
                .with_context(|| format!("open {}", path.display()))?;
            let layer = Layer::open(
                Image::new(file),
                id,
                disk.linkage(vm),
                disk.capacity..=sizes.disk,
                head && recover,
            )
            .with_context(|| format!("verify layer {id}"))?;
            disk.capacity = layer.disk.disk_size();
            disk.layers.push(layer);
        }
        // A snapshot can be smaller. The guest's own disk cannot.
        ensure!(
            !writable || disk.capacity == sizes.disk,
            "disk size mismatch"
        );
        if writable && let Some(top) = disk.layers.last_mut() {
            top.writable()?;
        }
        Ok(disk)
    }

    fn linkage(&self, vm: Uuid) -> Guid {
        self.layers
            .last()
            .map_or_else(|| guid(vm), |l| l.disk.data_write_guid())
    }

    /// Create an unpublished child. Consolidation replays all overlays onto
    /// an empty child of the RAW base without ever opening an ancestor for write.
    pub(crate) fn child(
        &self,
        dir: &Path,
        vm: Uuid,
        id: Uuid,
        size: u64,
        compact: bool,
    ) -> Result<()> {
        ensure!(size >= self.capacity, "a disk cannot shrink");
        let parent = if compact { guid(vm) } else { self.linkage(vm) };
        let path = dir.join(filename(id));
        let file = Image::new(
            OpenOptions::new()
                .create_new(true)
                .read(true)
                .write(true)
                .share_mode(0)
                .open(&path)?,
        );
        let result = (|| -> Result<()> {
            let mut params = CreateParams {
                disk_size: size,
                disk_type: DiskType::Differencing(VhdxParent::new(parent)),
                page_83_data: guid(id),
                ..Default::default()
            };
            block_on(vhdx::create(&file, &mut params))?;
            file.sync()?;
            let mut child = Layer::open(file.clone(), id, parent, size..=size, false)?;
            if compact {
                child.writable()?;
                let copied = self
                    .layers
                    .iter()
                    .try_for_each(|layer| layer.copy_changes(&child));
                let closed = block_on(child.disk.close());
                copied?;
                closed?;
                file.sync()?;
            }
            Ok(())
        })();
        if result.is_err() {
            drop(file);
            let _ = fs::remove_file(path);
        }
        result
    }

    pub fn capacity(&self) -> u64 {
        self.capacity
    }

    /// True when there are no differencing layers above the base file.
    pub fn is_raw(&self) -> bool {
        self.layers.is_empty()
    }

    fn check(&self, at: u64, len: usize) -> Result<()> {
        ensure!(
            at <= self.capacity && len as u64 <= self.capacity - at,
            "I/O beyond disk"
        );
        Ok(())
    }

    pub fn read_at(&self, at: u64, buf: &mut [u8]) -> Result<()> {
        self.check(at, buf.len())?;
        if self.layers.is_empty() || buf.is_empty() {
            return Ok(self.base.read(at, buf)?);
        }
        let skip = (at % 512) as usize;
        if skip != 0 || !buf.len().is_multiple_of(512) {
            let mut aligned = vec![0; (skip + buf.len()).next_multiple_of(512)];
            self.read_aligned(&self.layers, at - skip as u64, &mut aligned)?;
            buf.copy_from_slice(&aligned[skip..skip + buf.len()]);
            return Ok(());
        }
        self.read_aligned(&self.layers, at, buf)
    }

    fn read_aligned(&self, layers: &[Layer], at: u64, buf: &mut [u8]) -> Result<()> {
        let size = layers
            .last()
            .map_or(self.base_size, |layer| layer.disk.disk_size());
        // Nothing was ever written past the end of a smaller parent.
        let inside = size.saturating_sub(at).min(buf.len() as u64) as usize;
        let (buf, beyond) = buf.split_at_mut(inside);
        beyond.fill(0);
        if buf.is_empty() {
            return Ok(());
        }
        let Some((layer, parents)) = layers.split_last() else {
            return Ok(self.base.read(at, buf)?);
        };
        let mut ranges = Vec::new();
        let _guard = block_on(
            layer
                .disk
                .resolve_read(at, buf.len().try_into()?, &mut ranges),
        )?;
        for range in ranges {
            match range {
                ReadRange::Data {
                    guest_offset,
                    length,
                    file_offset,
                } => {
                    let i = (guest_offset - at) as usize;
                    layer
                        .file
                        .read(file_offset, &mut buf[i..i + length as usize])?;
                }
                ReadRange::Zero {
                    guest_offset,
                    length,
                } => {
                    let i = (guest_offset - at) as usize;
                    buf[i..i + length as usize].fill(0);
                }
                ReadRange::Unmapped {
                    guest_offset,
                    length,
                } => {
                    let i = (guest_offset - at) as usize;
                    self.read_aligned(parents, guest_offset, &mut buf[i..i + length as usize])?;
                }
            }
        }
        Ok(())
    }

    /// Replace a range with zeros without storing them.
    pub fn zero(&self, at: u64, len: u64) -> Result<()> {
        self.punch(at, len, false)
    }

    /// Give up the contents of a range, which can read as anything afterwards.
    /// Only the space that no snapshot needs is freed.
    pub fn discard(&self, at: u64, len: u64) -> Result<()> {
        self.punch(at, len, true)
    }

    fn punch(&self, at: u64, len: u64, discard: bool) -> Result<()> {
        ensure!(
            at <= self.capacity && len <= self.capacity - at,
            "I/O beyond disk"
        );
        ensure!(
            at.is_multiple_of(512) && len.is_multiple_of(512),
            "unaligned disk write"
        );
        let top = self.layers.last();
        let file = top.map_or(&self.base, |layer| &layer.file);
        if len == 0 || discard && !file.is_sparse() {
            return Ok(());
        }
        let Some(layer) = top else {
            return Ok(self.base.punch(at, len)?);
        };
        const STEP: u64 = 1 << 30;
        for start in (at..at + len).step_by(STEP as usize) {
            let part = (at + len - start).min(STEP) as u32;
            if discard {
                layer.discard(start, part)?;
            } else {
                layer.zero(start, part)?;
            }
        }
        Ok(())
    }

    pub fn write_at(&self, at: u64, buf: &[u8]) -> Result<()> {
        self.check(at, buf.len())?;
        ensure!(
            at.is_multiple_of(512) && buf.len().is_multiple_of(512),
            "unaligned disk write"
        );
        if let Some(layer) = self.layers.last() {
            layer.write(at, buf)
        } else {
            Ok(self.base.write_raw(at, buf)?)
        }
    }

    pub fn flush(&self) -> Result<()> {
        if let Some(layer) = self.layers.last() {
            block_on(layer.disk.flush())?;
        } else {
            self.base.flush_raw()?;
        }
        Ok(())
    }

    fn close_top(&mut self) -> Result<()> {
        if let Some(layer) = self.layers.pop_if(|l| !l.disk.is_read_only()) {
            block_on(layer.disk.close())?;
        }
        Ok(())
    }
    pub fn close(mut self) -> Result<()> {
        if self.is_raw() {
            return Ok(self.base.sync()?);
        }
        let flush = self.flush();
        self.close_top()?;
        flush
    }
}

impl Drop for Disk {
    fn drop(&mut self) {
        if let Err(e) = self.close_top() {
            tracing::error!(error=%e, "could not close disk");
        }
    }
}

#[cfg(test)]
mod tests;
