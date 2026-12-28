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
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

const ATTRIBUTE_TIMEOUT: Duration = Duration::from_millis(1);
// Zero entry timeout ensures renames and host-side updates always re-lookup.
const ENTRY_TIMEOUT: Duration = Duration::from_secs(0);
const SYNTHETIC_ROOT_FH: u64 = u64::MAX;
const INO_NAMESPACE_MULTIPLIER: u64 = 0x9E37_79B9_7F4A_7C15;

struct ShareVolume {
    name: String,
    id: u32,
    read_only: bool,
    stable_ids: bool,
    volume: LxVolume,
}

impl ShareVolume {
    fn new(id: u32, share: &SharedFolder) -> Result<Self> {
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
            name: share.name.clone(),
            id,
            read_only: share.read_only,
            stable_ids,
            volume,
        })
    }

    fn map_ino(&self, raw: u64) -> u64 {
        raw ^ u64::from(self.id).wrapping_mul(INO_NAMESPACE_MULTIPLIER)
    }

    fn dedup_key(&self, raw_ino: u64, rel_path: &Path) -> DedupKey {
        if self.stable_ids {
            DedupKey::Ino(self.id, raw_ino)
        } else {
            DedupKey::Path(self.id, rel_path.to_path_buf())
        }
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
enum DedupKey {
    Ino(u32, u64),
    Path(u32, PathBuf),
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

    fn insert_or_lookup(
        &mut self,
        vol_idx: usize,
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
                vol_idx,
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

    fn evict_path_key(&mut self, vol_id: u32, path: &Path) {
        self.dedup
            .remove(&DedupKey::Path(vol_id, path.to_path_buf()));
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
    shares: Arc<[SharedFolder]>,
    volumes: Arc<[ShareVolume]>,
    state: Arc<Mutex<FsState>>,
}

impl AggregateFs {
    pub(crate) fn new(shares: &[SharedFolder]) -> Result<Self> {
        let mut volumes = Vec::with_capacity(shares.len());
        for (i, share) in shares.iter().enumerate() {
            volumes.push(ShareVolume::new(u32::try_from(i + 1)?, share)?);
        }
        Ok(Self {
            shares: shares.into(),
            volumes: volumes.into(),
            state: Arc::new(Mutex::new(FsState::new())),
        })
    }

    pub(crate) fn save(&self, session: SessionState) -> Result<SavedShares> {
        let state = self.state.lock().unwrap();
        let mut inodes: Vec<_> = state
            .inodes
            .iter()
            .map(|(&id, inode)| {
                let key = self.volumes[inode.vol_idx].dedup_key(inode.raw_ino, &inode.rel_path);
                (id, inode.clone(), state.dedup.get(&key) == Some(&id))
            })
            .collect();
        inodes.sort_unstable_by_key(|(id, ..)| *id);
        let mut files: Vec<_> = state
            .files
            .iter()
            .map(|(&fh, open)| SavedFile {
                fh,
                node_id: open.node_id,
                flags: open.flags,
                identity: open
                    .file
                    .as_ref()
                    .and_then(|f| Identity::of(f, self.volumes[open.vol_idx].stable_ids).ok()),
            })
            .collect();
        files.sort_unstable_by_key(|f| f.fh);
        Ok(SavedShares {
            shares: self.shares.to_vec(),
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

    pub(crate) fn restore(&self, saved: SavedShares) -> Result<SessionState> {
        ensure!(
            *saved.shares == *self.shares,
            "the shared folders have changed"
        );
        let mut state = self.state.lock().unwrap();
        state.clear();
        for (id, inode, known) in saved.inodes {
            let vol = self
                .volumes
                .get(inode.vol_idx)
                .context("saved shared folder mismatch")?;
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
                tracing::warn!(fh = saved.fh, "dropping a shared file without a node");
                continue;
            };
            let vol = &self.volumes[inode.vol_idx];
            // Never let the guest continue in a file that took this one's place.
            let file = saved.identity.and_then(|identity| {
                let file = vol.volume.open(&inode.rel_path, saved.flags, None).ok()?;
                (Identity::of(&file, vol.stable_ids).ok()? == identity).then_some(file)
            });
            if file.is_none() {
                tracing::warn!(
                    share = vol.name,
                    path = %inode.rel_path.display(),
                    "a file that the guest had open is gone or was replaced"
                );
            }
            let open = OpenFile {
                vol_idx: inode.vol_idx,
                node_id: saved.node_id,
                guest_ino: inode.guest_ino,
                read_only: vol.read_only,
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
            nlink: (self.volumes.len() as u32).saturating_add(2),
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
            nlink: (self.volumes.len() as u32).saturating_add(2),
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
        let inode = state.inodes.get(&node_id).ok_or(lx::Error::EINVAL)?;
        Ok((inode.vol_idx, inode.rel_path.clone(), inode.guest_ino))
    }

    fn check_writable(&self, vol_idx: usize) -> lx::Result<()> {
        if self.volumes[vol_idx].read_only {
            Err(lx::Error::EROFS)
        } else {
            Ok(())
        }
    }

    fn child_rel_path(parent: &Path, name: &LxStr) -> lx::Result<PathBuf> {
        check_name(name.as_bytes())?;
        let mut path = parent.to_path_buf();
        path.push_lx(name)?;
        Ok(path)
    }

    fn entry_for_stat(
        &self,
        vol_idx: usize,
        rel_path: PathBuf,
        stat: &lx::Stat,
    ) -> lx::Result<fuse_entry_out> {
        let vol = &self.volumes[vol_idx];
        let (node_id, guest_ino) = self.state.lock().unwrap().insert_or_lookup(
            vol_idx,
            vol,
            rel_path,
            stat.inode_nr,
            stat.mode,
        )?;
        Ok(fuse_entry_out::new(
            node_id,
            ENTRY_TIMEOUT,
            ATTRIBUTE_TIMEOUT,
            stat_to_fuse_attr(stat, guest_ino),
        ))
    }

    fn lookup_share_root(&self, vol_idx: usize) -> lx::Result<fuse_entry_out> {
        let vol = &self.volumes[vol_idx];
        let stat = vol.volume.lstat(Path::new(""))?;
        self.entry_for_stat(vol_idx, PathBuf::new(), &stat)
    }

    fn lookup_in_dir(
        &self,
        vol_idx: usize,
        parent_path: &Path,
        name: &LxStr,
    ) -> lx::Result<fuse_entry_out> {
        let child_path = Self::child_rel_path(parent_path, name)?;
        let stat = self.volumes[vol_idx].volume.lstat(&child_path)?;
        self.entry_for_stat(vol_idx, child_path, &stat)
    }

    fn read_synthetic_root_dir(&self, offset: u64, size: u32, plus: bool) -> lx::Result<Vec<u8>> {
        let mut buffer = Vec::with_capacity(size as usize);
        let mut index = offset;
        let mut count = 0u32;
        while let Some(next) = index.checked_add(1) {
            let fit = match index {
                0 => emit_dot(&mut buffer, ".", FUSE_ROOT_ID, next, plus),
                1 => emit_dot(&mut buffer, "..", FUSE_ROOT_ID, next, plus),
                n => {
                    let Some(vol_idx) = usize::try_from(n - 2)
                        .ok()
                        .filter(|&i| i < self.volumes.len())
                    else {
                        break;
                    };
                    let vol = &self.volumes[vol_idx];
                    let name = LxStr::new(&vol.name);
                    if plus {
                        if !buffer.check_dir_entry_plus(name) {
                            false
                        } else {
                            match self.lookup_share_root(vol_idx) {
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
                break;
            }
            count += 1;
            index = next;
        }
        if count == 0 && index < (self.volumes.len() as u64).saturating_add(2) {
            return Err(lx::Error::EINVAL);
        }
        Ok(buffer)
    }

    fn read_real_dir(&self, fh: u64, offset: u64, size: u32, plus: bool) -> lx::Result<Vec<u8>> {
        let (vol_idx, parent_path, self_guest_ino) = {
            let state = self.state.lock().unwrap();
            let open = state.files.get(&fh).ok_or(lx::Error::EBADF)?;
            let parent_path = state
                .inodes
                .values()
                .find(|ino| ino.vol_idx == open.vol_idx && ino.guest_ino == open.guest_ino)
                .map(|ino| ino.rel_path.clone())
                .ok_or(lx::Error::ENOENT)?;
            (open.vol_idx, parent_path, open.guest_ino)
        };
        let vol = &self.volumes[vol_idx];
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
        let open = files.get_mut(&fh).ok_or(lx::Error::EBADF)?;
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
        self.check_writable(vol_idx)?;
        let child_path = Self::child_rel_path(&parent_path, name)?;
        let vol = &self.volumes[vol_idx];
        vol.volume.unlink(&child_path, flags)?;
        if !vol.stable_ids {
            self.state
                .lock()
                .unwrap()
                .evict_path_key(vol.id, &child_path);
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
            let vol_idx = self
                .volumes
                .iter()
                .position(|v| v.name.as_bytes() == name.as_bytes())
                .ok_or(lx::Error::ENOENT)?;
            return self.lookup_share_root(vol_idx);
        }
        let (vol_idx, parent_path, _) = self.get_inode(request.node_id())?;
        self.lookup_in_dir(vol_idx, &parent_path, name)
    }

    fn forget(&self, node_id: u64, lookup_count: u64) {
        if node_id == FUSE_ROOT_ID {
            return;
        }
        let mut state = self.state.lock().unwrap();
        let remove_key = if let Some(inode) = state.inodes.get_mut(&node_id) {
            inode.lookup_count = inode.lookup_count.saturating_sub(lookup_count);
            if inode.lookup_count == 0 {
                let vol = &self.volumes[inode.vol_idx];
                Some(vol.dedup_key(inode.raw_ino, &inode.rel_path))
            } else {
                None
            }
        } else {
            None
        };
        if let Some(key) = remove_key {
            state.inodes.remove(&node_id);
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
            let open = state.files.get(&fh).ok_or(lx::Error::EBADF)?;
            let stat: lx::Stat = open.file()?.fstat()?.into();
            stat_to_fuse_attr(&stat, open.guest_ino)
        } else if node_id == FUSE_ROOT_ID {
            self.synthetic_root_attr()
        } else {
            let (vol_idx, rel_path, guest_ino) = self.get_inode(node_id)?;
            let stat = self.volumes[vol_idx].volume.lstat(&rel_path)?;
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
            let open = state.files.get(&fh).ok_or(lx::Error::EBADF)?;
            statx_to_fuse_statx(&open.file()?.fstat()?, open.guest_ino)
        } else if node_id == FUSE_ROOT_ID {
            self.synthetic_root_statx(mask)
        } else {
            let (vol_idx, rel_path, guest_ino) = self.get_inode(node_id)?;
            statx_to_fuse_statx(&self.volumes[vol_idx].volume.statx(&rel_path)?, guest_ino)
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
            let open = state.files.get(&arg.fh).ok_or(lx::Error::EBADF)?;
            if mutating && open.read_only {
                return Err(lx::Error::EROFS);
            }
            open.file()?.set_attr(attrs)?;
            let stat: lx::Stat = open.file()?.fstat()?.into();
            stat_to_fuse_attr(&stat, open.guest_ino)
        } else {
            let (vol_idx, rel_path, guest_ino) = self.get_inode(node_id)?;
            if mutating {
                self.check_writable(vol_idx)?;
            }
            let stat = self.volumes[vol_idx]
                .volume
                .set_attr_stat(&rel_path, attrs)?;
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
        let vol = &self.volumes[vol_idx];
        if vol.read_only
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
            read_only: vol.read_only,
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
        self.check_writable(vol_idx)?;
        let child_path = Self::child_rel_path(&parent_path, name)?;
        let vol = &self.volumes[vol_idx];
        let create_opts = LxCreateOptions::new(arg.mode, request.uid(), request.gid());
        let file = vol.volume.open(&child_path, opts, Some(create_opts))?;
        let stat: lx::Stat = file.fstat()?.into();
        let mut state = self.state.lock().unwrap();
        let (node_id, guest_ino) =
            state.insert_or_lookup(vol_idx, vol, child_path, stat.inode_nr, stat.mode)?;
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
        self.check_writable(vol_idx)?;
        let child_path = Self::child_rel_path(&parent_path, name)?;
        let opts = LxCreateOptions::new(
            lx::S_IFDIR | (arg.mode & 0o7777),
            request.uid(),
            request.gid(),
        );
        let stat = self.volumes[vol_idx].volume.mkdir_stat(&child_path, opts)?;
        self.entry_for_stat(vol_idx, child_path, &stat)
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
        self.check_writable(vol_idx)?;
        let child_path = Self::child_rel_path(&parent_path, name)?;
        let opts = LxCreateOptions::new(arg.mode, request.uid(), request.gid());
        let stat = self.volumes[vol_idx]
            .volume
            .mknod_stat(&child_path, opts, arg.rdev as usize)?;
        self.entry_for_stat(vol_idx, child_path, &stat)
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
        self.check_writable(vol_idx)?;
        let child_path = Self::child_rel_path(&parent_path, name)?;
        let opts = LxCreateOptions::new(lx::S_IFLNK | 0o777, request.uid(), request.gid());
        let stat = self.volumes[vol_idx]
            .volume
            .symlink_stat(&child_path, target, opts)?;
        self.entry_for_stat(vol_idx, child_path, &stat)
    }

    fn read_link(&self, request: &Request) -> lx::Result<LxString> {
        if request.node_id() == FUSE_ROOT_ID {
            return Err(lx::Error::EINVAL);
        }
        let (vol_idx, rel_path, _) = self.get_inode(request.node_id())?;
        self.volumes[vol_idx].volume.read_link(&rel_path)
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
        self.check_writable(vol_idx)?;
        let child_path = Self::child_rel_path(&parent_path, name)?;
        let stat = self.volumes[vol_idx]
            .volume
            .link_stat(&target_path, &child_path)?;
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
        self.check_writable(vol_idx)?;
        let old_path = Self::child_rel_path(&old_parent, name)?;
        let new_path = Self::child_rel_path(&new_parent, new_name)?;
        let vol = &self.volumes[vol_idx];
        vol.volume.rename(&old_path, &new_path, flags)?;
        let mut state = self.state.lock().unwrap();
        if !vol.stable_ids {
            state.evict_path_key(vol.id, &old_path);
            state.evict_path_key(vol.id, &new_path);
        }
        state.update_renamed_paths(vol_idx, &old_path, &new_path);
        Ok(())
    }

    fn read(&self, _request: &Request, arg: &fuse_read_in) -> lx::Result<Vec<u8>> {
        let mut buffer = vec![0u8; arg.size as usize];
        let n = {
            let state = self.state.lock().unwrap();
            let open = state.files.get(&arg.fh).ok_or(lx::Error::EBADF)?;
            open.file()?.pread(&mut buffer, arg.offset as lx::off_t)?
        };
        buffer.truncate(n);
        Ok(buffer)
    }

    fn write(&self, request: &Request, arg: &fuse_write_in, data: &[u8]) -> lx::Result<usize> {
        let state = self.state.lock().unwrap();
        let open = state.files.get(&arg.fh).ok_or(lx::Error::EBADF)?;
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
            return Ok(fuse_kstatfs::new(0, 0, 0, 0, 0, 512, 255, 512));
        }
        let (vol_idx, rel_path, _) = self.get_inode(request.node_id())?;
        Ok(statfs_to_fuse(
            &self.volumes[vol_idx].volume.stat_fs(&rel_path)?,
        ))
    }

    fn fsync(&self, _request: &Request, fh: u64, flags: u32) -> lx::Result<()> {
        let state = self.state.lock().unwrap();
        let open = state.files.get(&fh).ok_or(lx::Error::EBADF)?;
        open.file()?.fsync(flags & FUSE_FSYNC_FDATASYNC != 0)
    }

    fn fsync_dir(&self, _request: &Request, fh: u64, flags: u32) -> lx::Result<()> {
        let state = self.state.lock().unwrap();
        let open = state.files.get(&fh).ok_or(lx::Error::EBADF)?;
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
