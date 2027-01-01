//! UEFI (OVMF) and legacy BIOS (SeaBIOS) firmware, and what they learn about
//! the machine. See `scripts/build-firmware.sh` and `scripts/build-bios.sh`.
use crate::{
    boot::{base64, xfce_defaults},
    flash::{self, Flash},
    fwcfg::FwCfg,
    machine::{BIOS_ROM_SIZE, Machine, Ram},
    pci::restore,
    tables,
    tpm::{SavedTpm, Tpm},
};
use anyhow::{Context, Result, bail};
use bluevm_core::{GUEST_SHARE_ROOT, SHARE_TAG};
use serde::{Deserialize, Serialize};
use std::{fs, io::Write, path::Path};

const CODE: &[u8; flash::SIZE - flash::VARS] = include_bytes!("../firmware/code.fd");
/// The variables of a new VM.
const VARS: &[u8; flash::VARS] = include_bytes!("../firmware/vars.fd");
const BIOS_CODE: &[u8; BIOS_ROM_SIZE] = include_bytes!("../firmware/bios.bin");
const VGABIOS: &[u8] = include_bytes!("../firmware/vgabios.bin");
/// How long the firmware waits for the key that opens its menu.
const MENU_WAIT_MS: u16 = 2000;

pub struct Firmware {
    pub config: FwCfg,
    pub flash: Option<Flash>,
    pub tpm: Option<Tpm>,
}

#[derive(Serialize, Deserialize)]
pub struct SavedFirmware {
    config: FwCfg,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    flash: Option<flash::Command>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tpm: Option<SavedTpm>,
}

impl Firmware {
    /// Prepare the machine to start UEFI with these variables and this TPM. The
    /// guest finds `strings` in its SMBIOS tables.
    pub fn start(
        m: &Machine,
        vars: &Path,
        tpm: Option<&Path>,
        windows: Option<[u8; 16]>,
        disc_first: bool,
        strings: &[String],
    ) -> Result<Self> {
        let flash = Flash::load(&m.ram, CODE, vars)?;
        m.enter_firmware()?;
        Ok(Self {
            config: config(m, windows, tpm.is_some(), disc_first, Mode::Uefi, strings),
            flash: Some(flash),
            tpm: tpm.map(Tpm::start).transpose()?,
        })
    }

    /// Prepare the machine to start legacy BIOS (SeaBIOS + SeaVGABIOS).
    pub fn start_bios(
        m: &Machine,
        windows: Option<[u8; 16]>,
        ide: bool,
        has_gpu: bool,
        disc_first: bool,
        strings: &[String],
    ) -> Result<Self> {
        m.ram.put_bios_rom(BIOS_CODE)?;
        m.enter_firmware()?;
        Ok(Self {
            config: config(
                m,
                windows,
                false,
                disc_first,
                Mode::Bios { ide, has_gpu },
                strings,
            ),
            flash: None,
            tpm: None,
        })
    }

    /// For a UEFI machine whose memory was restored. `restore` does the rest.
    pub fn resume(ram: &Ram, vars: &Path, tpm: Option<&Path>) -> Result<Self> {
        Ok(Self {
            config: FwCfg::default(),
            flash: Some(Flash::resume(ram, vars)?),
            tpm: tpm.map(Tpm::start).transpose()?,
        })
    }

    /// For a BIOS machine whose memory was restored. `restore` does the rest.
    pub fn resume_bios() -> Self {
        Self {
            config: FwCfg::default(),
            flash: None,
            tpm: None,
        }
    }

    /// Bring everything to the drive. The guest must not run.
    pub fn sync(&mut self, ram: &Ram) -> Result<()> {
        if let Some(tpm) = &mut self.tpm {
            tpm.quiesce();
        }
        match &mut self.flash {
            Some(flash) => flash.sync(ram),
            None => Ok(()),
        }
    }

    /// Use these copies of the files from now on.
    pub fn move_to(&mut self, vars: &Path, tpm: Option<&Path>) -> Result<()> {
        if let Some(flash) = &mut self.flash {
            flash.move_to(vars)?;
        }
        match (&mut self.tpm, tpm) {
            (Some(tpm), Some(path)) => tpm.move_to(path),
            (None, None) => Ok(()),
            _ => bail!("the TPM was turned on or off while the VM was running"),
        }
    }

    pub fn save(&self) -> SavedFirmware {
        SavedFirmware {
            config: self.config.clone(),
            flash: self.flash.as_ref().map(Flash::save),
            tpm: self.tpm.as_ref().map(Tpm::save),
        }
    }

    pub fn restore(&mut self, saved: SavedFirmware) -> Result<()> {
        self.config = saved.config;
        if let (Some(flash), Some(command)) = (&mut self.flash, saved.flash) {
            flash.restore(command);
        }
        restore(&mut self.tpm, saved.tpm, Tpm::restore)
    }
}

/// Make sure that this file has usable variables. Returns whether the old ones
/// were lost.
pub fn prepare(vars: &Path) -> Result<bool> {
    let old = match fs::read(vars) {
        Ok(old) => Some(old),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e).context("read the UEFI variables"),
    };
    // The signature of a firmware volume. An interrupted write lacks it.
    if old.is_some_and(|old| old.len() == VARS.len() && old[40..44] == *b"_FVH") {
        return Ok(false);
    }
    let write = || {
        let mut file = fs::File::create(vars)?;
        file.write_all(VARS)?;
        file.sync_all()
    };
    write().context("create the UEFI variables")?;
    Ok(true)
}

fn patch_pci_rom(rom: &[u8], vendor: u16, device: u16) -> Vec<u8> {
    let mut out = rom.to_vec();
    assert!(out.len() >= 0x20 && out[0] == 0x55 && out[1] == 0xaa);
    let pcir = usize::from(u16::from_le_bytes([out[0x18], out[0x19]]));
    assert!(pcir + 8 <= out.len() && &out[pcir..pcir + 4] == b"PCIR");
    out[pcir + 4..pcir + 6].copy_from_slice(&vendor.to_le_bytes());
    out[pcir + 6..pcir + 8].copy_from_slice(&device.to_le_bytes());
    let last = out.len() - 1;
    out[last] = 0;
    let sum = out.iter().fold(0u8, |acc, &b| acc.wrapping_add(b));
    out[last] = sum.wrapping_neg();
    out
}

enum Mode {
    Uefi,
    Bios { ide: bool, has_gpu: bool },
}

fn config(
    m: &Machine,
    windows: Option<[u8; 16]>,
    tpm: bool,
    disc_first: bool,
    mode: Mode,
    strings: &[String],
) -> FwCfg {
    let (bios, ide, vga_rom_for_gpu) = match mode {
        Mode::Uefi => (false, false, None),
        Mode::Bios { ide, has_gpu } => (true, ide, Some(has_gpu)),
    };
    let low = m.ram.len.min(m.ram.low_limit);
    let mut e820 = Vec::new();
    for (address, len, kind) in [
        (0, low, 1u32),
        (crate::machine::HIGH_BASE, m.ram.len - low, 1),
        (0xfed8_0000, 0x1000, 2),
    ] {
        if len != 0 {
            e820.extend(address.to_le_bytes());
            e820.extend(len.to_le_bytes());
            e820.extend(kind.to_le_bytes());
        }
    }
    // The disk, the installation ISO, and the DVD drive of an installed guest.
    let mut order = match (windows, ide) {
        (Some(_), _) => vec![
            "/pci@i0cf8/pci8086,2922@1/drive@0/disk@0",
            "/pci@i0cf8/pci8086,2922@1/drive@1/disk@0",
        ],
        (None, true) => vec![
            "/pci@i0cf8/ide@1/drive@0/disk@0",
            "/pci@i0cf8/ide@1/drive@1/disk@0",
        ],
        (None, false) => vec![
            "/pci@i0cf8/scsi@1/disk@0,0",
            "/pci@i0cf8/scsi@2/disk@0,0",
            "/pci@i0cf8/scsi@2/channel@0/disk@0,0",
        ],
    };
    if disc_first {
        order.rotate_right(1);
    }
    let order = order.join("\n") + "\n\0";
    let mut files = vec![
        ("etc/e820", e820),
        ("etc/boot-menu-wait", MENU_WAIT_MS.to_le_bytes().to_vec()),
        ("bootorder", order.into_bytes()),
    ];
    if let Some(has_gpu) = vga_rom_for_gpu {
        let rom = if has_gpu {
            ("pci1af4,1050.rom", patch_pci_rom(VGABIOS, 0x1af4, 0x1050))
        } else {
            ("pci1234,1111.rom", VGABIOS.to_vec())
        };
        files.push(rom);
    }
    files.extend(tables::files(
        m.ram.len, m.cpus, windows, tpm, bios, strings,
    ));
    FwCfg::new(m.cpus, low, files)
}

/// A file for the guest's systemd, which looks for such strings in the SMBIOS
/// tables. Versions that do not know this name ignore it.
pub fn credential(name: &str, contents: &str) -> String {
    let contents = base64(contents.as_bytes());
    format!("io.systemd.credential.binary:{name}={contents}")
}

/// What kernel arguments do for VMs without firmware: mount the shared folders,
/// adapt Xfce to the DPI, and let the root file system grow.
pub fn credentials(dpi: u32, grow: bool) -> Vec<String> {
    let shares = format!("{SHARE_TAG} {GUEST_SHARE_ROOT} virtiofs defaults,nofail 0 0\n");
    let mut found = vec![credential("fstab.extra", &shares)];
    if dpi > 96 {
        found.push(credential("tmpfiles.extra", &xfce_defaults(dpi)));
    }
    if grow {
        found.push(credential(
            "systemd.unit-dropin.multi-user.target",
            "[Unit]\nWants=systemd-growfs-root.service\n",
        ));
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_and_damaged_variables_are_replaced() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("vars.fd");
        assert!(prepare(&path)?);
        assert_eq!(fs::read(&path)?, VARS);
        let mut changed = VARS.to_vec();
        changed[1000] ^= 1;
        fs::write(&path, &changed)?;
        assert!(!prepare(&path)?);
        assert_eq!(fs::read(&path)?, changed);
        for damaged in [vec![0; VARS.len()], VARS[..4096].to_vec(), Vec::new()] {
            fs::write(&path, damaged)?;
            assert!(prepare(&path)?);
            assert_eq!(fs::read(&path)?, VARS);
        }
        Ok(())
    }

    #[test]
    fn vgabios_rom_patches_pcir_and_checksum() {
        assert_eq!(&VGABIOS[..2], &[0x55, 0xaa]);
        let patched = patch_pci_rom(VGABIOS, 0x1af4, 0x1050);
        let pcir = usize::from(u16::from_le_bytes([patched[0x18], patched[0x19]]));
        assert_eq!(&patched[pcir..pcir + 4], b"PCIR");
        assert_eq!(&patched[pcir + 4..pcir + 8], &[0xf4, 0x1a, 0x50, 0x10]);
        assert_eq!(patched.iter().fold(0u8, |a, &b| a.wrapping_add(b)), 0);
    }

    #[test]
    fn systemd_gets_what_kernel_arguments_cannot_say() {
        let name = |text: &String| {
            let rest = text.strip_prefix("io.systemd.credential.binary:").unwrap();
            rest.split_once('=').unwrap().0.to_owned()
        };
        let names = |dpi, grow| credentials(dpi, grow).iter().map(name).collect::<Vec<_>>();
        assert_eq!(names(96, false), ["fstab.extra"]);
        assert_eq!(
            names(120, true),
            [
                "fstab.extra",
                "tmpfiles.extra",
                "systemd.unit-dropin.multi-user.target"
            ]
        );
    }
}
