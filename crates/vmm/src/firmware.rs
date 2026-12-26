//! UEFI firmware (OVMF) and what it learns about the machine. See
//! `scripts/build-firmware.sh` for its origin.
use crate::{
    boot::{base64, xfce_defaults},
    flash::{self, Flash},
    fwcfg::FwCfg,
    machine::{HIGH_BASE, LOW_LIMIT, Machine, Ram},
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
/// How long the firmware waits for the key that opens its menu.
const MENU_WAIT_MS: u16 = 2000;

pub struct Firmware {
    pub config: FwCfg,
    pub flash: Flash,
    pub tpm: Option<Tpm>,
}

#[derive(Serialize, Deserialize)]
pub struct SavedFirmware {
    config: FwCfg,
    flash: flash::Command,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tpm: Option<SavedTpm>,
}

impl Firmware {
    /// Prepare the machine to start with these variables and this TPM. The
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
            config: config(m, windows, tpm.is_some(), disc_first, strings),
            flash,
            tpm: tpm.map(Tpm::start).transpose()?,
        })
    }

    /// For a machine whose memory was restored. `restore` does the rest.
    pub fn resume(ram: &Ram, vars: &Path, tpm: Option<&Path>) -> Result<Self> {
        Ok(Self {
            config: FwCfg::default(),
            flash: Flash::resume(ram, vars)?,
            tpm: tpm.map(Tpm::start).transpose()?,
        })
    }

    /// Bring everything to the drive. The guest must not run.
    pub fn sync(&mut self, ram: &Ram) -> Result<()> {
        if let Some(tpm) = &mut self.tpm {
            tpm.quiesce();
        }
        self.flash.sync(ram)
    }

    /// Use these copies of the files from now on.
    pub fn move_to(&mut self, vars: &Path, tpm: Option<&Path>) -> Result<()> {
        self.flash.move_to(vars)?;
        match (&mut self.tpm, tpm) {
            (Some(tpm), Some(path)) => tpm.move_to(path),
            (None, None) => Ok(()),
            _ => bail!("the TPM was turned on or off while the VM was running"),
        }
    }

    pub fn save(&self) -> SavedFirmware {
        SavedFirmware {
            config: self.config.clone(),
            flash: self.flash.save(),
            tpm: self.tpm.as_ref().map(Tpm::save),
        }
    }

    pub fn restore(&mut self, saved: SavedFirmware) -> Result<()> {
        self.config = saved.config;
        self.flash.restore(saved.flash);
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

fn config(
    m: &Machine,
    windows: Option<[u8; 16]>,
    tpm: bool,
    disc_first: bool,
    strings: &[String],
) -> FwCfg {
    let low = m.ram.len.min(LOW_LIMIT);
    let mut e820 = Vec::new();
    for (address, len, kind) in [
        (0, low, 1u32),
        (HIGH_BASE, m.ram.len - low, 1),
        (0xfed8_0000, 0x1000, 2),
    ] {
        if len != 0 {
            e820.extend(address.to_le_bytes());
            e820.extend(len.to_le_bytes());
            e820.extend(kind.to_le_bytes());
        }
    }
    // The disk, the installation ISO, and the DVD drive of an installed guest.
    let mut order = match windows {
        Some(_) => vec![
            "/pci@i0cf8/pci8086,2922@1/drive@0/disk@0",
            "/pci@i0cf8/pci8086,2922@1/drive@1/disk@0",
        ],
        None => vec![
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
    files.extend(tables::files(m.ram.len, m.cpus, windows, tpm, strings));
    FwCfg::new(m.cpus, files)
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
