//! Offline installer catalog and unverified images. A size match is only a hint
//! until the entire locked file has been hashed.
use crate::{
    Firmware, Vm,
    bootcfg::{self, BootFs},
    iso::{self, Iso},
    udf::Udf,
    windows,
};
use anyhow::{Context, Result, bail, ensure};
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
    #[serde(rename = "Fedora-Workstation-Live-45-1.4.x86_64")]
    Fedora,
    /// Any other image, described by the VM's `CustomIso`.
    #[serde(rename = "other")]
    Other,
}

/// An image that no publisher checksum in the catalog vouches for. The hash is
/// taken when the VM is created, so the file cannot change unnoticed later.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CustomIso {
    pub label: String,
    pub size_bytes: u64,
    pub sha256: String,
}

/// What a file looks like before it has been hashed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Candidate {
    Catalog(InstallerId),
    /// A bootable image outside the catalog, with its volume label or name.
    Custom(String),
}

/// How BlueVM can start an image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Detected {
    pub image: Candidate,
    /// Its boot menu names a kernel and an initrd.
    pub direct: bool,
    /// It has a boot loader for UEFI firmware.
    pub uefi: bool,
    /// It has a boot image for legacy BIOS firmware.
    pub bios: bool,
    /// It needs legacy PCI-IDE drives (e.g. ReactOS).
    pub ide: bool,
    /// It installs a BSD system (FreeBSD/GhostBSD, OpenBSD, NetBSD).
    pub bsd: bool,
    /// Override recommended memory when the image needs more than 4096 MiB (e.g. GhostBSD).
    pub default_memory_mib: Option<u32>,
    /// It installs Windows.
    pub windows: Option<windows::Media>,
}

impl Detected {
    pub fn catalog(id: InstallerId) -> Self {
        Self {
            image: Candidate::Catalog(id),
            direct: true,
            uefi: true,
            bios: true,
            ide: false,
            bsd: false,
            default_memory_mib: None,
            windows: None,
        }
    }

    pub fn default_memory_mib(&self) -> u32 {
        if let Some(mib) = self.default_memory_mib {
            return mib;
        }
        if self.windows.is_some() {
            return windows::DEFAULT_MEMORY_MIB;
        }
        match self.image {
            Candidate::Catalog(id) => id.default_memory_mib(),
            Candidate::Custom(_) => DEFAULT_MEMORY_MIB,
        }
    }

    pub fn supports(&self, firmware: Firmware) -> bool {
        match firmware {
            Firmware::Direct => self.direct,
            Firmware::Uefi => self.uefi,
            Firmware::Bios => self.bios,
        }
    }

    /// What to choose unless somebody wants something else.
    pub fn firmware(&self) -> Firmware {
        if self.direct {
            Firmware::Direct
        } else if self.uefi {
            Firmware::Uefi
        } else {
            Firmware::Bios
        }
    }

    /// Windows 7 / Server 2008 R2, legacy IDE guests (ReactOS), and BSD guests
    /// lack `viogpudo`, so default them to Bochs GOP/VBE framebuffer (`1234:1111`).
    pub fn display(&self) -> crate::DisplayMode {
        if self.bsd || self.ide || matches!(&self.windows, Some(m) if !m.supports_uefi) {
            crate::DisplayMode::Framebuffer
        } else {
            crate::DisplayMode::Gpu
        }
    }

    /// Why this image cannot start with `firmware`.
    pub fn unsupported_reason(&self, firmware: Firmware) -> &'static str {
        match firmware {
            Firmware::Direct if self.windows.is_some() => windows::NEEDS_FIRMWARE,
            Firmware::Direct if self.uefi => NEEDS_UEFI,
            Firmware::Direct => NEEDS_BIOS,
            Firmware::Uefi if self.windows.as_ref().is_some_and(|w| !w.supports_uefi) => {
                windows::WIN7_NEEDS_BIOS
            }
            Firmware::Uefi if self.direct => NEEDS_DIRECT,
            Firmware::Uefi => NEEDS_BIOS_ONLY,
            Firmware::Bios if self.direct => NEEDS_DIRECT,
            Firmware::Bios => NEEDS_UEFI_FOR_BIOS,
        }
    }
}

pub const NEEDS_UEFI: &str = "BlueVM found no Linux kernel and initrd in this ISO's boot menu, so it cannot start it directly. The ISO has a boot loader for UEFI.";
pub const NEEDS_BIOS: &str = "BlueVM found no Linux kernel and initrd in this ISO's boot menu, so it cannot start it directly. The ISO has a boot image for legacy BIOS.";
pub const NEEDS_DIRECT: &str =
    "This ISO has no boot loader for UEFI. BlueVM can only start it directly.";
pub const NEEDS_BIOS_ONLY: &str =
    "This ISO has no boot loader for UEFI. Use legacy BIOS firmware for it.";
pub const NEEDS_UEFI_FOR_BIOS: &str =
    "This ISO has no boot image for legacy BIOS. Use UEFI firmware for it.";

pub const UNVERIFIED_WARNING: &str = "BlueVM cannot verify this image and has not tested it. Compare its SHA-256 with the publisher's before you install.";
const DEFAULT_MEMORY_MIB: u32 = 4096;

#[derive(Debug, Serialize)]
pub struct Installer {
    pub installer_id: InstallerId,
    pub name: &'static str,
    #[serde(skip)]
    pub short_name: &'static str,
    pub filename: &'static str,
    pub size_bytes: u64,
    pub sha256: &'static str,
    pub download_url: &'static str,
    pub default_memory_mib: u32,
}

pub const INSTALLERS: [Installer; 3] = [
    Installer {
        installer_id: InstallerId::Debian,
        name: "Debian 13.8.0 Xfce",
        short_name: "Debian 13.8.0 Xfce",
        filename: "debian-live-13.8.0-amd64-xfce.iso",
        size_bytes: 3_847_454_720,
        sha256: "99e40aa5a1602454f28042a1199852e90c283182f29ba3736cb4f3f0fe174dae",
        download_url: "https://cdimage.debian.org/debian-cd/13.8.0-live/amd64/iso-hybrid/debian-live-13.8.0-amd64-xfce.iso",
        default_memory_mib: DEFAULT_MEMORY_MIB,
    },
    Installer {
        installer_id: InstallerId::Ubuntu,
        name: "Ubuntu Desktop 26.04.1 LTS",
        short_name: "Ubuntu 26.04.1 LTS",
        filename: "ubuntu-26.04.1-desktop-amd64.iso",
        size_bytes: 6_482_409_472,
        sha256: "601e30fbf5d97759367c632e2c33630665039b7e2158fd068403da3ccf1bda1f",
        download_url: "https://releases.ubuntu.com/26.04.1/ubuntu-26.04.1-desktop-amd64.iso",
        default_memory_mib: 6144,
    },
    Installer {
        installer_id: InstallerId::Fedora,
        name: "Fedora Workstation 45",
        short_name: "Fedora Workstation 45",
        filename: "Fedora-Workstation-Live-45-1.4.x86_64.iso",
        size_bytes: 2_925_092_864,
        sha256: "68338c6bfe4f0d64151f2e47efe9f44a8855ad05b460e56b844fb3fa2c9a3beb",
        download_url: "https://download.fedoraproject.org/pub/fedora/linux/releases/45/Workstation/x86_64/iso/Fedora-Workstation-Live-45-1.4.x86_64.iso",
        default_memory_mib: DEFAULT_MEMORY_MIB,
    },
];

impl InstallerId {
    /// Catalog details, unless the VM uses another image.
    pub fn image(self) -> Option<&'static Installer> {
        INSTALLERS.iter().find(|i| i.installer_id == self)
    }

    pub fn default_memory_mib(self) -> u32 {
        self.image()
            .map_or(DEFAULT_MEMORY_MIB, |i| i.default_memory_mib)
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
}

fn lock(path: &Path) -> Result<File> {
    // Other programs may read the image, but not change it while in use.
    OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(path)
        .with_context(|| format!("open {}", path.display()))
}

/// Open an ISO for the DVD drive of an installed VM. It can have any contents.
pub fn open_disc(path: &Path) -> Result<File> {
    let file = lock(path)?;
    let is_disc = Iso::open(&file).is_ok() || matches!(Udf::open(&file), Ok(Some(_)));
    ensure!(is_disc, "{} is not a disc image (ISO)", path.display());
    Ok(file)
}

/// Find out whether a VM with this firmware can start from its disc.
pub fn check_start(vm: &Vm) -> Result<()> {
    let path = vm.disc.as_deref();
    let path = path.context("there is no disc in the DVD drive")?;
    open_disc(path)?;
    let detected = detect_iso(path)?;
    match vm.firmware() {
        firmware if detected.supports(firmware) => Ok(()),
        firmware => bail!("{}", detected.unsupported_reason(firmware)),
    }
}

/// Hash the whole file and return to its start.
fn digest(file: &mut File) -> Result<String> {
    file.rewind()?;
    let mut hash = Sha256::new();
    let mut buf = vec![0; 1024 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
    }
    file.rewind()?;
    Ok(format!("{:x}", hash.finalize()))
}

fn verify(mut file: File, image: &Installer) -> Result<File> {
    ensure!(
        digest(&mut file)? == image.sha256,
        "Installer SHA-256 mismatch. Use the official {}",
        image.filename
    );
    Ok(file)
}

/// Open the ISO with the drivers for Windows.
pub fn open_drivers(path: &Path) -> Result<File> {
    let image = &windows::DRIVERS;
    let file = lock(path).with_context(|| format!("{} is missing", image.short_name))?;
    ensure!(
        file.metadata()?.len() == image.size_bytes,
        "This is not the file {}. Download it from {}",
        image.filename,
        image.download_url
    );
    verify(file, image)
}

fn candidate(path: &Path, file: &File) -> Result<Detected> {
    if let Some(id) = InstallerId::candidate(file.metadata()?.len()) {
        return Ok(Detected::catalog(id));
    }
    // A partial download of a known image must not pass as another image.
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    if let Some(image) = INSTALLERS
        .iter()
        .find(|i| i.filename.eq_ignore_ascii_case(&name))
    {
        bail!(
            "{} is incomplete or modified. Download it again from the publisher.",
            image.filename
        );
    }
    if let Some(media) = windows::detect(file)? {
        let (has_bios, has_efi) = iso::el_torito_platforms(file)?;
        let uefi = media.supports_uefi && has_efi;
        let bios = has_bios;
        ensure!(
            uefi || bios,
            "This Windows ISO has no boot image for UEFI or legacy BIOS."
        );
        return Ok(Detected {
            image: Candidate::Custom(media.name.into()),
            direct: false,
            uefi,
            bios,
            ide: false,
            bsd: false,
            default_memory_mib: None,
            windows: Some(media),
        });
    }
    let iso = Iso::open(file).context("This file is not an installation ISO")?;
    iso.check_complete()?;
    let uefi = iso.has_efi_boot().unwrap_or_else(|error| {
        tracing::warn!(%error, "ignoring the UEFI boot metadata of an ISO");
        false
    });
    let bios = iso.has_bios_boot().unwrap_or_else(|error| {
        tracing::warn!(%error, "ignoring the boot catalog of an ISO");
        false
    });
    let direct = match bootcfg::media(&iso) {
        Ok(entry) => entry.is_some(),
        Err(error) if uefi || bios => {
            tracing::warn!(%error, "ignoring the boot menu of an ISO");
            false
        }
        Err(error) => return Err(error),
    };
    ensure!(
        direct || uefi || bios,
        "BlueVM found no Linux kernel and initrd in this ISO's boot menu, and no boot loader for UEFI or legacy BIOS, so it cannot start it."
    );
    let ide =
        bios && iso.require("freeldr.ini").is_ok() && iso.require("i386/txtsetup.sif").is_ok();
    let bsd = !direct && !ide && is_bsd(&iso);
    // GhostBSD's LiveCD init script requires >= 4 GiB usable `hw.realmem` to
    // unpack its ZFS system image into a swap-backed memdisk.
    let default_memory_mib = (bsd
        && iso.is_file("data/system.img").unwrap_or(false)
        && iso.is_file("data/ramdisk.ufs.gz").unwrap_or(false))
    .then_some(6144);
    let label = match iso.label() {
        "" => path.file_stem().unwrap_or_default().to_string_lossy(),
        label => label.into(),
    };
    Ok(Detected {
        image: Candidate::Custom(label.into_owned()),
        direct,
        uefi,
        bios,
        ide,
        bsd,
        default_memory_mib,
        windows: None,
    })
}

fn is_bsd(iso: &Iso<'_>) -> bool {
    let has = |p: &str| iso.is_file(p).unwrap_or(false);
    // FreeBSD / GhostBSD / DragonFly BSD
    if (has("boot/defaults/loader.conf") || has("boot/loader.conf") || has("boot/kernel/kernel"))
        && (has("boot/loader.efi") || has("boot/cdboot") || has("boot/loader"))
    {
        return true;
    }
    // OpenBSD (`bsd.rd` at root or `<ver>/amd64/bsd.rd`)
    if has("bsd.rd")
        || iso
            .dirs("/")
            .unwrap_or_default()
            .into_iter()
            .any(|d| has(&format!("{d}/amd64/bsd.rd")))
    {
        return true;
    }
    // NetBSD
    has("netbsd") && (has("boot.cfg") || has("boot"))
}

#[derive(Debug)]
pub(crate) struct Identified {
    pub installer_id: InstallerId,
    pub custom_iso: Option<CustomIso>,
    pub windows: bool,
    pub bsd: bool,
    pub default_memory_mib: u32,
}

/// Look at an image without hashing it.
pub fn detect_iso(path: &Path) -> Result<Detected> {
    candidate(path, &lock(path)?)
}

/// Identify and hash an image for a new VM. A file that looks like a catalog
/// image must match its checksum, even if unverified images are allowed.
pub(crate) fn identify_iso(
    path: &Path,
    allow_unverified: bool,
    firmware: Firmware,
) -> Result<Identified> {
    let mut file = lock(path)?;
    let detected = candidate(path, &file)?;
    let windows = detected.windows.is_some();
    let bsd = detected.bsd;
    let default_memory_mib = detected.default_memory_mib();
    if !detected.supports(firmware) {
        let reason = detected.unsupported_reason(firmware);
        let hint = match (firmware, detected.firmware()) {
            (Firmware::Direct, Firmware::Uefi) if !windows => " Use --firmware uefi for it.",
            (Firmware::Direct, Firmware::Bios) if !windows => " Use --firmware bios for it.",
            (Firmware::Uefi, Firmware::Bios) if !windows => " Use --firmware bios for it.",
            (Firmware::Bios, Firmware::Uefi) if !windows => " Use --firmware uefi for it.",
            _ => "",
        };
        bail!("{reason}{hint}");
    }
    match detected.image {
        Candidate::Catalog(id) => {
            verify(file, id.image().unwrap())?;
            Ok(Identified {
                installer_id: id,
                custom_iso: None,
                windows: false,
                bsd: false,
                default_memory_mib,
            })
        }
        Candidate::Custom(label) => {
            ensure!(
                allow_unverified,
                "{label} is not a verified BlueVM image. Choose an image from bluevm images, or pass --allow-unverified to use it anyway."
            );
            let custom = CustomIso {
                label,
                size_bytes: file.metadata()?.len(),
                sha256: digest(&mut file)?,
            };
            Ok(Identified {
                installer_id: InstallerId::Other,
                custom_iso: Some(custom),
                windows,
                bsd,
                default_memory_mib,
            })
        }
    }
}

/// Open the image a VM was created with. A moved or renamed copy also works.
pub fn open_iso(path: &Path, id: InstallerId, custom: Option<&CustomIso>) -> Result<File> {
    let mut file = lock(path)?;
    let size = file.metadata()?.len();
    match (id.image(), custom) {
        (Some(image), _) => {
            ensure!(
                size == image.size_bytes,
                "This VM requires {}. The selected file is a different image.",
                image.filename
            );
            verify(file, image)
        }
        (None, Some(custom)) => {
            ensure!(
                size == custom.size_bytes && digest(&mut file)? == custom.sha256,
                "This is not the {} image the VM was created with. Restore the original ISO or create a new VM.",
                custom.label
            );
            Ok(file)
        }
        (None, None) => bail!("missing installation image details"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_is_unambiguous() {
        for i in &INSTALLERS {
            assert_eq!(InstallerId::candidate(i.size_bytes), Some(i.installer_id));
            assert!(i.download_url.ends_with(i.filename));
            assert!(detect_iso(Path::new(i.filename)).is_err());
            assert_eq!(i.sha256.len(), 64);
            assert!(i.sha256.bytes().all(|b| b.is_ascii_hexdigit()));
            assert_eq!(
                serde_json::to_value(i.installer_id).unwrap(),
                i.filename.trim_end_matches(".iso")
            );
        }
        assert_eq!(InstallerId::candidate(0), None);
        assert_eq!(InstallerId::Debian.default_memory_mib(), 4096);
        assert_eq!(InstallerId::Ubuntu.default_memory_mib(), 6144);
        assert_eq!(InstallerId::Fedora.default_memory_mib(), 4096);
        assert_eq!(InstallerId::Other.default_memory_mib(), 4096);
        assert!(InstallerId::Other.image().is_none());
        assert_eq!(serde_json::to_value(InstallerId::Other).unwrap(), "other");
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
        for allow in [false, true] {
            let error = identify_iso(&path, allow, Firmware::Direct).unwrap_err();
            let error = error.to_string();
            assert!(error.contains("incomplete"), "{error}");
        }
        let mut image = INSTALLERS.into_iter().next().unwrap();
        image.sha256 = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        let mut f = verify(File::open(&path)?, &image)?;
        assert_eq!(f.stream_position()?, 0);
        drop(f);
        std::fs::write(&path, b"abd")?;
        assert!(verify(File::open(path)?, &image).is_err());
        Ok(())
    }

    const MENU: &[u8] =
        b"menuentry 'Live' {\n linux /live/vmlinuz root=live:X quiet\n initrd /live/initrd\n}";

    fn save(path: &Path, files: &[(&str, &[u8])], uefi: bool) -> Result<()> {
        save_with(path, files, uefi, false)
    }

    fn save_with(path: &Path, files: &[(&str, &[u8])], uefi: bool, bios: bool) -> Result<()> {
        let mut image = crate::iso::tests::image("Example 1.0", files)?;
        if uefi {
            crate::iso::tests::partition(&image, 0xef, None)?;
        }
        if bios {
            crate::iso::tests::el_torito(&image, 0x00, true, &[])?;
        }
        image.rewind()?;
        std::io::copy(&mut image, &mut File::create(path)?)?;
        Ok(())
    }

    #[test]
    fn unverified_images_need_consent_and_stay_pinned() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("example.iso");
        let files = [
            ("/boot/grub/grub.cfg", MENU),
            ("/live/vmlinuz", b"kernel"),
            ("/live/initrd", b"initrd"),
        ];
        save(&path, &files, false)?;
        let mut expected = Detected {
            image: Candidate::Custom("Example 1.0".into()),
            direct: true,
            uefi: false,
            bios: false,
            ide: false,
            bsd: false,
            default_memory_mib: None,
            windows: None,
        };
        assert_eq!(detect_iso(&path)?, expected);
        let error = identify_iso(&path, true, Firmware::Uefi).unwrap_err();
        assert_eq!(error.to_string(), NEEDS_DIRECT);
        save(&path, &files, true)?;
        expected.uefi = true;
        assert_eq!(detect_iso(&path)?, expected);
        assert_eq!(expected.firmware(), Firmware::Direct);
        identify_iso(&path, true, Firmware::Uefi)?;
        let error = identify_iso(&path, false, Firmware::Direct).unwrap_err();
        let error = error.to_string();
        assert!(error.contains("--allow-unverified"), "{error}");
        let identified = identify_iso(&path, true, Firmware::Direct)?;
        let (id, custom) = (identified.installer_id, identified.custom_iso.unwrap());
        assert_eq!((id, custom.sha256.len()), (InstallerId::Other, 64));
        assert_eq!(custom.size_bytes, std::fs::metadata(&path)?.len());

        let moved = dir.path().join("moved.iso");
        std::fs::copy(&path, &moved)?;
        open_iso(&moved, id, Some(&custom))?;
        assert!(open_iso(&moved, InstallerId::Fedora, None).is_err());
        assert!(open_iso(&moved, id, None).is_err());
        // The same size with one changed byte is a different image.
        let mut bytes = std::fs::read(&moved)?;
        *bytes.last_mut().unwrap() ^= 1;
        std::fs::write(&moved, &bytes)?;
        assert!(open_iso(&moved, id, Some(&custom)).is_err());

        // Partial, unbootable and unrelated files are refused with consent too.
        bytes.truncate(bytes.len() - 2048);
        std::fs::write(&moved, &bytes)?;
        for firmware in Firmware::ALL {
            assert!(identify_iso(&moved, true, firmware).is_err());
        }
        save(&moved, &files[..2], false)?;
        for firmware in Firmware::ALL {
            let error = identify_iso(&moved, true, firmware)
                .unwrap_err()
                .to_string();
            assert!(error.contains("boot menu, and no boot loader"), "{error}");
        }
        save(&moved, &files[..2], true)?;
        assert_eq!(detect_iso(&moved)?.firmware(), Firmware::Uefi);
        identify_iso(&moved, true, Firmware::Uefi)?;
        let error = identify_iso(&moved, true, Firmware::Direct).unwrap_err();
        assert!(error.to_string().contains("--firmware uefi"), "{error}");
        let error = identify_iso(&moved, true, Firmware::Bios).unwrap_err();
        assert!(error.to_string().contains("--firmware uefi"), "{error}");

        // BIOS-only ISO defaults to BIOS and rejects Direct/UEFI.
        save_with(&moved, &files[..2], false, true)?;
        let found = detect_iso(&moved)?;
        assert_eq!(found.firmware(), Firmware::Bios);
        assert!(found.bios && !found.uefi && !found.direct);
        identify_iso(&moved, true, Firmware::Bios)?;
        let error = identify_iso(&moved, true, Firmware::Direct).unwrap_err();
        assert!(error.to_string().contains("--firmware bios"), "{error}");
        let error = identify_iso(&moved, true, Firmware::Uefi).unwrap_err();
        assert!(error.to_string().contains("--firmware bios"), "{error}");

        // Windows 11 supports UEFI and BIOS (defaults to UEFI).
        std::fs::write(&moved, windows::tests::image(9, 26100, "Client"))?;
        let found = detect_iso(&moved)?;
        assert_eq!(found.firmware(), Firmware::Uefi);
        assert!(found.windows.is_some() && !found.supports(Firmware::Direct));
        assert!(found.supports(Firmware::Bios));
        let identified = identify_iso(&moved, true, Firmware::Uefi)?;
        assert_eq!(
            (identified.installer_id, identified.windows),
            (InstallerId::Other, true)
        );
        assert_eq!(identified.custom_iso.unwrap().label, "Windows 11");
        let error = identify_iso(&moved, true, Firmware::Direct).unwrap_err();
        assert_eq!(error.to_string(), windows::NEEDS_FIRMWARE);

        // Windows 7 supports BIOS only.
        std::fs::write(&moved, windows::tests::image(9, 7601, "Client"))?;
        let found = detect_iso(&moved)?;
        assert_eq!(found.firmware(), Firmware::Bios);
        assert!(found.bios && !found.uefi && !found.direct);
        identify_iso(&moved, true, Firmware::Bios)?;
        let error = identify_iso(&moved, true, Firmware::Uefi).unwrap_err();
        assert_eq!(error.to_string(), windows::WIN7_NEEDS_BIOS);
        assert!(open_drivers(&moved).is_err());

        std::fs::write(&moved, b"text")?;
        for firmware in Firmware::ALL {
            assert!(identify_iso(&moved, true, firmware).is_err());
        }
        Ok(())
    }

    #[test]
    fn detects_bsd_isos() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("bsd.iso");

        // FreeBSD / GhostBSD LiveCD with El Torito UEFI + BIOS.
        let mut image = crate::iso::tests::image(
            "GHOSTBSD",
            &[
                ("/boot/loader.conf", b"mfsroot_load=\"YES\""),
                ("/boot/loader.efi", b"efi"),
                ("/data/system.img", b"img"),
                ("/data/ramdisk.ufs.gz", b"rd"),
            ],
        )?;
        crate::iso::tests::el_torito(&image, 0x00, true, &[(0xef, true)])?;
        image.rewind()?;
        std::io::copy(&mut image, &mut File::create(&path)?)?;
        let d = detect_iso(&path)?;
        assert!(d.bsd && d.uefi && d.bios && !d.direct && !d.ide);
        assert_eq!(d.firmware(), Firmware::Uefi);
        assert_eq!(d.display(), crate::DisplayMode::Framebuffer);
        assert_eq!(d.default_memory_mib(), 6144);

        // OpenBSD (`<ver>/amd64/bsd.rd`, BIOS-only El Torito).
        save_with(&path, &[("/7.6/amd64/bsd.rd", b"bsd")], false, true)?;
        let d = detect_iso(&path)?;
        assert!(d.bsd && d.bios && !d.uefi && !d.direct);
        assert_eq!(d.firmware(), Firmware::Bios);
        assert_eq!(d.display(), crate::DisplayMode::Framebuffer);
        assert_eq!(d.default_memory_mib(), 4096);

        // NetBSD (El Torito UEFI-only).
        let mut image =
            crate::iso::tests::image("NETBSD_10", &[("/netbsd", b"nb"), ("/boot.cfg", b"cfg")])?;
        crate::iso::tests::el_torito(&image, 0xef, true, &[])?;
        image.rewind()?;
        std::io::copy(&mut image, &mut File::create(&path)?)?;
        let d = detect_iso(&path)?;
        assert!(d.bsd && d.uefi && !d.bios && !d.direct);
        assert_eq!(d.firmware(), Firmware::Uefi);
        assert_eq!(d.display(), crate::DisplayMode::Framebuffer);
        assert_eq!(d.default_memory_mib(), 4096);
        Ok(())
    }
}
