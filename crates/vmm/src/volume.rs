//! File systems and logical volumes that can hold a `/boot`. All of them are
//! only read, and the guest can have written anything to them.
use crate::partition::Partition;
use anyhow::{Context, Result, anyhow, ensure};
use bluevm_core::{Disk, bootcfg::BootFs};
use ext4_view::{Ext4, Ext4Read};
use lambutter::Btrfs;
use lamlvm::{Lvm2, OwnedLvReader};
use lamxfs::Xfs;
use std::{
    cell::RefCell,
    io::{self, Read, Seek, SeekFrom, Write},
    rc::Rc,
    sync::Arc,
};

#[cfg(test)]
#[path = "volume_tests.rs"]
mod tests;

/// Linux follows this many links in one path.
const MAX_LINKS: usize = 40;
/// Reads that one FAT volume may take. A damaged one can form an endless loop.
const MAX_FAT_READS: u32 = 1 << 22;
/// The top level of a Btrfs volume, which holds all subvolumes.
const TOP_LEVEL: u64 = 5;

/// A partition or a logical volume.
#[derive(Clone)]
pub struct Volume {
    source: Source,
    len: u64,
}
#[derive(Clone)]
enum Source {
    Partition(Arc<Disk>, u64),
    Logical(Rc<RefCell<OwnedLvReader<Cursor>>>),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Kind {
    Ext4,
    Xfs,
    Btrfs,
    Fat,
    Lvm,
    Encrypted,
}
impl Kind {
    /// With its article, for messages.
    pub fn name(self) -> &'static str {
        match self {
            Self::Ext4 => "an ext4",
            Self::Xfs => "an XFS",
            Self::Btrfs => "a Btrfs",
            Self::Fat => "a FAT",
            Self::Lvm => "an LVM",
            Self::Encrypted => "an encrypted",
        }
    }
}

impl Volume {
    pub fn new(disk: &Arc<Disk>, partition: &Partition) -> Self {
        Self {
            source: Source::Partition(disk.clone(), partition.start),
            len: partition.len,
        }
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        ensure!(
            offset <= self.len && buf.len() as u64 <= self.len - offset,
            "read beyond the volume"
        );
        match &self.source {
            Source::Partition(disk, start) => disk.read_at(start + offset, buf),
            Source::Logical(reader) => {
                use embedded_io::{Read, Seek, SeekFrom};
                let mut reader = reader.borrow_mut();
                let unread = |e| anyhow!("read a logical volume: {e:?}");
                reader.seek(SeekFrom::Start(offset)).map_err(unread)?;
                reader
                    .read_exact(buf)
                    .map_err(|e| anyhow!("read a logical volume: {e:?}"))
            }
        }
    }

    /// What this volume holds, if it is something that BlueVM knows.
    pub fn kind(&self) -> Result<Option<Kind>> {
        for (offset, magic, kind) in [
            (1080, &[0x53, 0xef][..], Kind::Ext4),
            (0, b"XFSB", Kind::Xfs),
            (0x10040, b"_BHRfS_M", Kind::Btrfs),
            (0, b"LUKS\xba\xbe", Kind::Encrypted),
            (512, b"LABELONE", Kind::Lvm),
            (54, b"FAT", Kind::Fat),
            (82, b"FAT", Kind::Fat),
        ] {
            let mut found = [0; 8];
            let found = &mut found[..magic.len()];
            if offset + magic.len() as u64 <= self.len {
                self.read_at(offset, found)?;
                if found == magic {
                    return Ok(Some(kind));
                }
            }
        }
        Ok(None)
    }

    pub fn ext4(&self) -> Result<Ext4> {
        Ext4::load(Box::new(self.clone())).context("read ext4")
    }

    /// The logical volumes on this physical one. Not all types are readable.
    pub fn logical(&self) -> Result<Vec<Result<Self>>> {
        let lvm = Lvm2::open(Cursor::new(self)).map_err(|e| anyhow!("read LVM: {e}"))?;
        let visible = lvm.lvs().filter(|volume| volume.is_visible());
        Ok(visible
            .map(|volume| {
                let reader = lvm
                    .open_lv_owned_by_id(volume.id(), Cursor::new(self))
                    .map_err(|e| anyhow!("open logical volume {}: {e:?}", volume.name()))?
                    .context("missing logical volume")?;
                Ok(Self {
                    len: reader.len(),
                    source: Source::Logical(Rc::new(RefCell::new(reader))),
                })
            })
            .collect())
    }

    /// The places on this volume where the files of a boot menu can be, with
    /// the most likely one first.
    pub fn trees(&self, kind: Kind) -> Result<Vec<Box<dyn BootFs>>> {
        Ok(match kind {
            Kind::Ext4 => vec![Box::new(BootVolume(self.ext4()?))],
            Kind::Xfs => {
                let xfs = Xfs::open(self.clone(), self.len)
                    .map_err(|e| anyhow!("read XFS: {}", e.token()))?;
                vec![Box::new(Links(RefCell::new(xfs)))]
            }
            Kind::Btrfs => self.subvolumes()?,
            Kind::Fat => {
                let disk = FatDisk::new(self);
                let fat =
                    fatfs::FileSystem::new(disk, fatfs::FsOptions::new()).context("read FAT")?;
                vec![Box::new(Links(fat))]
            }
            Kind::Lvm | Kind::Encrypted => Vec::new(),
        })
    }

    /// Linux mounts the default subvolume unless the root's arguments name
    /// another one, for which distributions use `@` or `root`.
    fn subvolumes(&self) -> Result<Vec<Box<dyn BootFs>>> {
        let named = |name| {
            let path = lambutter::Path::from(name);
            Btrfs::open_subvol_path(self.clone(), self.len, path)
        };
        let default = Btrfs::open(self.clone(), self.len).context("read Btrfs")?;
        let mut found = vec![default];
        for name in ["/@", "/root", "/"] {
            match named(name) {
                Ok(fs) if found.iter().all(|f| f.subvolume() != fs.subvolume()) => found.push(fs),
                Ok(_) | Err(lambutter::Error::NotFound | lambutter::Error::NotASubvolume) => (),
                Err(e) => return Err(e).context("read Btrfs"),
            }
        }
        found
            .into_iter()
            .map(|fs| -> Result<Box<dyn BootFs>> {
                if fs.subvolume() == TOP_LEVEL {
                    return Ok(Box::new(Links(RefCell::new(fs))));
                }
                let top = named("/").context("read Btrfs")?;
                Ok(Box::new(Subvolume {
                    fs: Links(RefCell::new(fs)),
                    top: Links(RefCell::new(top)),
                }))
            })
            .collect()
    }
}

impl Ext4Read for Volume {
    fn read(
        &mut self,
        offset: u64,
        dst: &mut [u8],
    ) -> std::result::Result<(), Box<dyn std::error::Error + Send + Sync>> {
        Ok(self.read_at(offset, dst)?)
    }
}
impl lamxfs::BlockRead for Volume {
    type Error = anyhow::Error;
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<()> {
        Volume::read_at(self, offset, buf)
    }
}
impl lambutter::BlockRead for Volume {
    type Error = anyhow::Error;
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<()> {
        Volume::read_at(self, offset, buf)
    }
}

/// A volume for libraries that read it like a file.
struct Cursor {
    volume: Volume,
    at: u64,
}
impl Cursor {
    fn new(volume: &Volume) -> Self {
        Self {
            volume: volume.clone(),
            at: 0,
        }
    }
}
impl embedded_io::ErrorType for Cursor {
    type Error = io::Error;
}
impl embedded_io::Read for Cursor {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let inside = self
            .volume
            .len
            .saturating_sub(self.at)
            .min(buf.len() as u64) as usize;
        self.volume
            .read_at(self.at, &mut buf[..inside])
            .map_err(io::Error::other)?;
        self.at += inside as u64;
        Ok(inside)
    }
}
impl embedded_io::Seek for Cursor {
    fn seek(&mut self, pos: embedded_io::SeekFrom) -> io::Result<u64> {
        let at = match pos {
            embedded_io::SeekFrom::Start(at) => Some(at),
            embedded_io::SeekFrom::End(by) => self.volume.len.checked_add_signed(by),
            embedded_io::SeekFrom::Current(by) => self.at.checked_add_signed(by),
        };
        self.at = at.ok_or(io::ErrorKind::InvalidInput)?;
        Ok(self.at)
    }
}

/// Boot volumes are read-only and may need their journal replayed in memory.
pub struct BootVolume(pub Ext4);
impl BootFs for BootVolume {
    fn read(&self, path: &str, cap: usize) -> Result<Option<Vec<u8>>> {
        if !self.0.exists(path)? {
            return Ok(None);
        }
        ensure!(
            self.0.metadata(path)?.len() <= cap as u64,
            "oversized {path}"
        );
        Ok(Some(self.0.read(path)?))
    }
    fn is_file(&self, path: &str) -> Result<bool> {
        // A menu can name anything. An invalid path is just not there.
        Ok(
            ext4_view::Path::try_from(path).is_ok_and(|p| p.is_absolute())
                && self.0.exists(path)?
                && self.0.metadata(path)?.file_type().is_regular_file(),
        )
    }
    fn list(&self, dir: &str) -> Result<Vec<String>> {
        if !self.0.exists(dir)? {
            return Ok(Vec::new());
        }
        let mut names = Vec::new();
        for entry in self.0.read_dir(dir)? {
            if let Ok(name) = entry?.file_name().as_str() {
                names.push(name.to_owned());
            }
        }
        Ok(names)
    }
}

/// A FAT volume that is only read. The library wants to be able to write.
struct FatDisk {
    cursor: Cursor,
    /// Entries are only a few bytes long, so keep the block around the last one.
    block: Vec<u8>,
    block_at: u64,
    reads: u32,
}
impl FatDisk {
    const BLOCK: u64 = 4096;

    fn new(volume: &Volume) -> Self {
        Self {
            cursor: Cursor::new(volume),
            block: Vec::new(),
            block_at: 0,
            reads: 0,
        }
    }
}
impl Read for FatDisk {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.reads += 1;
        if self.reads > MAX_FAT_READS {
            return Err(io::Error::other("the FAT volume is damaged"));
        }
        if buf.len() as u64 >= Self::BLOCK {
            return embedded_io::Read::read(&mut self.cursor, buf);
        }
        let at = self.cursor.at;
        let start = at / Self::BLOCK * Self::BLOCK;
        if self.block.is_empty() || start != self.block_at {
            self.block.resize(Self::BLOCK as usize, 0);
            self.cursor.at = start;
            let len = embedded_io::Read::read(&mut self.cursor, &mut self.block);
            self.cursor.at = at;
            self.block.truncate(*len.as_ref().unwrap_or(&0));
            self.block_at = start;
            len?;
        }
        let mut rest = self.block.get((at - start) as usize..).unwrap_or_default();
        let len = rest.read(buf)?;
        self.cursor.at += len as u64;
        Ok(len)
    }
}
impl Seek for FatDisk {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        embedded_io::Seek::seek(&mut self.cursor, pos.into())
    }
}
impl Write for FatDisk {
    fn write(&mut self, _: &[u8]) -> io::Result<usize> {
        Err(io::ErrorKind::ReadOnlyFilesystem.into())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// What a path names, without following a link.
enum Node {
    File(u64),
    Dir,
    Link(Vec<u8>),
    Other,
}

/// A file system that does not follow links by itself. All paths are absolute.
trait Tree {
    fn node(&self, path: &str) -> Result<Option<Node>>;
    /// Fill the buffer from the start of a file.
    fn fill(&self, path: &str, buf: &mut [u8]) -> Result<usize>;
    fn names(&self, dir: &str) -> Result<Vec<String>>;
}

impl Tree for RefCell<Xfs<Volume>> {
    fn node(&self, path: &str) -> Result<Option<Node>> {
        let mut fs = self.borrow_mut();
        let path = lamxfs::Path::new(path.as_bytes());
        let inode = match fs.resolve(path) {
            Ok(inode) => inode,
            Err(lamxfs::Error::NotFound { .. }) => return Ok(None),
            Err(e) => return Err(xfs_error(e)),
        };
        let found = fs.metadata(&inode).map_err(xfs_error)?;
        Ok(Some(if found.is_symlink() {
            Node::Link(fs.read_link(path).map_err(xfs_error)?)
        } else if found.is_dir() {
            Node::Dir
        } else if found.is_file() {
            Node::File(found.size())
        } else {
            Node::Other
        }))
    }
    fn fill(&self, path: &str, buf: &mut [u8]) -> Result<usize> {
        let mut fs = self.borrow_mut();
        let path = lamxfs::Path::new(path.as_bytes());
        let inode = fs.resolve(path).map_err(xfs_error)?;
        fs.read_file_at(&inode, 0, buf).map_err(xfs_error)
    }
    fn names(&self, dir: &str) -> Result<Vec<String>> {
        let path = lamxfs::Path::new(dir.as_bytes());
        let entries = self.borrow_mut().read_dir(path).map_err(xfs_error)?;
        let names = entries.into_iter().map(|e| String::from_utf8(e.name));
        Ok(names.filter_map(Result::ok).collect())
    }
}
fn xfs_error(e: lamxfs::Error) -> anyhow::Error {
    anyhow!("read XFS: {}", e.token())
}

impl Tree for RefCell<Btrfs<Volume>> {
    fn node(&self, path: &str) -> Result<Option<Node>> {
        let mut fs = self.borrow_mut();
        let path = lambutter::Path::from(path);
        let inode = match fs.resolve(path) {
            Ok(inode) => inode,
            Err(lambutter::Error::NotFound) => return Ok(None),
            Err(e) => return Err(e).context("read Btrfs"),
        };
        let found = fs.metadata(&inode).context("read Btrfs")?;
        Ok(Some(if found.is_symlink() {
            Node::Link(fs.read_link(path).context("read Btrfs")?)
        } else if found.is_dir() {
            Node::Dir
        } else if found.is_file() {
            Node::File(found.size)
        } else {
            Node::Other
        }))
    }
    fn fill(&self, path: &str, buf: &mut [u8]) -> Result<usize> {
        let mut fs = self.borrow_mut();
        let inode = fs.resolve(path.into()).context("read Btrfs")?;
        fs.read_file_at(&inode, 0, buf).context("read Btrfs")
    }
    fn names(&self, dir: &str) -> Result<Vec<String>> {
        let entries = self.borrow_mut().read_dir(dir.into());
        let entries = entries.context("read Btrfs")?;
        let names = entries.into_iter().map(|e| String::from_utf8(e.name));
        Ok(names.filter_map(Result::ok).collect())
    }
}

type Fat = fatfs::FileSystem<FatDisk>;
/// FAT names do not tell upper and lower case apart.
fn fat_entry<'a>(fs: &'a Fat, path: &str) -> Result<Option<fatfs::DirEntry<'a, FatDisk>>> {
    let (dir, name) = path.rsplit_once('/').unwrap_or_default();
    let dir = match dir {
        "" => fs.root_dir(),
        dir => match fat_entry(fs, dir)? {
            Some(entry) if entry.is_dir() => entry.to_dir(),
            _ => return Ok(None),
        },
    };
    for entry in dir.iter() {
        let entry = entry.context("read FAT")?;
        if entry.file_name().eq_ignore_ascii_case(name)
            || entry.short_file_name().eq_ignore_ascii_case(name)
        {
            return Ok(Some(entry));
        }
    }
    Ok(None)
}
impl Tree for Fat {
    fn node(&self, path: &str) -> Result<Option<Node>> {
        Ok(fat_entry(self, path)?.map(|entry| match entry.is_dir() {
            true => Node::Dir,
            false => Node::File(entry.len()),
        }))
    }
    fn fill(&self, path: &str, buf: &mut [u8]) -> Result<usize> {
        let entry = fat_entry(self, path)?.context("missing file")?;
        let (mut file, mut done) = (entry.to_file(), 0);
        while done < buf.len() {
            match file.read(&mut buf[done..]).context("read FAT")? {
                0 => break,
                len => done += len,
            }
        }
        Ok(done)
    }
    fn names(&self, dir: &str) -> Result<Vec<String>> {
        let dir = match dir {
            "" | "/" => self.root_dir(),
            dir => fat_entry(self, dir)?.context("missing directory")?.to_dir(),
        };
        dir.iter()
            .map(|entry| Ok(entry.context("read FAT")?.file_name()))
            .collect()
    }
}

/// Follows links like Linux, but never out of the volume.
struct Links<T>(T);
impl<T: Tree> Links<T> {
    /// The file or directory that a path leads to, and its path without links.
    fn find(&self, path: &str) -> Result<Option<(String, Node)>> {
        let mut rest: Vec<String> = path.rsplit('/').map(Into::into).collect();
        let mut at = Vec::<String>::new();
        let mut links = 0;
        let mut node = Node::Dir;
        while let Some(name) = rest.pop() {
            match name.as_str() {
                "" | "." => continue,
                ".." => {
                    at.pop();
                    node = Node::Dir;
                    continue;
                }
                _ if !matches!(node, Node::Dir) => return Ok(None),
                _ => (),
            }
            at.push(name);
            node = match self.0.node(&format!("/{}", at.join("/")))? {
                None => return Ok(None),
                Some(Node::Link(target)) => {
                    links += 1;
                    ensure!(links <= MAX_LINKS, "too many links in {path}");
                    let target = String::from_utf8(target).context("unreadable link")?;
                    match target.starts_with('/') {
                        true => at.clear(),
                        false => drop(at.pop()),
                    }
                    rest.extend(target.rsplit('/').map(Into::into));
                    Node::Dir
                }
                Some(node) => node,
            };
        }
        Ok(Some((format!("/{}", at.join("/")), node)))
    }
}
impl<T: Tree> BootFs for Links<T> {
    fn read(&self, path: &str, cap: usize) -> Result<Option<Vec<u8>>> {
        let Some((path, node)) = self.find(path)? else {
            return Ok(None);
        };
        let Node::File(len) = node else {
            anyhow::bail!("{path} is not a file");
        };
        ensure!(len <= cap as u64, "oversized {path}");
        let mut data = vec![0; len as usize];
        let done = self.0.fill(&path, &mut data)?;
        ensure!(done == data.len(), "{path} is cut off");
        Ok(Some(data))
    }
    fn is_file(&self, path: &str) -> Result<bool> {
        Ok(matches!(self.find(path)?, Some((_, Node::File(_)))))
    }
    fn list(&self, dir: &str) -> Result<Vec<String>> {
        match self.find(dir)? {
            Some((dir, Node::Dir)) => self.0.names(&dir),
            _ => Ok(Vec::new()),
        }
    }
}

/// Some boot loaders name files from the top level of Btrfs, others from the
/// subvolume that holds the menu.
struct Subvolume {
    fs: Links<RefCell<Btrfs<Volume>>>,
    top: Links<RefCell<Btrfs<Volume>>>,
}
impl BootFs for Subvolume {
    fn read(&self, path: &str, cap: usize) -> Result<Option<Vec<u8>>> {
        match self.fs.read(path, cap)? {
            Some(data) => Ok(Some(data)),
            None => self.top.read(path, cap),
        }
    }
    fn is_file(&self, path: &str) -> Result<bool> {
        Ok(self.fs.is_file(path)? || self.top.is_file(path)?)
    }
    fn list(&self, dir: &str) -> Result<Vec<String>> {
        self.fs.list(dir)
    }
}
