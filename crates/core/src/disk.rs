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
    os::windows::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
    sync::{Arc, Mutex},
};
use vhdx::{CreateParams, DiskType, ReadRange, VhdxFile, VhdxParent, WriteRange};
use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;

mod flatten;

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

fn exclusive(path: &Path, writable: bool) -> Result<File> {
    regular(path)?;
    Ok(OpenOptions::new()
        .read(true)
        .write(writable)
        .share_mode(0)
        .open(path)?)
}

// Metadata I/O shares the file with the VHDX log and apply tasks. Serialize
// seek + transfer as one operation, keeping payload I/O on the VM thread.
#[derive(Clone)]
struct Image(Arc<Mutex<File>>);
impl Image {
    fn new(file: File) -> Self {
        Self(Arc::new(Mutex::new(file)))
    }
    fn read(&self, at: u64, buf: &mut [u8]) -> io::Result<()> {
        let mut f = self.0.lock().unwrap();
        f.seek(SeekFrom::Start(at))?;
        f.read_exact(buf)
    }
    fn write(&self, at: u64, buf: &[u8]) -> io::Result<()> {
        #[cfg(test)]
        tests::check_write_budget()?;
        let mut f = self.0.lock().unwrap();
        f.seek(SeekFrom::Start(at))?;
        f.write_all(buf)
    }
    fn sync(&self) -> io::Result<()> {
        self.0.lock().unwrap().sync_all()
    }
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
        Ok(self.0.lock().unwrap().metadata()?.len())
    }
    async fn set_file_size(&self, size: u64) -> io::Result<()> {
        self.0.lock().unwrap().set_len(size)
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
    fn open(file: Image, id: Uuid, parent: Guid, capacity: u64, recover: bool) -> Result<Self> {
        let disk = block_on(
            VhdxFile::open(file.clone())
                .allow_replay(recover)
                .read_only(),
        )?;
        ensure!(disk.page_83_data() == guid(id), "wrong layer ID");
        ensure!(
            disk.disk_size() == capacity && disk.logical_sector_size() == 512,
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
        // The VHDX cache has two background tasks. close() drains both.
        let (_, driver) = DefaultPool::spawn_on_thread("bluevm-disk");
        self.disk = block_on(VhdxFile::open(self.file.clone()).writable(&driver))?;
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
                let offset = match range {
                    ReadRange::Data {
                        guest_offset,
                        length,
                        file_offset,
                    } => {
                        buf.resize(length as usize, 0);
                        self.file.read(file_offset, &mut buf)?;
                        guest_offset
                    }
                    ReadRange::Zero {
                        guest_offset,
                        length,
                    } => {
                        buf.resize(length as usize, 0);
                        buf.fill(0);
                        guest_offset
                    }
                    ReadRange::Unmapped { .. } => continue,
                };
                dst.write(offset, &buf)?;
            }
        }
        Ok(())
    }
}

pub struct Disk {
    base: Image,
    capacity: u64,
    layers: Vec<Layer>,
}

impl Disk {
    /// Create an empty disk.raw in a new VM directory, never replacing an existing disk.
    pub fn create_sparse(dir: &Path, disk_gib: u32) -> Result<Self> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::System::{IO::DeviceIoControl, Ioctl::FSCTL_SET_SPARSE};
        let disk = File::create_new(dir.join(DISK))?;
        let mut bytes = 0;
        // SAFETY: synchronous control on the newly-created file with no input/output buffers.
        let ok = unsafe {
            DeviceIoControl(
                disk.as_raw_handle(),
                FSCTL_SET_SPARSE,
                std::ptr::null(),
                0,
                std::ptr::null_mut(),
                0,
                &mut bytes,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(std::io::Error::last_os_error())
                .context("sparse disk creation failed, use NTFS");
        }
        disk.set_len(u64::from(disk_gib) << 30)?;
        Self::raw(disk)
    }

    pub fn raw(file: File) -> Result<Self> {
        let capacity = file.metadata()?.len();
        Ok(Self {
            base: Image::new(file),
            capacity,
            layers: Vec::new(),
        })
    }

    pub(crate) fn open(
        dir: &Path,
        vm: Uuid,
        capacity: u64,
        chain: &[Uuid],
        writable: bool,
        recover: bool,
    ) -> Result<Self> {
        let mut disk = Self::raw(
            exclusive(&dir.join(DISK), writable && chain.is_empty())
                .context("open exclusive virtual disk")?,
        )?;
        ensure!(disk.capacity == capacity, "disk size mismatch");
        for &id in chain {
            let path = dir.join(filename(id));
            let head = chain.last() == Some(&id);
            let file = exclusive(&path, head && (writable || recover))
                .with_context(|| format!("open {}", path.display()))?;
            let layer = Layer::open(
                Image::new(file),
                id,
                disk.linkage(vm),
                capacity,
                head && recover,
            )
            .with_context(|| format!("verify layer {id}"))?;
            disk.layers.push(layer);
        }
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
    pub(crate) fn child(&self, dir: &Path, vm: Uuid, id: Uuid, compact: bool) -> Result<()> {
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
                disk_size: self.capacity,
                disk_type: DiskType::Differencing(VhdxParent::new(parent)),
                page_83_data: guid(id),
                ..Default::default()
            };
            block_on(vhdx::create(&file, &mut params))?;
            file.sync()?;
            let mut child = Layer::open(file.clone(), id, parent, self.capacity, false)?;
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

    pub fn write_at(&self, at: u64, buf: &[u8]) -> Result<()> {
        self.check(at, buf.len())?;
        ensure!(
            at.is_multiple_of(512) && buf.len().is_multiple_of(512),
            "unaligned disk write"
        );
        if let Some(layer) = self.layers.last() {
            layer.write(at, buf)
        } else {
            Ok(self.base.write(at, buf)?)
        }
    }

    pub fn flush(&self) -> Result<()> {
        if let Some(layer) = self.layers.last() {
            block_on(layer.disk.flush())?;
        } else {
            self.base.sync()?;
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
