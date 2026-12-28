use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    fmt, fs,
    path::{Path, PathBuf},
    str::FromStr,
};

pub const MAX_SHARES: usize = 16;
pub const SHARE_TAG: &str = "bluevm";
pub const GUEST_SHARE_ROOT: &str = "/mnt/shared";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ShareAccess {
    #[default]
    ReadOnly,
    ReadWrite,
}

impl ShareAccess {
    pub const ALL: [Self; 2] = [Self::ReadOnly, Self::ReadWrite];

    pub fn is_read_only(self) -> bool {
        self == Self::ReadOnly
    }
}

impl fmt::Display for ShareAccess {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::ReadOnly => "Read-only",
            Self::ReadWrite => "Read-write",
        })
    }
}

impl FromStr for ShareAccess {
    type Err = &'static str;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "ro" | "read-only" => Ok(Self::ReadOnly),
            "rw" | "read-write" => Ok(Self::ReadWrite),
            _ => Err("expected ro or rw"),
        }
    }
}

fn default_read_only() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SharedFolder {
    pub name: String,
    pub path: PathBuf,
    #[serde(default = "default_read_only")]
    pub read_only: bool,
}

impl SharedFolder {
    pub fn access(&self) -> ShareAccess {
        if self.read_only {
            ShareAccess::ReadOnly
        } else {
            ShareAccess::ReadWrite
        }
    }

    pub fn guest_path(&self) -> String {
        format!("{GUEST_SHARE_ROOT}/{}", self.name)
    }

    pub fn parse_spec(spec: &str, read_only: bool) -> Result<Self> {
        let (name, path) = spec
            .split_once('=')
            .context("expected NAME=PATH, e.g. docs=C:\\Users\\me\\Docs")?;
        validate_share_name(name)?;
        ensure!(
            !path.trim().is_empty(),
            "enter a host folder path for '{name}'"
        );
        Ok(Self {
            name: name.to_owned(),
            path: PathBuf::from(path),
            read_only,
        })
    }
}

impl fmt::Display for SharedFolder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}  ({})  {} → {}",
            self.name,
            if self.read_only {
                "read-only"
            } else {
                "read-write"
            },
            self.path.display(),
            self.guest_path()
        )
    }
}

pub fn validate_share_name(name: &str) -> Result<()> {
    ensure!(!name.is_empty(), "Enter a shared folder name.");
    ensure!(
        name.len() <= 64,
        "Choose a shorter folder name (up to 64 bytes)."
    );
    ensure!(
        name.trim() == name
            && name != "."
            && name != ".."
            && !name.starts_with('-')
            && !name
                .chars()
                .any(|c| c.is_control() || matches!(c, '/' | '\\' | ':' | '=')),
        "Avoid leading dashes, surrounding spaces, '.', '..', control characters, '/', '\\', ':' and '='."
    );
    Ok(())
}

pub fn validate_shares(shares: &[SharedFolder]) -> Result<()> {
    ensure!(
        shares.len() <= MAX_SHARES,
        "at most {MAX_SHARES} shared folders per VM"
    );
    let mut seen = HashSet::new();
    for share in shares {
        validate_share_name(&share.name)?;
        ensure!(
            !share.path.as_os_str().is_empty()
                && share.path.to_str().is_none_or(|p| !p.trim().is_empty()),
            "enter a host folder path for '{}'",
            share.name
        );
        ensure!(
            seen.insert(share.name.to_lowercase()),
            "duplicate shared folder name '{}'",
            share.name
        );
    }
    Ok(())
}

pub fn suggest_share_name(path: &Path) -> String {
    let raw = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let cleaned: String = raw
        .chars()
        .filter(|&c| !c.is_control() && !matches!(c, '/' | '\\' | ':' | '='))
        .collect();
    let trimmed = cleaned.trim().trim_start_matches('-').trim();
    let mut out = String::new();
    for ch in trimmed.chars() {
        if out.len() + ch.len_utf8() > 64 {
            break;
        }
        out.push(ch);
    }
    let out = out.trim();
    if out.is_empty() || out == "." || out == ".." {
        "shared".into()
    } else {
        out.to_owned()
    }
}

fn normalized_components(path: &Path) -> Vec<String> {
    path.components()
        .map(|c| c.as_os_str().to_string_lossy().to_lowercase())
        .collect()
}

fn path_contains_ci(ancestor: &Path, candidate: &Path) -> bool {
    let anc = normalized_components(ancestor);
    let cand = normalized_components(candidate);
    !anc.is_empty() && cand.len() >= anc.len() && cand[..anc.len()] == anc[..]
}

fn canonicalize_vm_dir(vm_dir: &Path) -> Result<PathBuf> {
    if vm_dir.exists() {
        return fs::canonicalize(vm_dir)
            .with_context(|| format!("resolve VM directory {}", vm_dir.display()));
    }
    if let (Some(parent), Some(name)) = (vm_dir.parent(), vm_dir.file_name())
        && parent.exists()
    {
        return Ok(fs::canonicalize(parent)?.join(name));
    }
    Ok(vm_dir.to_path_buf())
}

fn strip_local_verbatim(path: PathBuf) -> PathBuf {
    if let Some(s) = path.to_str() {
        let bytes = s.as_bytes();
        if s.starts_with(r"\\?\")
            && !s.starts_with(r"\\?\UNC\")
            && s.len() < 248
            && bytes.len() >= 7
            && bytes[4].is_ascii_alphabetic()
            && bytes[5] == b':'
            && bytes[6] == b'\\'
        {
            return PathBuf::from(&s[4..]);
        }
    }
    path
}

pub(crate) fn resolve_all(shares: Vec<SharedFolder>, vm_dir: &Path) -> Result<Vec<SharedFolder>> {
    shares
        .into_iter()
        .map(|mut share| {
            share.path = resolve_host_dir(&share.path, vm_dir, share.read_only)?;
            Ok(share)
        })
        .collect()
}

pub(crate) fn resolve_host_dir(path: &Path, vm_dir: &Path, read_only: bool) -> Result<PathBuf> {
    ensure!(
        !path.as_os_str().is_empty() && path.to_str().is_none_or(|p| !p.trim().is_empty()),
        "enter a host folder path"
    );
    let canon = fs::canonicalize(path)
        .with_context(|| format!("locate shared folder {}", path.display()))?;
    ensure!(
        fs::metadata(&canon)?.is_dir(),
        "shared folder {} is not a directory",
        path.display()
    );
    let vm_canon = canonicalize_vm_dir(vm_dir)?;
    ensure!(
        !path_contains_ci(&vm_canon, &canon),
        "cannot share a VM's own storage directory"
    );
    ensure!(
        read_only || !path_contains_ci(&canon, &vm_canon),
        "cannot share a parent of the VM's storage directory as read-write"
    );
    Ok(strip_local_verbatim(canon))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn name_validation_rules() {
        for ok in ["docs", "My Projects", "a-b_c.d", "x".repeat(64).as_str()] {
            assert!(validate_share_name(ok).is_ok(), "expected valid: {ok:?}");
        }
        let too_long = "x".repeat(65);
        for bad in [
            "",
            " ",
            " lead",
            "trail ",
            ".",
            "..",
            "-flag",
            "a/b",
            r"a\b",
            "c:d",
            "a=b",
            "bad\0name",
            "line\nbreak",
            too_long.as_str(),
        ] {
            assert!(
                validate_share_name(bad).is_err(),
                "expected invalid: {bad:?}"
            );
        }
    }

    #[test]
    fn shares_validation_limits_and_duplicates() {
        let one = |name: &str| SharedFolder {
            name: name.into(),
            path: PathBuf::from(r"C:\Temp"),
            read_only: true,
        };
        assert!(validate_shares(&[one("Docs"), one("docs")]).is_err());
        let max: Vec<_> = (0..MAX_SHARES).map(|i| one(&format!("s{i}"))).collect();
        assert!(validate_shares(&max).is_ok());
        let mut over = max;
        over.push(one("extra"));
        assert!(validate_shares(&over).is_err());
        assert!(
            validate_shares(&[SharedFolder {
                name: "empty".into(),
                path: PathBuf::from("   "),
                read_only: true,
            }])
            .is_err()
        );
    }

    #[test]
    fn parse_spec_handles_windows_paths_and_spaces() -> Result<()> {
        let ro = SharedFolder::parse_spec(r"My Docs=C:\Users\me\My Documents", true)?;
        assert_eq!(ro.name, "My Docs");
        assert_eq!(ro.path, PathBuf::from(r"C:\Users\me\My Documents"));
        assert!(ro.read_only);
        assert_eq!(ro.access(), ShareAccess::ReadOnly);
        assert_eq!(ro.guest_path(), "/mnt/shared/My Docs");

        let rw = SharedFolder::parse_spec(r"work=D:\a=b\dir", false)?;
        assert_eq!(rw.name, "work");
        assert_eq!(rw.path, PathBuf::from(r"D:\a=b\dir"));
        assert!(!rw.read_only);
        assert_eq!(rw.access(), ShareAccess::ReadWrite);

        assert!(SharedFolder::parse_spec("noequals", true).is_err());
        assert!(SharedFolder::parse_spec("=C:\\Temp", true).is_err());
        assert!(SharedFolder::parse_spec("bad/name=C:\\Temp", true).is_err());
        assert!(SharedFolder::parse_spec("empty=   ", true).is_err());
        Ok(())
    }

    #[test]
    fn read_only_defaults_true_on_deserialize() -> Result<()> {
        let s: SharedFolder =
            serde_json::from_str(r#"{"name":"docs","path":"C:\\Users\\me\\Docs"}"#)?;
        assert!(s.read_only);
        assert_eq!(ShareAccess::default(), ShareAccess::ReadOnly);
        assert_eq!("ro".parse::<ShareAccess>(), Ok(ShareAccess::ReadOnly));
        assert_eq!(
            "read-only".parse::<ShareAccess>(),
            Ok(ShareAccess::ReadOnly)
        );
        assert_eq!("rw".parse::<ShareAccess>(), Ok(ShareAccess::ReadWrite));
        assert_eq!(
            "read-write".parse::<ShareAccess>(),
            Ok(ShareAccess::ReadWrite)
        );
        assert!("full".parse::<ShareAccess>().is_err());
        Ok(())
    }

    #[test]
    fn suggest_share_name_sanitizes() {
        assert_eq!(
            suggest_share_name(Path::new(r"C:\Users\me\Projects")),
            "Projects"
        );
        assert_eq!(suggest_share_name(Path::new(r"C:\")), "shared");
        assert_eq!(suggest_share_name(Path::new(r"C:\temp\--a:b=c")), "abc");
        let long = format!(r"C:\{}", "a".repeat(80));
        assert_eq!(suggest_share_name(Path::new(&long)).len(), 64);
    }

    #[test]
    fn resolve_host_dir_enforces_containment_and_strips_verbatim() -> Result<()> {
        let root = tempfile::tempdir()?;
        let vm_dir = root.path().join("vms").join("vm-1");
        let vm_sub = vm_dir.join("sub");
        let share_dir = root.path().join("shared");
        let file = root.path().join("file.txt");
        fs::create_dir_all(&vm_sub)?;
        fs::create_dir_all(&share_dir)?;
        fs::write(&file, b"hello")?;

        // Missing path and regular file rejected.
        assert!(resolve_host_dir(&root.path().join("missing"), &vm_dir, true).is_err());
        assert!(resolve_host_dir(&file, &vm_dir, true).is_err());

        // VM directory itself and descendants rejected (even read-only).
        assert!(resolve_host_dir(&vm_dir, &vm_dir, true).is_err());
        assert!(resolve_host_dir(&vm_sub, &vm_dir, true).is_err());

        // Case-insensitive check against VM dir.
        let upper_vm = PathBuf::from(vm_dir.to_string_lossy().to_uppercase());
        assert!(resolve_host_dir(&upper_vm, &vm_dir, true).is_err());

        // Ancestor of VM dir rejected when read-write, allowed when read-only.
        assert!(resolve_host_dir(root.path(), &vm_dir, false).is_err());
        let ro_parent = resolve_host_dir(root.path(), &vm_dir, true)?;
        assert!(!ro_parent.to_string_lossy().starts_with(r"\\?\"));

        // Sibling directory allowed for both read-only and read-write.
        let resolved = resolve_host_dir(&share_dir, &vm_dir, false)?;
        assert!(!resolved.to_string_lossy().starts_with(r"\\?\"));
        assert!(resolved.is_dir());

        // Non-existent VM dir (during create) still guards against writable parent.
        let future_vm = root.path().join("vms").join("future-vm");
        assert!(resolve_host_dir(root.path(), &future_vm, false).is_err());
        assert!(resolve_host_dir(&share_dir, &future_vm, false).is_ok());

        // UNC and long verbatim prefixes are preserved.
        let unc = PathBuf::from(r"\\?\UNC\server\share\dir");
        assert_eq!(strip_local_verbatim(unc.clone()), unc);
        let long = PathBuf::from(format!(r"\\?\C:\{}", "a".repeat(260)));
        assert_eq!(strip_local_verbatim(long.clone()), long);
        assert_eq!(
            strip_local_verbatim(PathBuf::from(r"\\?\C:\Users\me\Docs")),
            PathBuf::from(r"C:\Users\me\Docs")
        );
        Ok(())
    }
}
