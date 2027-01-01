//! How a VM starts its system. UEFI firmware keeps variables, for example its
//! boot entries, and a TPM keeps keys. They belong to one state of the disk, so
//! every snapshot and clone has a copy of them.
use crate::{Lease, TpmFile, Uuid, Vm, disk, suspend, windows};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File},
    io::Write,
    path::{Path, PathBuf},
};

pub(crate) const VARS_TEMP: &str = "vars.tmp";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Firmware {
    /// BlueVM reads the kernel and starts it without any firmware.
    #[default]
    Direct,
    Uefi,
    /// Legacy PC BIOS (SeaBIOS).
    Bios,
}

const FIRMWARE_NOTE: &str = "The firmware of a VM cannot be changed later.";
const UEFI_WARNING: &str =
    "BlueVM 0.20 and older stop listing this library once it has a VM with UEFI firmware.";
const SECURITY_WARNING: &str =
    "BlueVM 0.22 and older stop listing this library once it has a VM with a TPM or Secure Boot.";
const BIOS_WARNING: &str = "BlueVM 0.28 and older show a note instead of a VM with BIOS firmware.";
pub const SECURITY_NEEDS_UEFI: &str = "A TPM and Secure Boot need UEFI firmware.";
pub const TPM_OFF_WARNING: &str = "Without its TPM, the VM loses the keys in it. A guest that unlocks its disk with them needs its recovery key or password at the next start.";

/// How a VM with UEFI firmware protects its guest.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Security {
    pub tpm: bool,
    /// The firmware only starts what Microsoft has signed.
    pub secure_boot: bool,
}

impl Security {
    /// Windows 11 asks for both. Not every Linux distribution has a signed boot
    /// loader.
    pub fn suggested(windows: bool) -> Self {
        Self {
            tpm: windows,
            secure_boot: windows,
        }
    }

    /// What Setup of Windows 11 asks for.
    pub fn is_complete(self) -> bool {
        self.tpm && self.secure_boot
    }

    /// What people should know before a VM gets this instead of `before`.
    pub fn notes(self, before: Self, windows: bool) -> Vec<&'static str> {
        let mut notes = Vec::new();
        if before.tpm && !self.tpm {
            notes.push(TPM_OFF_WARNING);
        }
        if windows && self.tpm && !before.tpm {
            notes.push(windows::ENCRYPTION_NOTE);
        }
        if before == Self::default() && self != before {
            notes.push(SECURITY_WARNING);
        }
        notes
    }
}

impl Firmware {
    pub const ALL: [Self; 3] = [Self::Direct, Self::Uefi, Self::Bios];

    /// What people should know before they create a VM with this.
    pub fn notes(self, security: Security, windows: Option<&windows::Media>) -> Vec<&'static str> {
        if self == Self::Direct {
            return Vec::new();
        }
        if self == Self::Bios {
            let mut notes = vec![FIRMWARE_NOTE];
            if let Some(media) = windows {
                notes.push(windows::LICENSE_NOTE);
                if media.win11 {
                    notes.push(windows::UNSUPPORTED_NOTE);
                }
            }
            notes.push(BIOS_WARNING);
            return notes;
        }
        let mut notes = match windows {
            Some(_) => vec![windows::LICENSE_NOTE],
            None => vec![FIRMWARE_NOTE],
        };
        if windows.is_some_and(|w| w.win11) && !security.is_complete() {
            notes.push(windows::UNSUPPORTED_NOTE);
        }
        notes.extend(security.notes(Security::default(), windows.is_some()));
        if security == Security::default() {
            notes.push(match windows {
                Some(_) => windows::VERSION_WARNING,
                None => UEFI_WARNING,
            });
        }
        notes
    }
}

impl std::fmt::Display for Firmware {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Direct => "Direct start",
            Self::Uefi => "UEFI",
            Self::Bios => "BIOS",
        })
    }
}

impl std::str::FromStr for Firmware {
    type Err = &'static str;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "direct" => Ok(Self::Direct),
            "uefi" => Ok(Self::Uefi),
            "bios" => Ok(Self::Bios),
            _ => Err("expected direct, uefi or bios"),
        }
    }
}

/// What a VM with UEFI firmware has besides its disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Uefi {
    /// Names the file with the variables.
    pub(crate) vars: Uuid,
    /// Names the file with the TPM, if there is one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) tpm: Option<Uuid>,
    /// Whether the firmware should have this on at the next start.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) secure_boot: bool,
}

impl Uefi {
    pub(crate) fn new(security: Security) -> Self {
        Self {
            vars: Uuid::new_v4(),
            tpm: security.tpm.then(Uuid::new_v4),
            secure_boot: security.secure_boot,
        }
    }

    /// The same with new names for its files.
    pub(crate) fn renamed(&self) -> Self {
        Self::new(self.security())
    }

    pub(crate) fn security(&self) -> Security {
        Security {
            tpm: self.tpm.is_some(),
            secure_boot: self.secure_boot,
        }
    }

    pub(crate) fn vars_file(&self) -> String {
        format!("vars-{}.fd", self.vars)
    }

    fn tpm_file(&self) -> Option<String> {
        self.tpm.map(|id| format!("tpm-{id}.bin"))
    }

    pub(crate) fn files(&self) -> impl Iterator<Item = String> + use<> {
        [self.vars_file()].into_iter().chain(self.tpm_file())
    }

    /// Create what the first start does not create by itself.
    pub(crate) fn create(&self, dir: &Path) -> Result<()> {
        self.tpm_file()
            .map_or(Ok(()), |tpm| TpmFile::create(&dir.join(tpm)))
    }

    /// Copy the files of `self` in one VM directory for `to` in another.
    pub(crate) fn copy(&self, from: &Path, to: &Self, dir: &Path) -> Result<()> {
        let copy = |source: String, target: String, what: &str| -> Result<()> {
            let (source, target) = (from.join(source), dir.join(target));
            disk::regular(&source).with_context(|| format!("the {what} of this VM is missing"))?;
            fs::copy(source, &target).with_context(|| format!("copy the {what}"))?;
            Ok(File::options().write(true).open(target)?.sync_all()?)
        };
        let vars = "file with the UEFI variables";
        copy(self.vars_file(), to.vars_file(), vars)?;
        if let (Some(source), Some(target)) = (self.tpm_file(), to.tpm_file()) {
            copy(source, target, "file with the TPM")?;
        }
        Ok(())
    }
}

impl Vm {
    pub fn firmware(&self) -> Firmware {
        match (self.uefi.is_some(), self.bios) {
            (true, _) => Firmware::Uefi,
            (false, true) => Firmware::Bios,
            (false, false) => Firmware::Direct,
        }
    }

    pub fn security(&self) -> Security {
        self.uefi.map(|uefi| uefi.security()).unwrap_or_default()
    }
}

impl Lease {
    /// The file with the UEFI variables, if the VM has any. The first start
    /// creates it.
    pub fn vars(&self) -> Option<PathBuf> {
        Some(self.dir.join(self.vm.uefi?.vars_file()))
    }

    /// Replace the UEFI variables of a VM that does not run.
    pub fn replace_vars(&self, contents: &[u8]) -> Result<()> {
        let vars = self.vars().context("the VM has no UEFI variables")?;
        let temp = self.dir.join(VARS_TEMP);
        suspend::remove(&temp)?;
        let mut file = File::create_new(&temp)?;
        file.write_all(contents)?;
        file.sync_all()?;
        drop(file);
        fs::rename(temp, vars).context("replace the UEFI variables")
    }

    /// The file with the TPM, if the VM has one.
    pub fn tpm(&self) -> Option<PathBuf> {
        Some(self.dir.join(self.vm.uefi?.tpm_file()?))
    }

    pub(crate) fn check_security(&self, security: Security) -> Result<()> {
        ensure!(
            self.vm.uefi.is_some() || security == Security::default(),
            SECURITY_NEEDS_UEFI
        );
        Ok(())
    }

    /// Change a VM that does not run. A new TPM is empty, and turning it off
    /// deletes its keys.
    pub fn set_security(&mut self, security: Security) -> Result<()> {
        if security == self.vm.security() {
            return Ok(());
        }
        self.check_security(security)?;
        let mut vm = self.vm.clone();
        let Some(uefi) = &mut vm.uefi else {
            return Ok(());
        };
        uefi.secure_boot = security.secure_boot;
        let mut new = None;
        if security.tpm != uefi.tpm.is_some() {
            uefi.tpm = security.tpm.then(Uuid::new_v4);
            uefi.create(&self.dir)?;
            new = uefi.tpm_file();
        }
        vm.version = vm.needed_version();
        let result = self.commit(vm);
        if let (Err(_), Some(new)) = (&result, new) {
            let _ = fs::remove_file(self.dir.join(new));
        }
        result
    }
}

/// Settle what a new VM gets if the user has not chosen it.
pub(crate) fn choose(
    firmware: Firmware,
    windows: bool,
    tpm: Option<bool>,
    secure_boot: Option<bool>,
) -> Result<Option<Uefi>> {
    if firmware != Firmware::Uefi {
        ensure!(
            tpm != Some(true) && secure_boot != Some(true),
            SECURITY_NEEDS_UEFI
        );
        return Ok(None);
    }
    let suggested = Security::suggested(windows);
    Ok(Some(Uefi::new(Security {
        tpm: tpm.unwrap_or(suggested.tpm),
        secure_boot: secure_boot.unwrap_or(suggested.secure_boot),
    })))
}
