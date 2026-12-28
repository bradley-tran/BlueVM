//! How a VM starts its system. UEFI firmware keeps variables, for example its
//! boot entries. They belong to one state of the disk, so every snapshot and
//! clone has a copy of them.
use crate::{Lease, Uuid, Vm, disk};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File},
    path::{Path, PathBuf},
};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Firmware {
    /// BlueVM reads the kernel and starts it without any firmware.
    #[default]
    Direct,
    Uefi,
}

pub const UEFI_WARNING: &str = "BlueVM 0.20 and older stop listing this library once it has a VM with UEFI firmware. The firmware of a VM cannot be changed later.";

impl Firmware {
    pub const ALL: [Self; 2] = [Self::Direct, Self::Uefi];
}

impl std::fmt::Display for Firmware {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Direct => "Direct start",
            Self::Uefi => "UEFI",
        })
    }
}

impl std::str::FromStr for Firmware {
    type Err = &'static str;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "direct" => Ok(Self::Direct),
            "uefi" => Ok(Self::Uefi),
            _ => Err("expected direct or uefi"),
        }
    }
}

/// What a VM with UEFI firmware has besides its disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Uefi {
    /// Names the file with the variables.
    pub(crate) vars: Uuid,
}

impl Uefi {
    pub(crate) fn new() -> Self {
        Self {
            vars: Uuid::new_v4(),
        }
    }

    pub(crate) fn file(&self) -> String {
        format!("vars-{}.fd", self.vars)
    }

    /// Copy the variables of `self` in one VM directory for `to` in another.
    pub(crate) fn copy(&self, from: &Path, to: &Self, dir: &Path) -> Result<()> {
        let (source, target) = (from.join(self.file()), dir.join(to.file()));
        disk::regular(&source).context("the UEFI variables of this VM are missing")?;
        fs::copy(source, &target).context("copy the UEFI variables")?;
        Ok(File::options().write(true).open(target)?.sync_all()?)
    }
}

impl Vm {
    pub fn firmware(&self) -> Firmware {
        match self.uefi {
            None => Firmware::Direct,
            Some(_) => Firmware::Uefi,
        }
    }
}

impl Lease {
    /// The file with the UEFI variables, if the VM has any. The first start
    /// creates it.
    pub fn vars(&self) -> Option<PathBuf> {
        Some(self.dir.join(self.vm.uefi?.file()))
    }
}
