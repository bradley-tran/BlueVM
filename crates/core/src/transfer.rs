//! Whole VMs in one file, as a backup or for another PC. The format is in
//! `archive`. An imported file can come from anybody, so its configuration only
//! decides about the VM itself and never names a place on this PC.
use crate::{
    DISK, InventoryError, Lease, Library, NEWEST_VERSION, Progress, TPM_MEMORY, TpmFile, Uuid, Vm,
    archive::{self, Part},
    disk, grow, lock, size_label,
    snapshot::timestamp,
};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    fs::{self, File, OpenOptions},
    io,
    ops::ControlFlow,
    os::windows::{ffi::OsStrExt, fs::OpenOptionsExt},
    path::{Path, PathBuf},
    ptr::null_mut,
};
use windows_sys::Win32::Storage::FileSystem::{
    GetDiskFreeSpaceExW, GetVolumeInformationW, GetVolumePathNameW,
};

pub const EXTENSION: &str = "bluevm";
pub const EXPORT_NOTE: &str =
    "Shared folders, saved memory and the disc in the DVD drive are not part of an exported VM.";
const NEEDS_PASSWORD: &str =
    "this VM has a TPM, whose keys must not be readable. Choose a password for the file";
const DAMAGED: &str = "the exported file is damaged or not from BlueVM";
/// The file with the UEFI variables takes less than one MiB.
const MAX_VARS: u64 = 16 << 20;
const FAT32_LIMIT: u64 = 4 << 30;

#[derive(Serialize, Deserialize)]
struct Manifest {
    /// Of the VM, not of BlueVM.
    vm: serde_json::Value,
    created_utc: String,
    files: Vec<Entry>,
    /// About how much space the files take.
    bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Entry {
    name: String,
    size: u64,
}

/// What is in an exported file.
#[derive(Debug, Clone)]
pub struct Exported {
    pub vm: Vm,
    pub created_utc: String,
    /// About how much space the imported VM takes.
    pub bytes: u64,
}

fn is_tpm(name: &str) -> bool {
    name.starts_with("tpm-")
}

/// Only the last part of a path, which says nothing about the PC it is from.
fn shorten(path: &mut PathBuf) {
    *path = path.file_name().map(PathBuf::from).unwrap_or_default();
}

impl Vm {
    /// Whether the VM or one of its snapshots has a TPM.
    pub fn has_tpm(&self) -> bool {
        self.files().iter().any(|name| is_tpm(name))
    }

    /// The VM without what only exists on this PC.
    fn portable(&self) -> Self {
        let mut vm = self.clone();
        shorten(&mut vm.iso);
        if let Some(windows) = &mut vm.windows {
            shorten(&mut windows.drivers);
        }
        vm.shares.clear();
        vm.disc = None;
        vm.suspended = None;
        vm.resume_after_sign_in = false;
        // The file can come from somebody else.
        vm.microphone = false;
        for forward in &mut vm.network.forwards {
            forward.lan = false;
        }
        if let Some(storage) = &mut vm.storage {
            for snapshot in &mut storage.snapshots {
                snapshot.memory = None;
            }
        }
        vm.version = vm.needed_version();
        vm
    }

    /// Everything that belongs to the VM, in a fixed order.
    fn all_files(&self) -> BTreeSet<String> {
        self.files().into_iter().chain([DISK.into()]).collect()
    }
}

/// Passes on how much is done, and stops if someone cancels.
fn reporter(
    total: u64,
    mut progress: impl FnMut(Progress) -> ControlFlow<()>,
) -> impl FnMut(u64) -> Result<()> {
    let mut processed = 0;
    move |bytes| {
        // The total of an export is only an estimate.
        processed = (processed + bytes).min(total);
        if progress(Progress { processed, total }).is_break() {
            return Err(InventoryError::Canceled.into());
        }
        Ok(())
    }
}

fn wide(path: &Path) -> Vec<u16> {
    path.as_os_str().encode_wide().chain([0]).collect()
}

/// Bytes that this user can still write to the drive of this directory.
pub fn free_space(dir: &Path) -> Result<u64> {
    let mut free = 0;
    // SAFETY: the path is NUL-terminated and the output is writable.
    let ok = unsafe { GetDiskFreeSpaceExW(wide(dir).as_ptr(), &mut free, null_mut(), null_mut()) };
    ensure!(ok != 0, io::Error::last_os_error());
    Ok(free)
}

fn is_fat32(path: &Path) -> bool {
    let mut root = [0; 261];
    let mut name = [0; 32];
    // SAFETY: the path is NUL-terminated, and both outputs have the lengths
    // given with them.
    let ok = unsafe {
        GetVolumePathNameW(wide(path).as_ptr(), root.as_mut_ptr(), root.len() as u32) != 0
            && GetVolumeInformationW(
                root.as_ptr(),
                null_mut(),
                0,
                null_mut(),
                null_mut(),
                null_mut(),
                name.as_mut_ptr(),
                name.len() as u32,
            ) != 0
    };
    ok && String::from_utf16_lossy(&name).starts_with("FAT32")
}

/// Why this VM may not fit into a file at this path.
pub fn export_warning(vm_dir: &Path, path: &Path) -> Option<String> {
    let bytes = grow::host_bytes(vm_dir).ok()?;
    let path = std::path::absolute(path).ok()?;
    (bytes >= FAT32_LIMIT && is_fat32(&path)).then(|| {
        format!(
            "This drive uses FAT32, which only has room for files up to 4 GiB. The VM takes {} before compression.",
            size_label(bytes)
        )
    })
}

impl Lease {
    /// Names and sizes of the files, and how much space they take.
    fn contents(&self, vm: &Vm) -> Result<(Vec<Entry>, u64)> {
        let mut files = Vec::new();
        let mut bytes = 0;
        for name in vm.all_files() {
            let path = self.dir.join(&name);
            disk::regular(&path).with_context(|| format!("{name} of this VM is missing"))?;
            let size = if name == DISK {
                // An interrupted change of the size can leave a longer file.
                vm.sizes().base
            } else if is_tpm(&name) {
                // A new one has nothing to export.
                TpmFile::open(&path)?.1.map_or(0, |m| m.len() as u64)
            } else {
                fs::metadata(&path)?.len()
            };
            bytes += grow::allocated(&path).unwrap_or(size).min(size);
            files.push(Entry { name, size });
        }
        Ok((files, bytes))
    }

    fn read_parts(&self, files: &[Entry], take: &mut dyn FnMut(Part) -> bool) -> Result<()> {
        for (number, Entry { name, size }) in (0..).zip(files) {
            let path = self.dir.join(name);
            let mut more = true;
            let mut take = |at, data: &[u8]| {
                more = take(Part {
                    file: number,
                    at,
                    data: data.to_vec(),
                });
                more
            };
            if is_tpm(name) {
                if let Some(memory) = TpmFile::open(&path)?.1 {
                    take(0, &memory);
                }
            } else {
                let file = disk::exclusive(&path, false)?;
                disk::contents(&file, *size, take).with_context(|| format!("read {name}"))?;
            }
            if !more {
                break;
            }
        }
        Ok(())
    }
}

impl Library {
    /// Write a VM that is shut down to one file, and return the size of that
    /// file. Without a password everybody can read it.
    pub fn export(
        &self,
        id: Uuid,
        path: &Path,
        password: Option<&str>,
        replace: bool,
        progress: impl FnMut(Progress) -> ControlFlow<()>,
    ) -> Result<u64> {
        let lease = self.edit(id)?;
        ensure!(
            lease.vm.installed,
            "boot the installed system once and shut down before exporting"
        );
        ensure!(password != Some(""), "enter a password");
        ensure!(password.is_some() || !lease.vm.has_tpm(), NEEDS_PASSWORD);
        let path = std::path::absolute(path)?;
        let name = path.file_name().context("enter a file name")?;
        let parent = path.parent().context("enter a file name")?;
        let parent = parent
            .canonicalize()
            .with_context(|| format!("locate {}", parent.display()))?;
        ensure!(
            !parent.starts_with(self.0.canonicalize()?),
            "choose a folder outside BlueVM's library"
        );
        let check_target = || {
            ensure!(!path.is_dir(), "{} is a folder", path.display());
            ensure!(
                replace || !path.try_exists()?,
                "{} already exists",
                path.display()
            );
            Ok(())
        };
        check_target()?;
        if let Some(storage) = &lease.vm.storage {
            for chain in storage.chains() {
                lease.open_clean(chain)?;
            }
        } else {
            lease.open_clean(&[])?;
        }
        let vm = lease.vm.portable();
        let (files, bytes) = lease.contents(&vm)?;
        let manifest = Manifest {
            vm: serde_json::to_value(&vm)?,
            created_utc: timestamp(),
            files: files.clone(),
            bytes,
        };
        let mut partial = name.to_owned();
        partial.push(".partial");
        let partial = parent.join(partial);
        let mut report = reporter(bytes, progress);
        report(0)?;
        // Nobody else writes to it, and an interrupted export can be repeated.
        let file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .share_mode(0)
            .open(&partial)
            .with_context(|| format!("create {}", partial.display()))?;
        let result = (|| {
            let write = archive::write(
                &file,
                password,
                &manifest,
                |take| lease.read_parts(&files, take),
                &mut report,
            );
            if let Err(error) = write {
                let size = file.metadata().map_or(0, |m| m.len());
                if size + 2 * archive::PART as u64 > FAT32_LIMIT && is_fat32(&path) {
                    bail!(
                        "the file does not fit. This drive uses FAT32, which only has room for files up to 4 GiB"
                    );
                }
                return Err(error);
            }
            file.sync_all().context("write the exported file")?;
            // The last chance to cancel.
            report(bytes)?;
            let size = file.metadata()?.len();
            drop(file);
            check_target()?;
            fs::rename(&partial, &path).with_context(|| format!("create {}", path.display()))?;
            Ok(size)
        })();
        if result.is_err() {
            let _ = fs::remove_file(&partial);
        }
        result
    }

    /// Add the VM in an exported file. It keeps its ID, and with it the hardware
    /// that the guest sees, unless the library already has this VM.
    pub fn import(
        &self,
        file: ExportFile,
        password: Option<&str>,
        name: Option<String>,
        progress: impl FnMut(Progress) -> ControlFlow<()>,
    ) -> Result<Vm> {
        let mut report = reporter(file.size, progress);
        let (reader, files, Exported { mut vm, bytes, .. }) = file.read(password)?;
        if let Some(name) = name {
            vm.name = name;
        }
        if self.dir(vm.id).try_exists()? {
            let origin = vm.origin();
            vm.id = Uuid::new_v4();
            if let Some(storage) = &mut vm.storage {
                storage.origin = Some(origin);
            }
            vm.version = vm.needed_version();
        }
        vm.validate()?;
        self.check_new_name(&vm)?;
        let free = free_space(&self.0)?;
        ensure!(
            bytes <= free,
            "the VM needs {}, but the drive with the library only has {} free",
            size_label(bytes),
            size_label(free)
        );
        report(0)?;
        self.publish(vm, "importing", |vm, stage| {
            let mut targets = files
                .iter()
                .map(|entry| Target::create(stage, entry))
                .collect::<Result<Vec<_>>>()?;
            reader.parts(
                |file| files.get(file as usize).map(|entry| entry.size),
                |part| {
                    targets[part.file as usize]
                        .write(&part)
                        .context("write the imported VM")
                },
                &mut report,
            )?;
            for (target, entry) in targets.into_iter().zip(&files) {
                target.finish(&stage.join(&entry.name))?;
            }
            let lease = Lease {
                vm: vm.clone(),
                dir: stage.to_owned(),
                _guard: lock(&stage.join("run.lock"))?,
            };
            lease.check_layers().context(DAMAGED)
        })
    }
}

/// A file of an imported VM.
enum Target {
    File(File),
    /// Its contents never reach the drive in the clear.
    Tpm(Vec<u8>),
}

impl Target {
    fn create(dir: &Path, entry: &Entry) -> Result<Self> {
        if is_tpm(&entry.name) {
            return Ok(Self::Tpm(vec![0; entry.size as usize]));
        }
        let file = File::create_new(dir.join(&entry.name))?;
        disk::set_sparse(&file).context("importing a VM needs sparse files, use NTFS")?;
        file.set_len(entry.size)?;
        Ok(Self::File(file))
    }

    fn write(&mut self, part: &Part) -> Result<()> {
        match self {
            Self::File(file) => disk::fill(file, part.at, &part.data),
            Self::Tpm(memory) => {
                memory[part.at as usize..][..part.data.len()].copy_from_slice(&part.data);
                Ok(())
            }
        }
    }

    fn finish(self, path: &Path) -> Result<()> {
        match self {
            Self::File(file) => file.sync_all().context("write the imported VM"),
            Self::Tpm(memory) => {
                TpmFile::create(path)?;
                if !memory.is_empty() {
                    TpmFile::open(path)?.0.write(&memory)?;
                }
                Ok(())
            }
        }
    }
}

type Reader = archive::Reader<File>;

/// An exported file that has not been read yet.
pub struct ExportFile {
    file: File,
    header: archive::Header,
    size: u64,
}

impl ExportFile {
    pub fn open(path: &Path) -> Result<Self> {
        let mut file = OpenOptions::new()
            .read(true)
            // Readers only, until the import is complete.
            .share_mode(1)
            .open(path)
            .with_context(|| format!("open {}", path.display()))?;
        let size = file.metadata()?.len();
        let header = archive::Header::read(&mut file)?;
        Ok(Self { file, header, size })
    }

    pub fn needs_password(&self) -> bool {
        self.header.needs_password()
    }

    /// Read everything without creating a VM.
    pub fn check(
        self,
        password: Option<&str>,
        progress: impl FnMut(Progress) -> ControlFlow<()>,
    ) -> Result<Exported> {
        let mut report = reporter(self.size, progress);
        let (reader, files, exported) = self.read(password)?;
        report(0)?;
        reader.parts(
            |file| files.get(file as usize).map(|entry| entry.size),
            |_| Ok(()),
            &mut report,
        )?;
        Ok(exported)
    }

    /// Read and check the configuration.
    fn read(self, password: Option<&str>) -> Result<(Reader, Vec<Entry>, Exported)> {
        let (reader, manifest): (_, Manifest) = Reader::open(&self.header, self.file, password)?;
        let version = manifest.vm.get("version").and_then(|v| v.as_u64());
        ensure!(
            version <= Some(NEWEST_VERSION.into()),
            "a newer version of BlueVM exported this VM"
        );
        let vm: Vm = serde_json::from_value(manifest.vm).context(DAMAGED)?;
        // Never trust the file to have left out everything.
        let vm = vm.portable();
        vm.validate().context(DAMAGED)?;
        ensure!(vm.installed, DAMAGED);
        // People read these, for example in a terminal.
        let label = vm.custom_iso.as_ref().map(|iso| iso.label.as_str());
        let created = vm.snapshots().iter().map(|s| s.created_utc.as_str());
        let iso = vm.iso.to_string_lossy();
        let texts = created.chain(label).chain([&*manifest.created_utc, &*iso]);
        for text in texts {
            ensure!(!text.chars().any(char::is_control), DAMAGED);
        }
        let names: Vec<_> = manifest.files.iter().map(|f| &f.name).collect();
        ensure!(names.into_iter().eq(&vm.all_files()), DAMAGED);
        let sizes = vm.sizes();
        for Entry { name, size } in &manifest.files {
            let fits = if name == DISK {
                *size == sizes.base
            } else if is_tpm(name) {
                [0, TPM_MEMORY as u64].contains(size)
            } else if name.starts_with("vars-") {
                *size <= MAX_VARS
            } else {
                // A layer also has tables and a log.
                *size <= sizes.disk + sizes.disk / 8 + (1 << 30)
            };
            ensure!(fits, DAMAGED);
        }
        let exported = Exported {
            vm,
            created_utc: manifest.created_utc,
            bytes: manifest.bytes,
        };
        Ok((reader, manifest.files, exported))
    }
}

#[cfg(test)]
mod tests;
