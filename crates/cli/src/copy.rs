//! `bluevm copy` sends files into a running guest, and gets files out of it.
use crate::progress;
use anyhow::{Context, Result, bail, ensure};
use bluevm_core::{
    Library, Uuid,
    control::{self, CopyOut},
};
use serde_json::json;
use std::path::{Path, PathBuf, absolute};

struct Target {
    id: Uuid,
    name: String,
}

/// What the arguments mean.
enum Direction {
    In(Target, Vec<PathBuf>),
    Out(Target, CopyOut),
}

/// The VM and the path of `<VM>:<path>`, if there is such a VM.
fn split(argument: &str, find: &impl Fn(&str) -> Result<Target>) -> Option<(Target, String)> {
    let drive = argument.as_bytes();
    let is_drive =
        matches!(drive, [letter, b':', b'\\' | b'/', ..] if letter.is_ascii_alphabetic());
    if is_drive {
        return None;
    }
    // The name can contain a colon, and so can the path.
    argument
        .match_indices(':')
        .find_map(|(at, _)| Some((find(&argument[..at]).ok()?, argument[at + 1..].to_owned())))
}

fn direction(
    first: String,
    mut rest: Vec<PathBuf>,
    find: impl Fn(&str) -> Result<Target>,
) -> Result<Direction> {
    let missing = match find(&first) {
        Ok(vm) => return Ok(Direction::In(vm, rest)),
        Err(error) => error,
    };
    let Some((vm, path)) = split(&first, &find) else {
        let last = rest.last().and_then(|path| path.to_str());
        if let Some((vm, _)) = last.and_then(|last| split(last, &find)) {
            bail!(
                "to copy files into the guest, name the VM first: bluevm copy \"{}\" <files>. The guest puts them on its desktop or into its downloads",
                vm.name
            );
        }
        return Err(missing);
    };
    let folder = rest.pop().context("name a folder on this PC")?;
    ensure!(
        folder.is_dir(),
        "{} is not an existing folder on this PC",
        folder.display()
    );
    let mut paths = vec![path];
    for source in rest {
        let found = source.to_str().and_then(|source| split(source, &find));
        let (_, path) = found
            .filter(|(other, _)| other.id == vm.id)
            .with_context(|| {
                format!(
                    "{} has to begin with {}: like the first one",
                    source.display(),
                    vm.name
                )
            })?;
        paths.push(path);
    }
    // The VM's process has another working directory.
    let folder = absolute(folder)?;
    Ok(Direction::Out(vm, CopyOut { paths, folder }))
}

pub(super) async fn run(lib: Library, first: String, rest: Vec<PathBuf>, json: bool) -> Result<()> {
    let direction = direction(first, rest, |name| {
        let vm = lib.find(name)?;
        Ok(Target {
            id: vm.id,
            name: vm.name,
        })
    })?;
    let handle = tokio::runtime::Handle::current();
    let (vm, done) = match direction {
        Direction::In(vm, files) => {
            let absolute =
                |path: &PathBuf| absolute(path).with_context(|| format!("find {}", path.display()));
            let files = files.iter().map(absolute).collect::<Result<Vec<_>>>()?;
            let done = progress::run("Copying", json, move |report| {
                handle.block_on(control::copy(&lib, vm.id, &files, report))
            });
            (vm, done.await?)
        }
        Direction::Out(vm, files) => {
            let done = progress::run("Copying", json, move |report| {
                handle.block_on(control::copy_out(&lib, vm.id, &files, report))
            });
            (vm, done.await?)
        }
    };
    let (files, bytes) = (done.done_files, done.copied);
    if json {
        let mut result = json!({"id":vm.id,"result":"Copied","files":files,"bytes":bytes});
        if let Some(target) = &done.target {
            result["path"] = json!(target);
            result["skipped"] = json!(done.skipped);
        }
        println!("{result}");
        return Ok(());
    }
    let files = match files {
        1 => "1 file".to_owned(),
        n => format!("{n} files"),
    };
    match &done.target {
        Some(target) => println!("Copied {files} to {}", shown(target).display()),
        None => println!("Copied {files} into {}", vm.name),
    }
    if let Some(note) = done.skipped_note() {
        println!("{note}");
    }
    Ok(())
}

/// The path as the user would write it.
fn shown(path: &Path) -> &Path {
    std::env::current_dir()
        .ok()
        .and_then(|folder| path.strip_prefix(folder).ok())
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::anyhow;

    #[test]
    fn arguments() {
        let folder = tempfile::tempdir().unwrap();
        let folder = folder.path().to_str().unwrap();
        let vm = |name: &str| Target {
            name: name.into(),
            id: Uuid::from_u128(name.len() as u128),
        };
        let find = |name: &str| match name {
            "Deb" | "My:VM" | "D" => Ok(vm(name)),
            _ => Err(anyhow!("no VM {name}")),
        };
        let parse = |args: &[&str]| {
            let rest = args[1..].iter().map(PathBuf::from).collect();
            match direction(args[0].into(), rest, find) {
                Ok(Direction::In(vm, files)) => format!("in {} {}", vm.name, files.len()),
                Ok(Direction::Out(vm, out)) => format!("out {} {}", vm.name, out.paths.join("|")),
                Err(error) => error.to_string(),
            }
        };
        for (args, expected) in [
            (&["Deb", "a", "b"][..], "in Deb 2"),
            (&["My:VM", "a"], "in My:VM 1"),
            (&["D", "a"], "in D 1"),
            (&["Deb:/home/a b", folder], "out Deb /home/a b"),
            (&["My:VM:/x:y", folder], "out My:VM /x:y"),
            (&["Deb:C:\\x", folder], "out Deb C:\\x"),
            (&["Deb:/a", "Deb:/b", folder], "out Deb /a|/b"),
            // A drive, although there is a VM with this name.
            (&["D:/a", folder], "no VM D:/a"),
            (&["D:\\a", "Deb"], "no VM D:\\a"),
            (&["Other:/a", folder], "no VM Other:/a"),
        ] {
            assert_eq!(parse(args), expected, "{args:?}");
        }
        for (args, expected) in [
            (&["Deb:/a", "Z:\\missing"][..], "not an existing folder"),
            (&["Deb:/a", "/b", folder], "has to begin with Deb:"),
            (&["Deb:/a", "My:VM:/b", folder], "has to begin with Deb:"),
            (&["a.txt", "Deb:/home"], "bluevm copy \"Deb\" <files>"),
        ] {
            let error = parse(args);
            assert!(error.contains(expected), "{args:?}: {error}");
        }
    }
}
