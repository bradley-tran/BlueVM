//! Windows guests and their installation media. All fields of the media come
//! from an untrusted file.
use crate::{
    Installer, InstallerId,
    iso::{SECTOR, read, u32_at},
    udf::{Node, Udf},
};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{fs::File, path::PathBuf};

/// What a VM with Windows has besides other VMs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Windows {
    /// The ISO of `DRIVERS`.
    pub drivers: PathBuf,
    /// The guest's tools have answered, so it needs no more drivers.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ready: bool,
}

impl Windows {
    pub fn new(drivers: PathBuf) -> Self {
        Self {
            drivers,
            ready: false,
        }
    }
}

/// Drivers for the devices of BlueVM. Windows has none of its own for them.
/// The publisher has no checksum for this file, so it comes from BlueVM.
pub const DRIVERS: Installer = Installer {
    installer_id: InstallerId::Other,
    name: "Windows drivers (virtio-win 0.1.302)",
    short_name: "virtio-win 0.1.302",
    filename: "virtio-win-0.1.302.iso",
    size_bytes: 877_373_440,
    sha256: "303f7ae40dad495d6ae474fdc571df58958a4dbc5c37a522d80f9a203867949d",
    download_url: "https://fedorapeople.org/groups/virt/virtio-win/direct-downloads/archive-virtio/virtio-win-0.1.302-1/virtio-win-0.1.302.iso",
    default_memory_mib: DEFAULT_MEMORY_MIB,
};
pub const DOWNLOAD_PAGE: &str = "https://www.microsoft.com/software-download/windows11";

// Windows 11 needs at least 2 processors, 4 GiB and 64 GB.
pub const DEFAULT_CPUS: u32 = 4;
pub const DEFAULT_MEMORY_MIB: u32 = 6144;
pub const DEFAULT_DISK_GIB: u32 = 64;

pub(crate) const LICENSE_NOTE: &str = "You need your own Windows license.";
pub(crate) const UNSUPPORTED_NOTE: &str = "Without a TPM and Secure Boot, BlueVM skips Setup's check for them, and Microsoft does not support such installations.";
pub(crate) const ENCRYPTION_NOTE: &str = "Windows can encrypt its disk by itself, for example once someone signs in with a Microsoft account. Keep the recovery key (https://aka.ms/myrecoverykey).";
pub(crate) const VERSION_WARNING: &str =
    "BlueVM 0.21 and older stop listing this library once it has a VM with Windows.";
pub const IMAGE_WARNING: &str = "BlueVM cannot verify this image. Compare its SHA-256 with the one on Microsoft's download page before you install.";
pub const UNTESTED: &str = "BlueVM is only tested with Windows 11.";
pub const NEEDS_UEFI: &str = "Windows needs UEFI firmware.";
pub const NEEDS_FIRMWARE: &str = "Windows needs UEFI or BIOS firmware.";
pub const WIN7_NEEDS_BIOS: &str =
    "Windows 7 needs BIOS firmware. Pure UEFI without CSM is not supported.";
/// Windows has no driver of its own for the file system of shared folders.
pub const SHARES_NOTE: &str = "Shared folders are on a drive in the guest. Install WinFsp there once, from https://winfsp.dev.";
pub(crate) const NEEDS_DRIVERS: &str =
    "Windows needs the ISO with the drivers for BlueVM's devices.";

pub fn warning(cpus: u32, memory_mib: u32, disk_gib: u32) -> Option<&'static str> {
    (cpus < 2 || memory_mib < 4096 || disk_gib < DEFAULT_DISK_GIB)
        .then_some("Windows 11 needs at least 2 vCPUs, 4096 MiB RAM and a 64 GiB disk. Setup can refuse smaller VMs.")
}

/// Largest description of the editions. Real ones have some 20 KiB.
const MAX_XML: u64 = 4 << 20;

/// What an image installs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Media {
    /// Such as `Windows 11` or `Windows 7`.
    pub name: &'static str,
    /// BlueVM is tested with Windows 11 only.
    pub tested: bool,
    /// Windows 7 x64 requires legacy BIOS (pure OVMF lacks CSM).
    pub supports_uefi: bool,
    /// Whether Windows 11 TPM, Secure Boot and hardware minimums apply.
    pub win11: bool,
}

/// Bytes of an image that BlueVM shows differently to the guest.
pub type Patch = (u64, Vec<u8>);

/// Recognize Windows Setup. `None` means that it is something else.
pub fn detect(file: &File) -> Result<Option<Media>> {
    let Some(udf) = Udf::open(file)? else {
        return Ok(None);
    };
    if udf.find("sources/boot.wim")?.is_none() {
        return Ok(None);
    }
    let mut install = None;
    for name in [
        "sources/install.wim",
        "sources/install.esd",
        "sources/install.swm",
    ] {
        install = install.or(udf.find(name)?);
    }
    let install = install.context("This Windows ISO has no sources\\install.wim or install.esd")?;
    let xml = editions(&udf, &install)?;
    // Values of PROCESSOR_ARCHITECTURE. All editions have the same.
    match tag(&xml, "ARCH") {
        Some("9") => (),
        Some("12") => bail!("This is Windows for ARM processors. BlueVM needs the x64 version."),
        _ => bail!("BlueVM needs the x64 version of Windows."),
    }
    let build = tag(&xml, "BUILD").and_then(|b| b.parse().ok()).unwrap_or(0);
    let server = tag(&xml, "INSTALLATIONTYPE").is_some_and(|t| t.starts_with("Server"));
    let (name, tested, supports_uefi, win11) = match build {
        _ if server && build >= 7600 => ("Windows Server", false, build >= 9200, false),
        22000.. => ("Windows 11", true, true, true),
        10240.. => ("Windows 10", false, true, false),
        9600.. => ("Windows 8.1", false, true, false),
        9200.. => ("Windows 8", false, true, false),
        7600.. => ("Windows 7", false, false, false),
        _ => bail!("BlueVM supports Windows 7 and newer (x64)."),
    };
    Ok(Some(Media {
        name,
        tested,
        supports_uefi,
        win11,
    }))
}

/// The XML text in a WIM file.
fn editions(udf: &Udf<'_>, wim: &Node) -> Result<String> {
    let header = udf.read(wim, 0, 208)?;
    ensure!(
        &header[..8] == b"MSWIM\0\0\0",
        "invalid WIM file on the ISO"
    );
    let word = |at| u64::from(u32_at(&header, at)) | u64::from(u32_at(&header, at + 4)) << 32;
    // The top byte of the size contains flags.
    let (len, at) = (word(72) & ((1 << 56) - 1), word(80));
    ensure!(len <= MAX_XML, "invalid WIM file on the ISO");
    let data = udf.read(wim, at, len as usize)?;
    let units = data.as_chunks::<2>().0.iter();
    Ok(String::from_utf16_lossy(
        &units.map(|&c| u16::from_le_bytes(c)).collect::<Vec<_>>(),
    ))
}

/// Text of the first element with this name.
fn tag<'a>(xml: &'a str, name: &str) -> Option<&'a str> {
    let (_, rest) = xml.split_once(&format!("<{name}>"))?;
    Some(rest.split_once('<')?.0.trim())
}

/// Make the firmware start the boot image that does not wait for a key press.
/// Microsoft puts it on each ISO next to the usual one.
pub fn boot_without_prompt(file: &File) -> Result<Vec<Patch>> {
    const IMAGE: &str = "efi/microsoft/boot/efisys_noprompt.bin";
    let udf = Udf::open(file)?.context("the ISO has no UDF file system")?;
    let image = udf
        .find(IMAGE)?
        .with_context(|| format!("missing {IMAGE}"))?;
    let position = image.position().context("the boot image is in pieces")?;
    ensure!(position % SECTOR == 0, "the boot image is not aligned");
    let record = read(file, 17 * SECTOR, SECTOR as usize)?;
    ensure!(
        record.starts_with(b"\0CD001\x01EL TORITO SPECIFICATION"),
        "the ISO has no boot catalog"
    );
    let catalog = u64::from(u32_at(&record, 0x47)) * SECTOR;
    let data = read(file, catalog, SECTOR as usize)?;
    // The first two entries are the check sum and the image for a BIOS. Then
    // each section has a header with its platform.
    let entries = data.as_chunks::<32>().0;
    let section = entries[2..]
        .windows(2)
        .position(|e| matches!(e[0][0], 0x90 | 0x91) && e[0][1] == 0xef && e[1][0] == 0x88)
        .context("the ISO has no boot image for UEFI")?;
    let mut entry = entries[section + 3];
    entry[8..12].copy_from_slice(&((position / SECTOR) as u32).to_le_bytes());
    Ok(vec![(catalog + (section as u64 + 3) * 32, entry.to_vec())])
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::udf::tests as udf;

    /// A small image with the parts that BlueVM looks at.
    pub(crate) fn image(arch: u32, build: u32, kind: &str) -> Vec<u8> {
        let xml = format!(
            "\u{feff}<WIM><IMAGE INDEX=\"1\"><WINDOWS><ARCH>{arch}</ARCH>\
             <INSTALLATIONTYPE>{kind}</INSTALLATIONTYPE><VERSION><MAJOR>10</MAJOR>\
             <BUILD>{build}</BUILD></VERSION></WINDOWS></IMAGE></WIM>"
        );
        let xml: Vec<u8> = xml.encode_utf16().flat_map(u16::to_le_bytes).collect();
        let mut wim = vec![0; 3000];
        wim[..8].copy_from_slice(b"MSWIM\0\0\0");
        wim[72..80].copy_from_slice(&(xml.len() as u64 | 2 << 56).to_le_bytes());
        wim[80..88].copy_from_slice(&3000u64.to_le_bytes());
        wim.extend(xml);
        let boot: Vec<u8> = (0..3000u32).map(|v| v as u8).collect();
        let mut image = udf::image(&[
            ("sources/boot.wim", b"wim"),
            ("sources/install.wim", &wim),
            ("efi/microsoft/boot/efisys_noprompt.bin", &boot),
        ]);
        let sector = |n: usize| n * SECTOR as usize;
        image[sector(17)..][..30].copy_from_slice(b"\0CD001\x01EL TORITO SPECIFICATION");
        image[sector(17) + 0x47] = 22;
        let mut entry0 = [0u8; 32];
        entry0[0] = 1;
        entry0[30..32].copy_from_slice(&[0x55, 0xaa]);
        let sum = entry0
            .as_chunks::<2>()
            .0
            .iter()
            .fold(0u16, |s, &b| s.wrapping_add(u16::from_le_bytes(b)));
        entry0[28..30].copy_from_slice(&sum.wrapping_neg().to_le_bytes());
        image[sector(22)..][..32].copy_from_slice(&entry0);
        for (i, entry) in [[0x88, 0, 0, 0], [0x91, 0xef, 1, 0], [0x88, 0, 0, 0]]
            .iter()
            .enumerate()
        {
            image[sector(22) + (i + 1) * 32..][..4].copy_from_slice(entry);
        }
        image[sector(22) + 3 * 32 + 6] = 1;
        image[sector(22) + 3 * 32 + 8] = 99;
        image
    }

    #[test]
    fn tell_versions_apart() -> Result<()> {
        let look = |arch, build, kind| detect(&udf::file(&image(arch, build, kind))?);
        for (build, kind, name, tested, supports_uefi, win11) in [
            (26100, "Client", "Windows 11", true, true, true),
            (22000, "Client", "Windows 11", true, true, true),
            (19045, "Client", "Windows 10", false, true, false),
            (9600, "Client", "Windows 8.1", false, true, false),
            (9200, "Client", "Windows 8", false, true, false),
            (7601, "Client", "Windows 7", false, false, false),
            (26100, "Server Core", "Windows Server", false, true, false),
            (7601, "Server Core", "Windows Server", false, false, false),
        ] {
            let media = look(9, build, kind)?;
            assert_eq!(
                media,
                Some(Media {
                    name,
                    tested,
                    supports_uefi,
                    win11,
                }),
                "{build} {kind}"
            );
        }
        let arm = look(12, 26100, "Client").unwrap_err().to_string();
        assert!(arm.contains("ARM"), "{arm}");
        assert!(look(0, 19045, "Client").is_err());
        assert!(look(9, 6002, "Client").is_err());
        let other = udf::image(&[("casper/vmlinuz", b"kernel")]);
        assert_eq!(detect(&udf::file(&other)?)?, None);
        Ok(())
    }

    #[test]
    fn the_guest_sees_the_boot_image_without_a_prompt() -> Result<()> {
        let mut image = image(9, 26100, "Client");
        let file = udf::file(&image)?;
        for (at, bytes) in boot_without_prompt(&file)? {
            image[at as usize..][..bytes.len()].copy_from_slice(&bytes);
        }
        let entry = &image[22 * SECTOR as usize + 3 * 32..][..32];
        assert_eq!((entry[0], entry[6]), (0x88, 1));
        let start = (u32_at(entry, 8) as u64 * SECTOR) as usize;
        assert!((0..3000).all(|i| image[start + i] == i as u8));

        image[17 * SECTOR as usize] = 1;
        assert!(boot_without_prompt(&udf::file(&image)?).is_err());
        Ok(())
    }

    /// Set BLUEVM_TEST_WINDOWS_ISO to a real image.
    #[test]
    #[ignore = "needs a Windows ISO"]
    fn real_image() -> Result<()> {
        let file = File::open(std::env::var("BLUEVM_TEST_WINDOWS_ISO")?)?;
        println!("{:?}", detect(&file)?.context("not recognized")?);
        println!("{:x?}", boot_without_prompt(&file)?);
        Ok(())
    }
}
