//! Multi-share aggregate `fuse::Fuse` backend on top of OpenVMM `lxutil`.
//!
//! Node 1 (`FUSE_ROOT_ID`) is a synthetic, read-only directory whose named
//! children are independently anchored `LxVolume` handles. Each share has its
//! own read-only flag and namespaced inode numbers under the single FUSE
//! superblock.
use anyhow::{Context, Result, ensure};
use bluevm_core::SharedFolder;
use fuse::{
    CreateOut, DirEntryWriter, Fuse, Request, SessionInfo, SessionInfoState, SessionState,
    check_name, protocol::*,
};
use lx::{LxStr, LxString};
use lxutil::{
    LxCreateOptions, LxFile, LxVolume, LxVolumeOptions, PathBufExt, SetAttributes, SetTime,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashMap},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, RwLock},
    time::Duration,
};

const ATTRIBUTE_TIMEOUT: Duration = Duration::from_millis(1);
// Zero entry timeout ensures renames and host-side updates always re-lookup.
const ENTRY_TIMEOUT: Duration = Duration::from_secs(0);
const SYNTHETIC_ROOT_FH: u64 = u64::MAX;
const INO_NAMESPACE_MULTIPLIER: u64 = 0x9E37_79B9_7F4A_7C15;

/// What the guest gets for a file or directory of a folder that is no longer
/// shared.
fn stale() -> lx::Error {
    const ESTALE: i32 = 116;
    lx::Error::from_lx(ESTALE)
}

/// An open shared folder.
pub(crate) struct ShareVolume {
    share: SharedFolder,
    /// Its place in the root directory. Nodes and open files refer to it.
    slot: usize,
    stable_ids: bool,
    volume: LxVolume,
}

impl ShareVolume {
    pub(crate) fn open(share: &SharedFolder) -> Result<Self> {
        let mut opts = LxVolumeOptions::new();
        opts.default_uid(1000).default_gid(1000);
        if share.read_only {
            opts.readonly(true).umask(0o222);
        }
        let volume = opts.new_volume(&share.path).with_context(|| {
            format!(
                "open shared folder '{}' at {}",
                share.name,
                share.path.display()
            )
        })?;
        let stable_ids = volume.supports_stable_file_id();
        Ok(Self {
            share: share.clone(),
            slot: 0,
            stable_ids,
            volume,
        })
    }

    fn map_ino(&self, raw: u64) -> u64 {
        raw ^ (self.slot as u64 + 1).wrapping_mul(INO_NAMESPACE_MULTIPLIER)
    }

    fn dedup_key(&self, raw_ino: u64, rel_path: &Path) -> DedupKey {
        if self.stable_ids {
            DedupKey::Ino(self.slot, raw_ino)
        } else {
            DedupKey::Path(self.slot, rel_path.to_path_buf())
        }
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
enum DedupKey {
    Ino(usize, u64),
    Path(usize, PathBuf),
}

#[derive(Clone, Serialize, Deserialize)]
struct Inode {
    vol_idx: usize,
    #[serde(with = "windows_path")]
    rel_path: PathBuf,
    raw_ino: u64,
    guest_ino: u64,
    file_type: u32,
    lookup_count: u64,
}

struct OpenFile {
    vol_idx: usize,
    node_id: u64,
    guest_ino: u64,
    read_only: bool,
    flags: i32,
    /// Missing if the file was gone when the VM resumed.
    file: Option<LxFile>,
}

impl OpenFile {
    fn file(&self) -> lx::Result<&LxFile> {
        self.file.as_ref().ok_or(lx::Error::EIO)
    }
}

/// Whether this is one folder for the guest, whatever it may do there.
fn same(a: &SharedFolder, b: &SharedFolder) -> bool {
    (&a.name, &a.path) == (&b.name, &b.path)
}

/// Tells whether a path still leads to the file that the guest had open.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
struct Identity {
    inode: u64,
    file_type: u32,
    // Not every file system has lasting file IDs. Without them, compare what
    // else would show that this is another file.
    unstable: Option<(u64, i64, u32)>,
}

impl Identity {
    fn of(file: &LxFile, stable: bool) -> lx::Result<Self> {
        let stat: lx::Stat = file.fstat()?.into();
        Ok(Self {
            inode: if stable { stat.inode_nr } else { 0 },
            file_type: stat.mode & lx::S_IFMT,
            unstable: (!stable).then_some((
                stat.file_size,
                stat.write_time.seconds as i64,
                stat.write_time.nanoseconds as u32,
            )),
        })
    }
}

#[derive(Serialize, Deserialize)]
struct SavedFile {
    fh: u64,
    node_id: u64,
    flags: i32,
    identity: Option<Identity>,
}

/// The negotiated FUSE session, which has no serde support of its own.
#[derive(Serialize, Deserialize)]
struct SavedSession {
    major: u32,
    minor: u32,
    max_readahead: u32,
    capable: u32,
    capable2: u32,
    want: u32,
    want2: u32,
    max_background: u16,
    congestion_threshold: u16,
    max_write: u32,
    time_gran: u32,
}

impl From<SessionInfoState> for SavedSession {
    fn from(info: SessionInfoState) -> Self {
        Self {
            major: info.major,
            minor: info.minor,
            max_readahead: info.max_readahead,
            capable: info.capable,
            capable2: info.capable2,
            want: info.want,
            want2: info.want2,
            max_background: info.max_background,
            congestion_threshold: info.congestion_threshold,
            max_write: info.max_write,
            time_gran: info.time_gran,
        }
    }
}

impl From<SavedSession> for SessionInfoState {
    fn from(info: SavedSession) -> Self {
        Self {
            major: info.major,
            minor: info.minor,
            max_readahead: info.max_readahead,
            capable: info.capable,
            capable2: info.capable2,
            want: info.want,
            want2: info.want2,
            max_background: info.max_background,
            congestion_threshold: info.congestion_threshold,
            max_write: info.max_write,
            time_gran: info.time_gran,
        }
    }
}

#[derive(Serialize, Deserialize)]
pub(crate) struct SavedShares {
    shares: Vec<SharedFolder>,
    /// Where each folder is in the root directory. Before v0.18 they were
    /// always in order.
    #[serde(default)]
    slots: Vec<usize>,
    session: Option<SavedSession>,
    /// Node, inode, and whether a lookup still finds it by its key.
    inodes: Vec<(u64, Inode, bool)>,
    files: Vec<SavedFile>,
    next_node: u64,
    next_fh: u64,
}

/// Paths are nearly always valid Unicode, but Windows does not guarantee it.
mod windows_path {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    use std::{
        ffi::OsString,
        os::windows::ffi::{OsStrExt, OsStringExt},
        path::{Path, PathBuf},
    };

    #[derive(Serialize, Deserialize)]
    #[serde(untagged)]
    enum Repr {
        Text(String),
        Wide(Vec<u16>),
    }

    pub fn serialize<S: Serializer>(path: &Path, s: S) -> Result<S::Ok, S::Error> {
        match path.to_str() {
            Some(text) => text.serialize(s),
            None => Repr::Wide(path.as_os_str().encode_wide().collect()).serialize(s),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<PathBuf, D::Error> {
        Ok(match Repr::deserialize(d)? {
            Repr::Text(text) => text.into(),
            Repr::Wide(wide) => OsString::from_wide(&wide).into(),
        })
    }
}

struct FsState {
    inodes: HashMap<u64, Inode>,
    dedup: HashMap<DedupKey, u64>,
    files: HashMap<u64, OpenFile>,
    next_node: u64,
    next_fh: u64,
}

impl FsState {
    fn new() -> Self {
        Self {
            inodes: HashMap::new(),
            dedup: HashMap::new(),
            files: HashMap::new(),
            next_node: FUSE_ROOT_ID + 1,
            next_fh: 1,
        }
    }

    fn clear(&mut self) {
        self.files.clear();
        self.inodes.clear();
        self.dedup.clear();
        self.next_node = FUSE_ROOT_ID + 1;
        self.next_fh = 1;
    }

    fn alloc_fh(&mut self, open: OpenFile) -> lx::Result<u64> {
        let fh = self.next_fh;
        if fh == SYNTHETIC_ROOT_FH {
            return Err(lx::Error::ENOSPC);
        }
        self.next_fh = fh.checked_add(1).ok_or(lx::Error::ENOSPC)?;
        self.files.insert(fh, open);
        Ok(fh)
    }

    /// Drop everything that belongs to a folder, which closes its files.
    fn remove_volume(&mut self, slot: usize) {
        self.files.retain(|_, open| open.vol_idx != slot);
        self.inodes.retain(|_, inode| inode.vol_idx != slot);
        self.dedup.retain(|key, _| match key {
            DedupKey::Ino(s, _) | DedupKey::Path(s, _) => *s != slot,
        });
    }

    fn insert_or_lookup(
        &mut self,
        vol: &ShareVolume,
        rel_path: PathBuf,
        raw_ino: u64,
        mode: u32,
    ) -> lx::Result<(u64, u64)> {
        let key = vol.dedup_key(raw_ino, &rel_path);
        let file_type = mode & lx::S_IFMT;
        if let Some(&node_id) = self.dedup.get(&key)
            && let Some(existing) = self.inodes.get_mut(&node_id)
        {
            if existing.file_type == file_type {
                existing.rel_path = rel_path;
                existing.lookup_count = existing.lookup_count.saturating_add(1);
                return Ok((node_id, existing.guest_ino));
            }
            // Path reused for a different file type on a non-stable volume.
            self.dedup.remove(&key);
        }
        let node_id = self.next_node;
        self.next_node = node_id.checked_add(1).ok_or(lx::Error::ENOSPC)?;
        let guest_ino = vol.map_ino(raw_ino);
        self.inodes.insert(
            node_id,
            Inode {
                vol_idx: vol.slot,
                rel_path,
                raw_ino,
                guest_ino,
                file_type,
                lookup_count: 1,
            },
        );
        self.dedup.insert(key, node_id);
        Ok((node_id, guest_ino))
    }

    fn evict_path_key(&mut self, slot: usize, path: &Path) {
        self.dedup.remove(&DedupKey::Path(slot, path.to_path_buf()));
    }

    fn update_renamed_paths(&mut self, vol_idx: usize, old_path: &Path, new_path: &Path) {
        for inode in self.inodes.values_mut() {
            if inode.vol_idx != vol_idx {
                continue;
            }
            if inode.rel_path == old_path {
                inode.rel_path = new_path.to_path_buf();
            } else if let Ok(suffix) = inode.rel_path.strip_prefix(old_path) {
                inode.rel_path = new_path.join(suffix);
            }
        }
    }
}

/// Clones share their state, so the worker can save what its session uses.
#[derive(Clone)]
pub(crate) struct AggregateFs {
    /// By slot. Never locked before the state.
    volumes: Arc<RwLock<BTreeMap<usize, Arc<ShareVolume>>>>,
    state: Arc<Mutex<FsState>>,
    drive: bool,
}

impl AggregateFs {
    pub(crate) fn new(shares: &[SharedFolder]) -> Result<Self> {
        let volumes = shares.iter().map(ShareVolume::open);
        let volumes = volumes.collect::<Result<Vec<_>>>()?;
        let fs = Self {
            volumes: Default::default(),
            state: Arc::new(Mutex::new(FsState::new())),
            drive: false,
        };
        fs.update(shares, volumes);
        Ok(fs)
    }

    /// Windows has one drive for all folders. It reports an error for a drive
    /// without a size, and copies nothing to one without free space. So the
    /// drive gets the numbers of the folder with the most free space.
    pub(crate) fn with_drive(self, drive: bool) -> Self {
        Self { drive, ..self }
    }

    fn root_statfs(&self) -> fuse_kstatfs {
        let empty = |blocks| fuse_kstatfs::new(blocks, 0, 0, 0, 0, 512, 255, 512);
        if !self.drive {
            return empty(0);
        }
        let volumes = self.volumes.read().unwrap().clone();
        let stats = volumes
            .values()
            .filter_map(|vol| vol.volume.stat_fs(Path::new("")).ok());
        stats
            .max_by_key(|stat| u128::from(stat.available_block_count) * stat.block_size as u128)
            .map_or_else(|| empty(1), |stat| statfs_to_fuse(&stat))
    }

    /// Switch to other folders between two requests. `opened` contains those
    /// that are not here yet, or only with other access.
    pub(crate) fn update(&self, shares: &[SharedFolder], opened: Vec<ShareVolume>) {
        let mut state = self.state.lock().unwrap();
        let mut volumes = self.volumes.write().unwrap();
        volumes.retain(|&slot, vol| {
            let keep = shares.iter().any(|share| same(share, &vol.share));
            if !keep {
                state.remove_volume(slot);
            }
            keep
        });
        for mut vol in opened {
            let known = volumes.values().find(|v| same(&v.share, &vol.share));
            if let Some(slot) = known.map(|v| v.slot) {
                vol.slot = slot;
                // Files that are already open must not stay writable.
                let files = state.files.values_mut();
                for file in files.filter(|f| f.vol_idx == vol.slot) {
                    file.read_only |= vol.share.read_only;
                }
            } else if let Some((last, _)) = volumes.last_key_value() {
                vol.slot = last + 1;
            }
            volumes.insert(vol.slot, Arc::new(vol));
        }
    }

    fn volume(&self, slot: usize) -> lx::Result<Arc<ShareVolume>> {
        let volumes = self.volumes.read().unwrap();
        volumes.get(&slot).cloned().ok_or_else(stale)
    }

    pub(crate) fn save(&self, session: SessionState) -> Result<SavedShares> {
        let state = self.state.lock().unwrap();
        let mut inodes: Vec<_> = state
            .inodes
            .iter()
            .map(|(&id, inode)| {
                let vol = self.volume(inode.vol_idx)?;
                let key = vol.dedup_key(inode.raw_ino, &inode.rel_path);
                Ok((id, inode.clone(), state.dedup.get(&key) == Some(&id)))
            })
            .collect::<lx::Result<_>>()?;
        inodes.sort_unstable_by_key(|(id, ..)| *id);
        let mut files: Vec<_> = state
            .files
            .iter()
            .map(|(&fh, open)| {
                let vol = self.volume(open.vol_idx)?;
                let identity = |file| Identity::of(file, vol.stable_ids).ok();
                Ok(SavedFile {
                    fh,
                    node_id: open.node_id,
                    flags: open.flags,
                    identity: open.file.as_ref().and_then(identity),
                })
            })
            .collect::<lx::Result<_>>()?;
        files.sort_unstable_by_key(|f| f.fh);
        let volumes = self.volumes.read().unwrap();
        Ok(SavedShares {
            shares: volumes.values().map(|vol| vol.share.clone()).collect(),
            slots: volumes.keys().copied().collect(),
            session: match session {
                SessionState::Uninitialized => None,
                SessionState::Initialized(info) => Some(info.into()),
            },
            inodes,
            files,
            next_node: state.next_node,
            next_fh: state.next_fh,
        })
    }

    /// Continue with the folders that are shared today, which can be others than
    /// those of an older state. The guest loses what it had open in a folder
    /// that is gone.
    pub(crate) fn restore(&self, saved: SavedShares) -> Result<SessionState> {
        let mut state = self.state.lock().unwrap();
        state.clear();
        let slots = match saved.slots.is_empty() {
            true => (0..saved.shares.len()).collect(),
            false => saved.slots,
        };
        ensure!(saved.shares.len() == slots.len(), "saved folder mismatch");
        {
            let mut volumes = self.volumes.write().unwrap();
            // Never give a new folder the place of one that is gone.
            let mut next = slots.iter().max().map_or(0, |last| last + 1);
            for vol in std::mem::take(&mut *volumes).into_values() {
                let mut vol = Arc::into_inner(vol).context("a shared folder is in use")?;
                let known = saved.shares.iter().position(|s| same(s, &vol.share));
                vol.slot = known.map_or(next, |i| slots[i]);
                next += usize::from(known.is_none());
                volumes.insert(vol.slot, Arc::new(vol));
            }
        }
        for (id, inode, known) in saved.inodes {
            let Ok(vol) = self.volume(inode.vol_idx) else {
                ensure!(slots.contains(&inode.vol_idx), "saved folder mismatch");
                continue;
            };
            if known {
                state
                    .dedup
                    .insert(vol.dedup_key(inode.raw_ino, &inode.rel_path), id);
            }
            state.inodes.insert(id, inode);
        }
        for saved in saved.files {
            // The guest keeps a node for as long as it has the file open.
            let Some(inode) = state.inodes.get(&saved.node_id) else {
                tracing::warn!(fh = saved.fh, "dropping a file that is no longer shared");
                continue;
            };
            let vol = self.volume(inode.vol_idx)?;
            // The folder can have become read-only. Writes then fail, as they
            // do after the same change to a running VM.
            let flags = match vol.share.read_only {
                true => saved.flags & !(lx::O_ACCESS_MASK | lx::O_APPEND),
                false => saved.flags,
            };
            // Never let the guest continue in a file that took this one's place.
            let file = saved.identity.and_then(|identity| {
                let file = vol.volume.open(&inode.rel_path, flags, None).ok()?;
                (Identity::of(&file, vol.stable_ids).ok()? == identity).then_some(file)
            });
            if file.is_none() {
                tracing::warn!(
                    share = vol.share.name,
                    path = %inode.rel_path.display(),
                    "a file that the guest had open is gone or was replaced"
                );
            }
            let open = OpenFile {
                vol_idx: inode.vol_idx,
                node_id: saved.node_id,
                guest_ino: inode.guest_ino,
                read_only: vol.share.read_only,
                flags: saved.flags,
                file,
            };
            state.files.insert(saved.fh, open);
        }
        state.next_node = saved.next_node;
        state.next_fh = saved.next_fh;
        Ok(match saved.session {
            None => SessionState::Uninitialized,
            Some(info) => SessionState::Initialized(info.into()),
        })
    }

    fn root_links(&self) -> u32 {
        self.volumes.read().unwrap().len() as u32 + 2
    }

    fn synthetic_root_attr(&self) -> fuse_attr {
        fuse_attr {
            ino: FUSE_ROOT_ID,
            size: 0,
            blocks: 0,
            atime: 0,
            mtime: 0,
            ctime: 0,
            atimensec: 0,
            mtimensec: 0,
            ctimensec: 0,
            mode: lx::S_IFDIR | 0o555,
            nlink: self.root_links(),
            uid: 0,
            gid: 0,
            rdev: 0,
            blksize: 512,
            padding: 0,
        }
    }

    fn synthetic_root_statx(&self, mask: lx::StatExMask) -> fuse_statx {
        let returned = lx::StatExMask::new()
            .with_file_type(true)
            .with_mode(true)
            .with_nlink(true)
            .with_ino(true)
            .into_bits();
        let zero = || fuse_sx_time {
            sec: 0,
            nsec: 0,
            _rsvd: 0,
        };
        fuse_statx {
            mask: mask.into_bits() & returned,
            blksize: 512,
            attributes: 0,
            nlink: self.root_links(),
            uid: 0,
            gid: 0,
            mode: (lx::S_IFDIR | 0o555) as u16,
            ino: FUSE_ROOT_ID,
            size: 0,
            blocks: 0,
            attributes_mask: 0,
            atime: zero(),
            btime: zero(),
            mtime: zero(),
            ctime: zero(),
            rdev_major: 0,
            rdev_minor: 0,
            dev_major: 0,
            dev_minor: 0,
            _rsvd1: 0,
            _rsvd2: [0; 14],
        }
    }

    fn get_inode(&self, node_id: u64) -> lx::Result<(usize, PathBuf, u64)> {
        let state = self.state.lock().unwrap();
        let inode = state.inodes.get(&node_id).ok_or_else(stale)?;
        Ok((inode.vol_idx, inode.rel_path.clone(), inode.guest_ino))
    }

    fn writable(&self, slot: usize) -> lx::Result<Arc<ShareVolume>> {
        let vol = self.volume(slot)?;
        if vol.share.read_only {
            return Err(lx::Error::EROFS);
        }
        Ok(vol)
    }

    fn child_rel_path(parent: &Path, name: &LxStr) -> lx::Result<PathBuf> {
        check_name(name.as_bytes())?;
        let mut path = parent.to_path_buf();
        path.push_lx(name)?;
        Ok(path)
    }

    fn entry_for_stat(
        &self,
        vol: &ShareVolume,
        rel_path: PathBuf,
        stat: &lx::Stat,
    ) -> lx::Result<fuse_entry_out> {
        let (node_id, guest_ino) =
            self.state
                .lock()
                .unwrap()
                .insert_or_lookup(vol, rel_path, stat.inode_nr, stat.mode)?;
        Ok(fuse_entry_out::new(
            node_id,
            ENTRY_TIMEOUT,
            ATTRIBUTE_TIMEOUT,
            stat_to_fuse_attr(stat, guest_ino),
        ))
    }

    /// The lookup of a folder's name for itself.
    pub(crate) fn lookup_itself(&self, node_id: u64) -> lx::Result<fuse_entry_out> {
        if node_id == FUSE_ROOT_ID {
            return Ok(fuse_entry_out::new(
                FUSE_ROOT_ID,
                ENTRY_TIMEOUT,
                ATTRIBUTE_TIMEOUT,
                self.synthetic_root_attr(),
            ));
        }
        let (vol_idx, path, _) = self.get_inode(node_id)?;
        let vol = self.volume(vol_idx)?;
        let stat = vol.volume.lstat(&path)?;
        if stat.mode & lx::S_IFMT != lx::S_IFDIR {
            return Err(lx::Error::ENOTDIR);
        }
        self.entry_for_stat(&vol, path, &stat)
    }

    fn lookup_share_root(&self, vol: &ShareVolume) -> lx::Result<fuse_entry_out> {
        let stat = vol.volume.lstat(Path::new(""))?;
        self.entry_for_stat(vol, PathBuf::new(), &stat)
    }

    fn read_synthetic_root_dir(&self, offset: u64, size: u32, plus: bool) -> lx::Result<Vec<u8>> {
        let mut buffer = Vec::with_capacity(size as usize);
        let volumes = self.volumes.read().unwrap().clone();
        let mut index = offset;
        loop {
            let mut next = index.saturating_add(1);
            let fit = match index {
                0 => emit_dot(&mut buffer, ".", FUSE_ROOT_ID, next, plus),
                1 => emit_dot(&mut buffer, "..", FUSE_ROOT_ID, next, plus),
                n => {
                    // Slots can be empty. A listing continues after the last
                    // folder that it returned, whatever changes meanwhile.
                    let mut rest = volumes.range((n - 2) as usize..);
                    let Some((&slot, vol)) = rest.next() else {
                        break;
                    };
                    next = slot as u64 + 3;
                    let name = LxStr::new(&vol.share.name);
                    if plus {
                        if !buffer.check_dir_entry_plus(name) {
                            false
                        } else {
                            match self.lookup_share_root(vol) {
                                Ok(entry) => buffer.dir_entry_plus(name, next, entry),
                                Err(err)
                                    if err == lx::Error::ENOENT || err == lx::Error::EACCES =>
                                {
                                    index = next;
                                    continue;
                                }
                                Err(err) => {
                                    if buffer.is_empty() {
                                        return Err(err);
                                    }
                                    break;
                                }
                            }
                        }
                    } else {
                        let raw_ino = match vol.volume.lstat(Path::new("")) {
                            Ok(stat) => stat.inode_nr,
                            Err(err) if err == lx::Error::ENOENT || err == lx::Error::EACCES => {
                                index = next;
                                continue;
                            }
                            Err(err) => {
                                if buffer.is_empty() {
                                    return Err(err);
                                }
                                break;
                            }
                        };
                        buffer.dir_entry(name, vol.map_ino(raw_ino), next, lx::DT_DIR as u32)
                    }
                }
            };
            if !fit {
                if buffer.is_empty() {
                    return Err(lx::Error::EINVAL);
                }
                break;
            }
            index = next;
        }
        Ok(buffer)
    }

    fn read_real_dir(&self, fh: u64, offset: u64, size: u32, plus: bool) -> lx::Result<Vec<u8>> {
        let (vol_idx, parent_path, self_guest_ino) = {
            let state = self.state.lock().unwrap();
            let open = state.files.get(&fh).ok_or_else(stale)?;
            let parent_path = state
                .inodes
                .values()
                .find(|ino| ino.vol_idx == open.vol_idx && ino.guest_ino == open.guest_ino)
                .map(|ino| ino.rel_path.clone())
                .ok_or(lx::Error::ENOENT)?;
            (open.vol_idx, parent_path, open.guest_ino)
        };
        let vol = self.volume(vol_idx)?;
        let mut buffer = Vec::with_capacity(size as usize);
        let mut entry_count = 0u32;
        let mut state = self.state.lock().unwrap();
        let FsState {
            files,
            inodes,
            dedup,
            next_node,
            ..
        } = &mut *state;
        let open = files.get_mut(&fh).ok_or_else(stale)?;
        let file = open.file.as_mut().ok_or(lx::Error::EIO)?;
        let result = file.read_dir(offset as lx::off_t, |entry| {
            entry_count += 1;
            if plus {
                let fuse_entry = if entry.name == "." || entry.name == ".." {
                    fuse_entry_out::new_dot(self_guest_ino, (entry.file_type as u32) << 12)
                } else {
                    if !buffer.check_dir_entry_plus(&entry.name) {
                        return Ok(false);
                    }
                    let child_path = match Self::child_rel_path(&parent_path, &entry.name) {
                        Ok(p) => p,
                        Err(_) => {
                            entry_count -= 1;
                            return Ok(true);
                        }
                    };
                    match vol.volume.lstat(&child_path) {
                        Ok(stat) => {
                            let key = vol.dedup_key(stat.inode_nr, &child_path);
                            let file_type = stat.mode & lx::S_IFMT;
                            let (node_id, guest_ino) = if let Some(&existing_id) = dedup.get(&key)
                                && let Some(existing) = inodes.get_mut(&existing_id)
                            {
                                if existing.file_type == file_type {
                                    existing.rel_path = child_path;
                                    existing.lookup_count = existing.lookup_count.saturating_add(1);
                                    (existing_id, existing.guest_ino)
                                } else {
                                    dedup.remove(&key);
                                    let id = *next_node;
                                    *next_node = id.checked_add(1).ok_or(lx::Error::ENOSPC)?;
                                    let gino = vol.map_ino(stat.inode_nr);
                                    inodes.insert(
                                        id,
                                        Inode {
                                            vol_idx,
                                            rel_path: child_path,
                                            raw_ino: stat.inode_nr,
                                            guest_ino: gino,
                                            file_type,
                                            lookup_count: 1,
                                        },
                                    );
                                    dedup.insert(key, id);
                                    (id, gino)
                                }
                            } else {
                                let id = *next_node;
                                *next_node = id.checked_add(1).ok_or(lx::Error::ENOSPC)?;
                                let gino = vol.map_ino(stat.inode_nr);
                                inodes.insert(
                                    id,
                                    Inode {
                                        vol_idx,
                                        rel_path: child_path,
                                        raw_ino: stat.inode_nr,
                                        guest_ino: gino,
                                        file_type,
                                        lookup_count: 1,
                                    },
                                );
                                dedup.insert(key, id);
                                (id, gino)
                            };
                            fuse_entry_out::new(
                                node_id,
                                ENTRY_TIMEOUT,
                                ATTRIBUTE_TIMEOUT,
                                stat_to_fuse_attr(&stat, guest_ino),
                            )
                        }
                        Err(err) if err == lx::Error::ENOENT || err == lx::Error::EACCES => {
                            entry_count -= 1;
                            return Ok(true);
                        }
                        Err(err) => return Err(err),
                    }
                };
                Ok(buffer.dir_entry_plus(&entry.name, entry.offset as u64, fuse_entry))
            } else {
                let ino = if entry.name == "." || entry.name == ".." {
                    self_guest_ino
                } else {
                    vol.map_ino(entry.inode_nr)
                };
                Ok(buffer.dir_entry(
                    &entry.name,
                    ino,
                    entry.offset as u64,
                    entry.file_type as u32,
                ))
            }
        });
        if let Err(err) = result {
            if buffer.is_empty() {
                return Err(err);
            }
        } else if entry_count > 0 && buffer.is_empty() {
            return Err(lx::Error::EINVAL);
        }
        Ok(buffer)
    }

    fn unlink_child(&self, request: &Request, name: &LxStr, flags: i32) -> lx::Result<()> {
        if request.node_id() == FUSE_ROOT_ID {
            return Err(lx::Error::EROFS);
        }
        let (vol_idx, parent_path, _) = self.get_inode(request.node_id())?;
        let vol = self.writable(vol_idx)?;
        let child_path = Self::child_rel_path(&parent_path, name)?;
        vol.volume.unlink(&child_path, flags)?;
        if !vol.stable_ids {
            self.state
                .lock()
                .unwrap()
                .evict_path_key(vol.slot, &child_path);
        }
        Ok(())
    }
}

impl Fuse for AggregateFs {
    fn init(&self, info: &mut SessionInfo) {
        if info.capable() & FUSE_DO_READDIRPLUS != 0 {
            info.want |= FUSE_DO_READDIRPLUS;
        }
        if info.capable() & FUSE_READDIRPLUS_AUTO != 0 {
            info.want |= FUSE_READDIRPLUS_AUTO;
        }
        if info.capable2() & FUSE_DIRECT_IO_ALLOW_MMAP_FLAG2 != 0 {
            info.want2 |= FUSE_DIRECT_IO_ALLOW_MMAP_FLAG2;
        }
    }

    fn lookup(&self, request: &Request, name: &LxStr) -> lx::Result<fuse_entry_out> {
        if request.node_id() == FUSE_ROOT_ID {
            let vol = {
                let volumes = self.volumes.read().unwrap();
                let mut volumes = volumes.values();
                let vol = volumes.find(|v| v.share.name.as_bytes() == name.as_bytes());
                vol.cloned().ok_or(lx::Error::ENOENT)?
            };
            return self.lookup_share_root(&vol);
        }
        let (vol_idx, parent_path, _) = self.get_inode(request.node_id())?;
        let vol = self.volume(vol_idx)?;
        let child_path = Self::child_rel_path(&parent_path, name)?;
        let stat = vol.volume.lstat(&child_path)?;
        self.entry_for_stat(&vol, child_path, &stat)
    }

    fn forget(&self, node_id: u64, lookup_count: u64) {
        if node_id == FUSE_ROOT_ID {
            return;
        }
        let mut state = self.state.lock().unwrap();
        // The guest also forgets the nodes of folders that are gone.
        let Some(inode) = state.inodes.get_mut(&node_id) else {
            return;
        };
        inode.lookup_count = inode.lookup_count.saturating_sub(lookup_count);
        if inode.lookup_count > 0 {
            return;
        }
        if let Some(inode) = state.inodes.remove(&node_id)
            && let Ok(vol) = self.volume(inode.vol_idx)
        {
            let key = vol.dedup_key(inode.raw_ino, &inode.rel_path);
            if state.dedup.get(&key) == Some(&node_id) {
                state.dedup.remove(&key);
            }
        }
    }

    fn get_attr(&self, request: &Request, flags: u32, fh: u64) -> lx::Result<fuse_attr_out> {
        let node_id = request.node_id();
        let attr = if flags & FUSE_GETATTR_FH != 0
            && !(node_id == FUSE_ROOT_ID && fh == SYNTHETIC_ROOT_FH)
        {
            let state = self.state.lock().unwrap();
            let open = state.files.get(&fh).ok_or_else(stale)?;
            let stat: lx::Stat = open.file()?.fstat()?.into();
            stat_to_fuse_attr(&stat, open.guest_ino)
        } else if node_id == FUSE_ROOT_ID {
            self.synthetic_root_attr()
        } else {
            let (vol_idx, rel_path, guest_ino) = self.get_inode(node_id)?;
            let stat = self.volume(vol_idx)?.volume.lstat(&rel_path)?;
            stat_to_fuse_attr(&stat, guest_ino)
        };
        Ok(fuse_attr_out::new(ATTRIBUTE_TIMEOUT, attr))
    }

    fn get_statx(
        &self,
        request: &Request,
        fh: u64,
        getattr_flags: u32,
        flags: StatxFlags,
        mask: lx::StatExMask,
    ) -> lx::Result<fuse_statx_out> {
        let node_id = request.node_id();
        let statx = if getattr_flags & FUSE_GETATTR_FH != 0
            && !(node_id == FUSE_ROOT_ID && fh == SYNTHETIC_ROOT_FH)
        {
            let state = self.state.lock().unwrap();
            let open = state.files.get(&fh).ok_or_else(stale)?;
            statx_to_fuse_statx(&open.file()?.fstat()?, open.guest_ino)
        } else if node_id == FUSE_ROOT_ID {
            self.synthetic_root_statx(mask)
        } else {
            let (vol_idx, rel_path, guest_ino) = self.get_inode(node_id)?;
            statx_to_fuse_statx(&self.volume(vol_idx)?.volume.statx(&rel_path)?, guest_ino)
        };
        Ok(fuse_statx_out::new(ATTRIBUTE_TIMEOUT, flags, statx))
    }

    fn set_attr(&self, request: &Request, arg: &fuse_setattr_in) -> lx::Result<fuse_attr_out> {
        let node_id = request.node_id();
        if node_id == FUSE_ROOT_ID {
            return Err(lx::Error::EROFS);
        }
        let mutating = arg.valid & !(FATTR_FH | FATTR_LOCKOWNER) != 0;
        let attrs = setattr_to_lx(arg, request.uid());
        let attr = if arg.valid & FATTR_FH != 0 {
            let state = self.state.lock().unwrap();
            let open = state.files.get(&arg.fh).ok_or_else(stale)?;
            if mutating && open.read_only {
                return Err(lx::Error::EROFS);
            }
            open.file()?.set_attr(attrs)?;
            let stat: lx::Stat = open.file()?.fstat()?.into();
            stat_to_fuse_attr(&stat, open.guest_ino)
        } else {
            let (vol_idx, rel_path, guest_ino) = self.get_inode(node_id)?;
            let vol = if mutating {
                self.writable(vol_idx)?
            } else {
                self.volume(vol_idx)?
            };
            let stat = vol.volume.set_attr_stat(&rel_path, attrs)?;
            stat_to_fuse_attr(&stat, guest_ino)
        };
        Ok(fuse_attr_out::new(ATTRIBUTE_TIMEOUT, attr))
    }

    fn open(&self, request: &Request, flags: u32) -> lx::Result<fuse_open_out> {
        let opts = open_flags(flags)?;
        if request.node_id() == FUSE_ROOT_ID {
            return Err(lx::Error::EISDIR);
        }
        let (vol_idx, rel_path, guest_ino) = self.get_inode(request.node_id())?;
        let vol = self.volume(vol_idx)?;
        if vol.share.read_only
            && (matches!(opts & lx::O_ACCESS_MASK, lx::O_WRONLY | lx::O_RDWR)
                || opts & lx::O_TRUNC != 0)
        {
            // Verify entry exists first for POSIX semantics.
            let _ = vol.volume.lstat(&rel_path)?;
            return Err(lx::Error::EROFS);
        }
        let file = vol.volume.open(&rel_path, opts, None)?;
        let fh = self.state.lock().unwrap().alloc_fh(OpenFile {
            vol_idx,
            node_id: request.node_id(),
            guest_ino,
            read_only: vol.share.read_only,
            flags: reopen_flags(opts),
            file: Some(file),
        })?;
        Ok(fuse_open_out::new(fh, FOPEN_DIRECT_IO))
    }

    fn create(
        &self,
        request: &Request,
        name: &LxStr,
        arg: &fuse_create_in,
    ) -> lx::Result<CreateOut> {
        let opts = create_flags(arg.flags)? | lx::O_CREAT;
        if request.node_id() == FUSE_ROOT_ID {
            return Err(lx::Error::EROFS);
        }
        let (vol_idx, parent_path, _) = self.get_inode(request.node_id())?;
        let vol = self.writable(vol_idx)?;
        let child_path = Self::child_rel_path(&parent_path, name)?;
        let create_opts = LxCreateOptions::new(arg.mode, request.uid(), request.gid());
        let file = vol.volume.open(&child_path, opts, Some(create_opts))?;
        let stat: lx::Stat = file.fstat()?.into();
        let mut state = self.state.lock().unwrap();
        let (node_id, guest_ino) =
            state.insert_or_lookup(&vol, child_path, stat.inode_nr, stat.mode)?;
        let fh = state.alloc_fh(OpenFile {
            vol_idx,
            node_id,
            guest_ino,
            read_only: false,
            flags: reopen_flags(opts),
            file: Some(file),
        })?;
        Ok(CreateOut {
            entry: fuse_entry_out::new(
                node_id,
                ENTRY_TIMEOUT,
                ATTRIBUTE_TIMEOUT,
                stat_to_fuse_attr(&stat, guest_ino),
            ),
            open: fuse_open_out::new(fh, FOPEN_DIRECT_IO),
        })
    }

    fn mkdir(
        &self,
        request: &Request,
        name: &LxStr,
        arg: &fuse_mkdir_in,
    ) -> lx::Result<fuse_entry_out> {
        if request.node_id() == FUSE_ROOT_ID {
            return Err(lx::Error::EROFS);
        }
        let (vol_idx, parent_path, _) = self.get_inode(request.node_id())?;
        let vol = self.writable(vol_idx)?;
        let child_path = Self::child_rel_path(&parent_path, name)?;
        let opts = LxCreateOptions::new(
            lx::S_IFDIR | (arg.mode & 0o7777),
            request.uid(),
            request.gid(),
        );
        let stat = vol.volume.mkdir_stat(&child_path, opts)?;
        self.entry_for_stat(&vol, child_path, &stat)
    }

    fn mknod(
        &self,
        request: &Request,
        name: &LxStr,
        arg: &fuse_mknod_in,
    ) -> lx::Result<fuse_entry_out> {
        if request.node_id() == FUSE_ROOT_ID {
            return Err(lx::Error::EROFS);
        }
        let (vol_idx, parent_path, _) = self.get_inode(request.node_id())?;
        let vol = self.writable(vol_idx)?;
        let child_path = Self::child_rel_path(&parent_path, name)?;
        let opts = LxCreateOptions::new(arg.mode, request.uid(), request.gid());
        let stat = vol
            .volume
            .mknod_stat(&child_path, opts, arg.rdev as usize)?;
        self.entry_for_stat(&vol, child_path, &stat)
    }

    fn symlink(
        &self,
        request: &Request,
        name: &LxStr,
        target: &LxStr,
    ) -> lx::Result<fuse_entry_out> {
        if request.node_id() == FUSE_ROOT_ID {
            return Err(lx::Error::EROFS);
        }
        let (vol_idx, parent_path, _) = self.get_inode(request.node_id())?;
        let vol = self.writable(vol_idx)?;
        let child_path = Self::child_rel_path(&parent_path, name)?;
        let opts = LxCreateOptions::new(lx::S_IFLNK | 0o777, request.uid(), request.gid());
        let stat = vol.volume.symlink_stat(&child_path, target, opts)?;
        self.entry_for_stat(&vol, child_path, &stat)
    }

    fn read_link(&self, request: &Request) -> lx::Result<LxString> {
        if request.node_id() == FUSE_ROOT_ID {
            return Err(lx::Error::EINVAL);
        }
        let (vol_idx, rel_path, _) = self.get_inode(request.node_id())?;
        self.volume(vol_idx)?.volume.read_link(&rel_path)
    }

    fn link(&self, request: &Request, name: &LxStr, target: u64) -> lx::Result<fuse_entry_out> {
        if request.node_id() == FUSE_ROOT_ID || target == FUSE_ROOT_ID {
            return Err(lx::Error::EROFS);
        }
        let (vol_idx, parent_path, _) = self.get_inode(request.node_id())?;
        let (target_vol_idx, target_path, target_guest_ino) = self.get_inode(target)?;
        if vol_idx != target_vol_idx {
            return Err(lx::Error::EXDEV);
        }
        let vol = self.writable(vol_idx)?;
        let child_path = Self::child_rel_path(&parent_path, name)?;
        let stat = vol.volume.link_stat(&target_path, &child_path)?;
        if let Some(inode) = self.state.lock().unwrap().inodes.get_mut(&target) {
            inode.lookup_count = inode.lookup_count.saturating_add(1);
        }
        Ok(fuse_entry_out::new(
            target,
            ENTRY_TIMEOUT,
            ATTRIBUTE_TIMEOUT,
            stat_to_fuse_attr(&stat, target_guest_ino),
        ))
    }

    fn unlink(&self, request: &Request, name: &LxStr) -> lx::Result<()> {
        self.unlink_child(request, name, 0)
    }

    fn rmdir(&self, request: &Request, name: &LxStr) -> lx::Result<()> {
        self.unlink_child(request, name, lx::AT_REMOVEDIR)
    }

    fn rename(
        &self,
        request: &Request,
        name: &LxStr,
        new_dir: u64,
        new_name: &LxStr,
        flags: u32,
    ) -> lx::Result<()> {
        if request.node_id() == FUSE_ROOT_ID || new_dir == FUSE_ROOT_ID {
            return Err(lx::Error::EROFS);
        }
        let (vol_idx, old_parent, _) = self.get_inode(request.node_id())?;
        let (new_vol_idx, new_parent, _) = self.get_inode(new_dir)?;
        if vol_idx != new_vol_idx {
            return Err(lx::Error::EXDEV);
        }
        let vol = self.writable(vol_idx)?;
        let old_path = Self::child_rel_path(&old_parent, name)?;
        let new_path = Self::child_rel_path(&new_parent, new_name)?;
        vol.volume.rename(&old_path, &new_path, flags)?;
        let mut state = self.state.lock().unwrap();
        if !vol.stable_ids {
            state.evict_path_key(vol.slot, &old_path);
            state.evict_path_key(vol.slot, &new_path);
        }
        state.update_renamed_paths(vol_idx, &old_path, &new_path);
        Ok(())
    }

    fn read(&self, _request: &Request, arg: &fuse_read_in) -> lx::Result<Vec<u8>> {
        let mut buffer = vec![0u8; arg.size as usize];
        let n = {
            let state = self.state.lock().unwrap();
            let open = state.files.get(&arg.fh).ok_or_else(stale)?;
            open.file()?.pread(&mut buffer, arg.offset as lx::off_t)?
        };
        buffer.truncate(n);
        Ok(buffer)
    }

    fn write(&self, request: &Request, arg: &fuse_write_in, data: &[u8]) -> lx::Result<usize> {
        let state = self.state.lock().unwrap();
        let open = state.files.get(&arg.fh).ok_or_else(stale)?;
        if open.read_only {
            return Err(lx::Error::EROFS);
        }
        open.file()?
            .pwrite(data, arg.offset as lx::off_t, request.uid())
    }

    fn release(&self, _request: &Request, arg: &fuse_release_in) -> lx::Result<()> {
        self.state.lock().unwrap().files.remove(&arg.fh);
        Ok(())
    }

    fn open_dir(&self, request: &Request, flags: u32) -> lx::Result<fuse_open_out> {
        if request.node_id() == FUSE_ROOT_ID {
            open_flags(flags)?;
            return Ok(fuse_open_out::new(SYNTHETIC_ROOT_FH, 0));
        }
        self.open(request, flags)
    }

    fn read_dir(&self, request: &Request, arg: &fuse_read_in) -> lx::Result<Vec<u8>> {
        if request.node_id() == FUSE_ROOT_ID && arg.fh == SYNTHETIC_ROOT_FH {
            return self.read_synthetic_root_dir(arg.offset, arg.size, false);
        }
        self.read_real_dir(arg.fh, arg.offset, arg.size, false)
    }

    fn read_dir_plus(&self, request: &Request, arg: &fuse_read_in) -> lx::Result<Vec<u8>> {
        if request.node_id() == FUSE_ROOT_ID && arg.fh == SYNTHETIC_ROOT_FH {
            return self.read_synthetic_root_dir(arg.offset, arg.size, true);
        }
        self.read_real_dir(arg.fh, arg.offset, arg.size, true)
    }

    fn release_dir(&self, request: &Request, arg: &fuse_release_in) -> lx::Result<()> {
        if request.node_id() == FUSE_ROOT_ID && arg.fh == SYNTHETIC_ROOT_FH {
            return Ok(());
        }
        self.release(request, arg)
    }

    fn statfs(&self, request: &Request) -> lx::Result<fuse_kstatfs> {
        if request.node_id() == FUSE_ROOT_ID {
            return Ok(self.root_statfs());
        }
        let (vol_idx, rel_path, _) = self.get_inode(request.node_id())?;
        Ok(statfs_to_fuse(
            &self.volume(vol_idx)?.volume.stat_fs(&rel_path)?,
        ))
    }

    fn fsync(&self, _request: &Request, fh: u64, flags: u32) -> lx::Result<()> {
        let state = self.state.lock().unwrap();
        let open = state.files.get(&fh).ok_or_else(stale)?;
        open.file()?.fsync(flags & FUSE_FSYNC_FDATASYNC != 0)
    }

    fn fsync_dir(&self, _request: &Request, fh: u64, flags: u32) -> lx::Result<()> {
        let state = self.state.lock().unwrap();
        let open = state.files.get(&fh).ok_or_else(stale)?;
        open.file()?.fsync_dir(flags & FUSE_FSYNC_FDATASYNC != 0)
    }

    fn destroy(&self) {
        self.state.lock().unwrap().clear();
    }
}

fn emit_dot(buffer: &mut Vec<u8>, name: &str, ino: u64, next: u64, plus: bool) -> bool {
    let name = LxStr::new(name);
    if plus {
        buffer.dir_entry_plus(name, next, fuse_entry_out::new_dot(ino, lx::S_IFDIR))
    } else {
        buffer.dir_entry(name, ino, next, lx::DT_DIR as u32)
    }
}

fn open_flags(flags: u32) -> lx::Result<i32> {
    if flags & (lx::O_CREAT | lx::O_EXCL) as u32 != 0 {
        return Err(lx::Error::EINVAL);
    }
    create_flags(flags)
}

/// Flags to open an existing file again without changing it.
fn reopen_flags(flags: i32) -> i32 {
    flags & !(lx::O_CREAT | lx::O_EXCL | lx::O_TRUNC)
}

fn create_flags(flags: u32) -> lx::Result<i32> {
    let guest_only = lx::__FMODE_EXEC | lx::O_LARGEFILE | lx::O_NOFOLLOW;
    let supported = (lx::O_ACCESS_MASK
        | lx::O_CREAT
        | lx::O_EXCL
        | lx::O_TRUNC
        | lx::O_APPEND
        | lx::O_NONBLOCK
        | lx::O_DSYNC
        | lx::O_DIRECT
        | lx::O_DIRECTORY
        | lx::O_NOATIME
        | lx::O_SYNC
        | guest_only) as u32;
    if flags & !supported != 0 {
        return Err(lx::Error::EINVAL);
    }
    Ok(flags as i32 & !guest_only)
}

fn stat_to_fuse_attr(stat: &lx::Stat, guest_ino: u64) -> fuse_attr {
    fuse_attr {
        ino: guest_ino,
        size: stat.file_size,
        blocks: stat.block_count,
        atime: stat.access_time.seconds as u64,
        mtime: stat.write_time.seconds as u64,
        ctime: stat.change_time.seconds as u64,
        atimensec: stat.access_time.nanoseconds as u32,
        mtimensec: stat.write_time.nanoseconds as u32,
        ctimensec: stat.change_time.nanoseconds as u32,
        mode: stat.mode,
        nlink: stat.link_count as u32,
        uid: stat.uid,
        gid: stat.gid,
        rdev: stat.device_nr_special as u32,
        blksize: stat.block_size as u32,
        padding: 0,
    }
}

fn sx_time(ts: &lx::StatExTimestamp) -> fuse_sx_time {
    fuse_sx_time {
        sec: ts.seconds,
        nsec: ts.nanoseconds,
        _rsvd: 0,
    }
}

fn statx_to_fuse_statx(stat: &lx::StatEx, guest_ino: u64) -> fuse_statx {
    fuse_statx {
        mask: stat.mask.into_bits(),
        blksize: stat.block_size,
        attributes: stat.attributes.into_bits(),
        nlink: stat.link_count,
        uid: stat.uid,
        gid: stat.gid,
        mode: stat.mode,
        ino: guest_ino,
        size: stat.file_size,
        blocks: stat.block_count,
        attributes_mask: stat.attributes_mask.into_bits(),
        atime: sx_time(&stat.access_time),
        btime: sx_time(&stat.creation_time),
        mtime: sx_time(&stat.write_time),
        ctime: sx_time(&stat.change_time),
        rdev_major: stat.rdev_major,
        rdev_minor: stat.rdev_minor,
        dev_major: stat.dev_major,
        dev_minor: stat.dev_minor,
        _rsvd1: 0,
        _rsvd2: [0; 14],
    }
}

fn setattr_to_lx(arg: &fuse_setattr_in, thread_uid: lx::uid_t) -> SetAttributes {
    let mut attr = SetAttributes {
        thread_uid,
        ..Default::default()
    };
    if arg.valid & FATTR_MODE != 0 {
        attr.mode = Some(arg.mode);
    }
    if arg.valid & FATTR_UID != 0 {
        attr.uid = Some(arg.uid);
    }
    if arg.valid & FATTR_GID != 0 {
        attr.gid = Some(arg.gid);
    }
    if arg.valid & FATTR_SIZE != 0 {
        attr.size = Some(arg.size as i64);
    }
    if arg.valid & FATTR_ATIME != 0 {
        attr.atime = if arg.valid & FATTR_ATIME_NOW != 0 {
            SetTime::Now
        } else {
            SetTime::Set(Duration::new(arg.atime, arg.atimensec))
        };
    }
    if arg.valid & FATTR_MTIME != 0 {
        attr.mtime = if arg.valid & FATTR_MTIME_NOW != 0 {
            SetTime::Now
        } else {
            SetTime::Set(Duration::new(arg.mtime, arg.mtimensec))
        };
    }
    if arg.valid & FATTR_CTIME != 0 {
        attr.ctime = SetTime::Set(Duration::new(arg.ctime, arg.ctimensec));
    }
    attr
}

fn statfs_to_fuse(stat: &lx::StatFs) -> fuse_kstatfs {
    fuse_kstatfs::new(
        stat.block_count,
        stat.free_block_count,
        stat.available_block_count,
        stat.file_count,
        stat.available_file_count,
        stat.block_size as u32,
        stat.maximum_file_name_length as u32,
        stat.block_size as u32,
    )
}
