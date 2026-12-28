//! Offline installer catalog. A size match is only a hint until the entire
//! locked file has been hashed.
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::{File, OpenOptions},
    io::{Read, Seek},
    os::windows::fs::OpenOptionsExt,
    path::Path,
};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum InstallerId {
    #[default]
    #[serde(rename = "debian-live-13.8.0-amd64-xfce")]
    Debian,
    #[serde(rename = "ubuntu-26.04.1-desktop-amd64")]
    Ubuntu,
}

#[derive(Debug, Serialize)]
pub struct Installer {
    pub installer_id: InstallerId,
    pub name: &'static str,
    pub filename: &'static str,
    pub size_bytes: u64,
    pub sha256: &'static str,
    pub download_url: &'static str,
    pub default_memory_mib: u32,
}

pub const INSTALLERS: [Installer; 2] = [
    Installer {
        installer_id: InstallerId::Debian,
        name: "Debian 13.8.0 Xfce",
        filename: "debian-live-13.8.0-amd64-xfce.iso",
        size_bytes: 3_847_454_720,
        sha256: "99e40aa5a1602454f28042a1199852e90c283182f29ba3736cb4f3f0fe174dae",
        download_url: "https://cdimage.debian.org/debian-cd/13.8.0-live/amd64/iso-hybrid/debian-live-13.8.0-amd64-xfce.iso",
        default_memory_mib: 4096,
    },
    Installer {
        installer_id: InstallerId::Ubuntu,
        name: "Ubuntu Desktop 26.04.1 LTS",
        filename: "ubuntu-26.04.1-desktop-amd64.iso",
        size_bytes: 6_482_409_472,
        sha256: "601e30fbf5d97759367c632e2c33630665039b7e2158fd068403da3ccf1bda1f",
        download_url: "https://releases.ubuntu.com/26.04.1/ubuntu-26.04.1-desktop-amd64.iso",
        default_memory_mib: 6144,
    },
];

impl InstallerId {
    pub fn image(self) -> &'static Installer {
        INSTALLERS.iter().find(|i| i.installer_id == self).unwrap()
    }

    pub fn warning(self, cpus: u32, memory_mib: u32, disk_gib: u32) -> Option<&'static str> {
        (self == Self::Ubuntu && (cpus < 2 || memory_mib < 6144 || disk_gib < 25))
            .then_some("Ubuntu recommends at least 2 vCPUs, 6144 MiB RAM and a 25 GiB disk. Smaller VMs may be slow or fail to install.")
    }

    pub fn candidate(size_bytes: u64) -> Option<Self> {
        INSTALLERS
            .iter()
            .find(|i| i.size_bytes == size_bytes)
            .map(|i| i.installer_id)
    }

    pub fn open(self, path: &Path) -> Result<File> {
        let (actual, file) = verified_iso(path)?;
        ensure!(
            actual == self,
            "This VM requires {}. The selected image is {}.",
            self.image().filename,
            actual.image().filename
        );
        Ok(file)
    }
}

fn verify(mut file: File, image: &Installer) -> Result<File> {
    let mut hash = Sha256::new();
    let mut buf = vec![0; 1024 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
    }
    ensure!(
        format!("{:x}", hash.finalize()) == image.sha256,
        "Installer SHA-256 mismatch. Use the official {}",
        image.filename
    );
    file.rewind()?;
    Ok(file)
}

pub fn verified_iso(path: &Path) -> Result<(InstallerId, File)> {
    let file = OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(path)
        .with_context(|| format!("open installer {}", path.display()))?;
    let id = InstallerId::candidate(file.metadata()?.len())
        .context("Unsupported ISO size. Choose a supported installer or run bluevm images.")?;
    Ok((id, verify(file, id.image())?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_is_unambiguous() {
        for i in &INSTALLERS {
            assert_eq!(InstallerId::candidate(i.size_bytes), Some(i.installer_id));
            assert!(i.download_url.ends_with(i.filename));
            assert_eq!(i.sha256.len(), 64);
            assert!(i.sha256.bytes().all(|b| b.is_ascii_hexdigit()));
            assert_eq!(
                serde_json::to_value(i.installer_id).unwrap(),
                i.filename.trim_end_matches(".iso")
            );
        }
        assert_eq!(InstallerId::candidate(0), None);
        assert_eq!(InstallerId::Debian.image().default_memory_mib, 4096);
        assert_eq!(InstallerId::Ubuntu.image().default_memory_mib, 6144);
        assert!(InstallerId::Ubuntu.warning(2, 6144, 25).is_none());
        for (c, m, d) in [(1, 6144, 25), (2, 6143, 25), (2, 6144, 24)] {
            assert!(InstallerId::Ubuntu.warning(c, m, d).is_some());
            assert!(InstallerId::Debian.warning(c, m, d).is_none());
        }
    }

    #[test]
    fn verify_contents_and_rewind() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join(INSTALLERS[1].filename);
        std::fs::write(&path, b"abc")?;
        assert!(verified_iso(&path).is_err());
        let mut image = INSTALLERS.into_iter().next().unwrap();
        image.sha256 = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        let mut f = verify(File::open(&path)?, &image)?;
        assert_eq!(f.stream_position()?, 0);
        drop(f);
        std::fs::write(&path, b"abd")?;
        assert!(verify(File::open(path)?, &image).is_err());
        Ok(())
    }
}
