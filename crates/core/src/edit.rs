//! Changes that a VM can take while it runs.
use crate::{
    Forward, Joined, Library, NetworkMode, SharedFolder, Uuid, Vm, open_disc,
    share::resolve_host_dir,
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Edit {
    /// Everything that the manager can change in a running VM.
    Replace {
        forwards: Vec<Forward>,
        shares: Vec<SharedFolder>,
    },
    /// Only a stopped VM can change the mode.
    Network {
        mode: NetworkMode,
        forwards: Option<Vec<Forward>>,
        #[serde(default)]
        joined: Join,
    },
    ResumeAfterSignIn(bool),
    AddForward(Forward),
    RemoveForward(Forward),
    AddShare(SharedFolder),
    UpdateShare {
        name: String,
        path: Option<PathBuf>,
        read_only: Option<bool>,
    },
    RemoveShare(String),
    Rename(String),
    DeleteSnapshot(Uuid),
    /// Put this ISO into the DVD drive, or empty it.
    Disc {
        path: Option<PathBuf>,
        /// Take the present disc out even if the guest uses it.
        force: bool,
    },
}

/// What happens to the network that a VM is in.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Join {
    #[default]
    Keep,
    Leave,
    /// The name of another one.
    Network(String),
}

impl Join {
    pub(crate) fn after(self, before: Option<Joined>) -> Option<Joined> {
        match self {
            Self::Keep => before,
            Self::Leave => None,
            Self::Network(name) => Some(Joined::new(name)),
        }
    }
}

pub const NETWORK_NEEDS_STOP: &str =
    "shut down the VM before you change its adapter or the network that it is in";

/// The guest did not let go of a disc in time.
pub const DISC_IN_USE: &str =
    "the guest still uses the disc in the DVD drive. Eject it inside the guest first";

fn make_absolute(path: &mut PathBuf) -> Result<()> {
    // Windows ignores spaces at the end. A blank path would become the current
    // directory.
    ensure!(
        path.to_str().is_none_or(|p| !p.trim().is_empty()),
        "enter a path"
    );
    *path = std::path::absolute(&path).with_context(|| format!("locate {}", path.display()))?;
    Ok(())
}

impl Edit {
    /// Whether this opens a port for the LAN.
    pub(crate) fn has_lan_forward(&self) -> bool {
        let forwards = match self {
            Self::Replace { forwards, .. } => forwards,
            Self::Network { forwards, .. } => forwards.as_deref().unwrap_or_default(),
            Self::AddForward(rule) => std::slice::from_ref(rule),
            _ => &[],
        };
        forwards.iter().any(|rule| rule.lan)
    }

    /// Whether the saved state of a suspended VM does not notice this.
    fn suits_suspended(&self) -> bool {
        matches!(
            self,
            Self::Rename(_)
                | Self::DeleteSnapshot(_)
                | Self::Disc { .. }
                | Self::ResumeAfterSignIn(_)
        )
    }

    /// The runner has another working directory, so it needs complete paths.
    pub(crate) fn absolute(mut self) -> Result<Self> {
        match &mut self {
            Self::Replace { shares, .. } => {
                for share in shares {
                    make_absolute(&mut share.path)?;
                }
            }
            Self::AddShare(share) => make_absolute(&mut share.path)?,
            Self::UpdateShare {
                path: Some(path), ..
            } => make_absolute(path)?,
            Self::Disc {
                path: Some(path), ..
            } => make_absolute(path)?,
            _ => (),
        }
        Ok(self)
    }
}

impl Vm {
    /// The configuration after an edit. `dir` is the VM's own directory.
    pub fn edited(&self, edit: Edit, dir: &Path) -> Result<Self> {
        let mut vm = self.clone();
        let find = |name: &str| {
            self.shares
                .iter()
                .position(|s| s.name.to_lowercase() == name.to_lowercase())
                .with_context(|| format!("no shared folder named {name}"))
        };
        match edit {
            Edit::Replace { forwards, shares } => {
                vm.network.forwards = forwards;
                vm.shares = shares;
            }
            Edit::Network {
                mode,
                forwards,
                joined,
            } => {
                vm.network.mode = mode;
                vm.network.joined = joined.after(vm.network.joined);
                if let Some(forwards) = forwards {
                    vm.network.forwards = forwards;
                }
            }
            Edit::AddForward(rule) => {
                let forwards = &mut vm.network.forwards;
                match forwards.iter_mut().find(|f| f.same_ports(&rule)) {
                    // Only who can use it changes.
                    Some(old) if old.lan != rule.lan => *old = rule,
                    _ => forwards.push(rule),
                }
            }
            Edit::RemoveForward(rule) => {
                vm.network.forwards.retain(|f| !f.same_ports(&rule));
                ensure!(vm.network != self.network, "no forward {rule}");
            }
            Edit::AddShare(share) => vm.shares.push(share),
            Edit::UpdateShare {
                name,
                path,
                read_only,
            } => {
                ensure!(
                    path.is_some() || read_only.is_some(),
                    "specify --path, --read-only or --read-write"
                );
                let share = &mut vm.shares[find(&name)?];
                share.path = path.unwrap_or_else(|| share.path.clone());
                share.read_only = read_only.unwrap_or(share.read_only);
            }
            Edit::RemoveShare(name) => {
                vm.shares.remove(find(&name)?);
            }
            Edit::Rename(name) => vm.name = name,
            Edit::ResumeAfterSignIn(on) => vm.resume_after_sign_in = on,
            Edit::Disc { path, .. } => {
                ensure!(
                    self.installed,
                    "the DVD drive has the installation image. Install the system first"
                );
                if let Some(path) = &path {
                    open_disc(path)?;
                }
                vm.disc = path;
            }
            Edit::DeleteSnapshot(id) => {
                let snapshots = vm.storage.as_mut().map(|s| &mut s.snapshots);
                let snapshots = snapshots.context("no snapshots")?;
                let index = snapshots.iter().position(|s| s.id == id);
                snapshots.remove(index.context("snapshot no longer exists")?);
            }
        }
        // The deleted snapshot can have been the reason for a newer one.
        vm.version = vm.needed_version();
        vm.validate()?;
        for share in &mut vm.shares {
            // Folders that were accepted before can be missing for now, for
            // example on a drive that is not plugged in.
            let known = self
                .shares
                .iter()
                .any(|s| s.path == share.path && (share.read_only || !s.read_only));
            if !known {
                share.path = resolve_host_dir(&share.path, dir, share.read_only)?;
            }
        }
        Ok(vm)
    }
}

impl Library {
    /// Change a stopped VM. `control::edit` also changes running ones.
    pub fn apply(&self, id: Uuid, edit: Edit) -> Result<Vm> {
        let mut lease = match edit.suits_suspended() {
            true => self.acquire(id)?,
            false => self.edit(id)?,
        };
        let vm = lease.vm.edited(edit, &lease.dir)?;
        lease.commit(vm)?;
        Ok(lease.vm)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::sample;
    use std::fs;

    #[test]
    fn a_disc_must_be_an_image_in_an_installed_vm() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = |name: &str| dir.path().join(name);
        let image = |name: &str, data: &[u8]| fs::write(path(name), data);
        image("udf.iso", &crate::udf::tests::image(&[("a", b"b")]))?;
        image("text.iso", &[b'x'; 80_000])?;
        image("empty.iso", b"")?;
        let mut iso = crate::iso::tests::image("LABEL", &[("a", b"b")])?;
        std::io::Seek::rewind(&mut iso)?;
        std::io::copy(&mut iso, &mut fs::File::create(path("data.iso"))?)?;
        let insert = |name: &str| Edit::Disc {
            path: Some(path(name)),
            force: false,
        };
        let eject = Edit::Disc {
            path: None,
            force: false,
        };

        let mut vm = sample();
        assert!(vm.edited(insert("data.iso"), dir.path()).is_err());
        vm.installed = true;
        for bad in ["text.iso", "empty.iso", "missing.iso"] {
            let error = vm.edited(insert(bad), dir.path()).unwrap_err();
            assert!(error.to_string().contains(bad), "{error}");
        }
        assert!(crate::check_start(&vm).is_err());
        for good in ["data.iso", "udf.iso"] {
            vm = vm.edited(insert(good), dir.path())?;
            assert_eq!(vm.disc, Some(path(good)));
            // It has data, but nothing that starts.
            assert!(crate::check_start(&vm).is_err());
        }
        // The guest keeps what it reads, so nobody can change it.
        let open = open_disc(&path("data.iso"))?;
        assert!(fs::write(path("data.iso"), b"x").is_err());
        drop(open);

        // Older versions ignore the field, and do not write it.
        assert_eq!(vm.version, sample().version);
        vm = vm.edited(eject, dir.path())?;
        assert!(!serde_json::to_string(&vm)?.contains("disc"));
        Ok(())
    }

    #[test]
    fn edits_check_the_result_and_keep_the_original() -> Result<()> {
        let root = tempfile::tempdir()?;
        let dir = root.path().join("vm");
        let docs = root.path().join("docs");
        fs::create_dir_all(&dir)?;
        fs::create_dir(&docs)?;
        let vm = sample();
        let share = |name: &str, path: &Path, read_only| SharedFolder {
            name: name.into(),
            path: path.into(),
            read_only,
        };
        let ssh: Forward = "2222:22".parse()?;
        let dns: Forward = "5353:53/udp".parse()?;

        let vm = vm.edited(Edit::AddForward(ssh), &dir)?;
        let vm = vm.edited(Edit::AddForward(dns), &dir)?;
        assert_eq!(vm.network.forwards, [ssh, dns]);
        assert!(vm.edited(Edit::AddForward(ssh), &dir).is_err());
        // The same ports for others, and back.
        let lan: Forward = "lan:2222:22".parse()?;
        let shared = vm.edited(Edit::AddForward(lan), &dir)?;
        assert_eq!(shared.network.forwards, [lan, dns]);
        assert!(shared.edited(Edit::AddForward(lan), &dir).is_err());
        let back = shared.edited(Edit::AddForward(ssh), &dir)?;
        assert_eq!(back.network, vm.network);
        let without = shared.edited(Edit::RemoveForward(ssh), &dir)?;
        assert_eq!(without.network.forwards, [dns]);
        assert!(!Edit::AddForward(ssh).has_lan_forward());
        // The protocol belongs to the rule.
        let tcp = Forward {
            protocol: crate::Protocol::Tcp,
            ..dns
        };
        let error = vm.edited(Edit::RemoveForward(tcp), &dir).unwrap_err();
        assert!(error.to_string().starts_with("no forward 127.0.0.1:5353"));
        let vm = vm.edited(Edit::RemoveForward(ssh), &dir)?;
        assert_eq!(vm.network.forwards, [dns]);

        let vm = vm.edited(Edit::AddShare(share("Docs", &docs, true)), &dir)?;
        let docs = vm.shares[0].path.clone();
        for bad in [
            share("docs", &docs, true),
            share("own", &dir, true),
            share("parent", root.path(), false),
            share("missing", &root.path().join("missing"), true),
        ] {
            assert!(vm.edited(Edit::AddShare(bad), &dir).is_err());
        }

        // Folders on a drive that is gone do not get in the way.
        fs::remove_dir(&docs)?;
        let read_only = |read_only| Edit::UpdateShare {
            name: "DOCS".into(),
            path: None,
            read_only: Some(read_only),
        };
        vm.edited(Edit::AddForward(ssh), &dir)?;
        vm.edited(read_only(true), &dir)?;
        assert!(vm.edited(read_only(false), &dir).is_err());
        let replaced = vm.edited(
            Edit::Replace {
                forwards: vec![ssh],
                shares: vec![
                    share("Parent", root.path(), true),
                    share("Renamed", &docs, true),
                ],
            },
            &dir,
        )?;
        assert_eq!(replaced.network.forwards, [ssh]);
        assert_eq!(replaced.shares.len(), 2);
        let empty = vm.edited(Edit::RemoveShare("docs".into()), &dir)?;
        assert!(empty.shares.is_empty());
        assert!(empty.edited(read_only(true), &dir).is_err());
        assert_eq!(vm.shares.len(), 1);
        Ok(())
    }

    #[test]
    fn runner_gets_absolute_paths() -> Result<()> {
        let update = |path: &str| {
            Edit::UpdateShare {
                name: "x".into(),
                path: Some(path.into()),
                read_only: None,
            }
            .absolute()
        };
        let Edit::UpdateShare { path, .. } = update("docs")? else {
            unreachable!()
        };
        assert_eq!(path, Some(std::env::current_dir()?.join("docs")));
        assert!(update("").is_err());
        assert!(update("  ").is_err());
        Ok(())
    }
}
