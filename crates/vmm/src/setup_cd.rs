//! A CD for Windows Setup, with the answers and scripts of BlueVM.
use anyhow::{Context, Result};
use std::{
    fs::File,
    io::Write,
    ops::Range,
    os::windows::fs::OpenOptionsExt,
    sync::atomic::{AtomicU32, Ordering},
};
use windows_sys::Win32::{
    Storage::FileSystem::{FILE_FLAG_DELETE_ON_CLOSE, FILE_SHARE_DELETE, FILE_SHARE_READ},
    System::Time::{DYNAMIC_TIME_ZONE_INFORMATION, GetDynamicTimeZoneInformation},
};

const SECTOR: usize = 2048;
const FILES: [(&str, &str); 3] = [
    ("Autounattend.xml", include_str!("windows/Autounattend.xml")),
    (
        "bluevm-drivers.cmd",
        include_str!("windows/bluevm-drivers.cmd"),
    ),
    ("bluevm-tools.cmd", include_str!("windows/bluevm-tools.cmd")),
];
const SKIP_CHECKS: &str = include_str!("windows/skip-checks.xml");
const KEEP_CHECKS: &str = include_str!("windows/keep-checks.xml");

/// The name of the host's time zone, as `tzutil` in the guest expects it.
fn time_zone() -> String {
    let mut info = DYNAMIC_TIME_ZONE_INFORMATION::default();
    // SAFETY: the function fills this writable structure.
    unsafe { GetDynamicTimeZoneInformation(&mut info) };
    let name = info.TimeZoneKeyName;
    let len = name.iter().position(|&c| c == 0).unwrap_or(name.len());
    let name = String::from_utf16_lossy(&name[..len]);
    // It becomes part of a script. No real name has other characters.
    let known = |c: char| c.is_ascii_alphanumeric() || " .+-()".contains(c);
    if name.is_empty() || !name.chars().all(known) {
        return "UTC".into();
    }
    name
}

fn files(time_zone: &str, skip_checks: bool) -> [(&'static str, Vec<u8>); 3] {
    let checks = if skip_checks {
        SKIP_CHECKS
    } else {
        KEEP_CHECKS
    };
    FILES.map(|(name, text)| {
        let text = text.replace("@TIME_ZONE@", time_zone);
        (name, text.replace("@CHECKS@", checks).into_bytes())
    })
}

/// The CD as a temporary file, which goes away together with its handle. Setup
/// needs the last answer for a VM without a TPM or Secure Boot.
pub fn file(skip_checks: bool) -> Result<File> {
    static NUMBER: AtomicU32 = AtomicU32::new(0);
    let number = NUMBER.fetch_add(1, Ordering::Relaxed);
    let name = format!("bluevm-setup-{}-{number}.iso", std::process::id());
    let path = std::env::temp_dir().join(name);
    let mut file = File::options()
        .read(true)
        .write(true)
        .create_new(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_DELETE_ON_CLOSE)
        .open(path)
        .context("create the CD for Windows Setup")?;
    file.write_all(&build("BLUEVM", &files(&time_zone(), skip_checks)))?;
    Ok(file)
}

/// A number in both byte orders, as ISO 9660 wants it.
fn both(value: u32) -> [u8; 8] {
    let mut bytes = [0; 8];
    bytes[..4].copy_from_slice(&value.to_le_bytes());
    bytes[4..].copy_from_slice(&value.to_be_bytes());
    bytes
}

fn both16(value: u16) -> [u8; 4] {
    let [a, b] = value.to_le_bytes();
    [a, b, b, a]
}

fn utf16(text: &str) -> Vec<u8> {
    text.encode_utf16().flat_map(u16::to_be_bytes).collect()
}

/// An entry of a directory.
fn record(name: &[u8], at: u32, len: usize, directory: bool) -> Vec<u8> {
    // 1 January 2026 at midnight.
    const DATE: [u8; 7] = [126, 1, 1, 0, 0, 0, 0];
    let mut record = vec![0, 0];
    record.extend(both(at));
    record.extend(both(len as u32));
    record.extend(DATE);
    record.extend([if directory { 2 } else { 0 }, 0, 0]);
    record.extend(both16(1));
    record.push(name.len() as u8);
    record.extend(name);
    record.resize(record.len().next_multiple_of(2), 0);
    record[0] = record.len() as u8;
    record
}

/// A disc with these files in its root directory: with short names as in ISO
/// 9660, and with their real names as in Joliet, which Windows prefers.
fn build(label: &str, files: &[(&str, Vec<u8>)]) -> Vec<u8> {
    // Two descriptors, their end, two path tables for each, two directories.
    const DESCRIPTORS: [usize; 2] = [16, 17];
    const PATHS: usize = 19;
    const ROOTS: [usize; 2] = [23, 24];
    let mut next = 25;
    let mut places = Vec::new();
    for (_, data) in files {
        places.push(next);
        next += data.len().div_ceil(SECTOR);
    }
    let mut image = vec![0; next * SECTOR];
    let sector = |at: usize| -> Range<usize> { at * SECTOR..(at + 1) * SECTOR };

    for (joliet, root) in ROOTS.into_iter().enumerate() {
        let joliet = joliet == 1;
        let mut directory = record(&[0], root as u32, SECTOR, true);
        directory.extend(record(&[1], root as u32, SECTOR, true));
        for (nth, ((name, data), at)) in files.iter().zip(&places).enumerate() {
            let name = if joliet {
                utf16(name)
            } else {
                format!("FILE{nth}.;1").into_bytes()
            };
            directory.extend(record(&name, *at as u32, data.len(), false));
        }
        image[sector(root)][..directory.len()].copy_from_slice(&directory);

        // The path tables only have the root directory.
        let paths = PATHS + 2 * usize::from(joliet);
        for (at, address) in [
            (paths, (root as u32).to_le_bytes()),
            (paths + 1, (root as u32).to_be_bytes()),
        ] {
            let table = &mut image[sector(at)];
            table[0] = 1;
            table[2..6].copy_from_slice(&address);
            table[if at == paths { 6 } else { 7 }] = 1;
        }

        let descriptor = &mut image[sector(DESCRIPTORS[usize::from(joliet)])];
        descriptor[..7].copy_from_slice(b"\x01CD001\x01");
        let text = |len: usize, text: &str| -> Vec<u8> {
            if joliet {
                let mut text = utf16(text);
                while text.len() + 2 <= len {
                    text.extend([0, b' ']);
                }
                text.resize(len, 0);
                text
            } else {
                format!("{text:<len$}").into_bytes()
            }
        };
        let mut put = |at: usize, bytes: &[u8]| {
            descriptor[at..at + bytes.len()].copy_from_slice(bytes);
        };
        if joliet {
            put(0, &[2]);
            put(88, b"%/E"); // the character set of Joliet
        }
        put(8, &text(32, ""));
        put(40, &text(32, label));
        put(80, &both(next as u32));
        put(120, &both16(1)); // discs, number of this disc
        put(124, &both16(1));
        put(128, &both16(SECTOR as u16));
        put(132, &both(10)); // length of the path table
        put(140, &(paths as u32).to_le_bytes());
        put(148, &(paths as u32 + 1).to_be_bytes());
        put(156, &record(&[0], root as u32, SECTOR, true));
        put(190, &text(128, ""));
        put(318, &text(128, ""));
        put(446, &text(128, ""));
        put(574, &text(128, "BLUEVM"));
        put(702, &text(37, ""));
        put(739, &text(37, ""));
        put(776, &text(37, ""));
        for at in [813, 830] {
            put(at, b"2026010100000000\0");
        }
        for at in [847, 864] {
            put(at, b"0000000000000000\0");
        }
        put(881, &[1]);
    }
    image[sector(18)][..7].copy_from_slice(b"\xffCD001\x01");
    for ((_, data), at) in files.iter().zip(places) {
        image[at * SECTOR..][..data.len()].copy_from_slice(data);
    }
    image
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn our_reader_finds_the_files() {
        let files = files(&time_zone(), true);
        let image = build("BLUEVM", &files);
        assert!(image.len().is_multiple_of(SECTOR));
        let file = file(true).unwrap();
        assert_eq!(file.metadata().unwrap().len(), image.len() as u64);
        let iso = bluevm_core::iso::Iso::open(&file).unwrap();
        assert_eq!(iso.label(), "BLUEVM");
        iso.check_complete().unwrap();
        for (nth, (_, data)) in files.iter().enumerate() {
            assert_eq!(iso.require(&format!("/FILE{nth}")).unwrap(), *data);
        }
        let script = String::from_utf8(files[2].1.clone()).unwrap();
        let line = format!("tzutil.exe /s \"{}\" >>", time_zone());
        assert_eq!(script.matches(&line).count(), 1);
        assert!(!time_zone().is_empty() && !script.contains("@TIME"));
        // `goto` needs these line ends.
        assert_eq!(script.matches("\r\n").count(), script.lines().count());
        // The records of a directory must not cross its only sector.
        assert_eq!(image[24 * SECTOR - 1], 0);
        assert_eq!(image[25 * SECTOR - 1], 0);
    }

    #[test]
    fn setup_only_skips_checks_that_would_fail() {
        for skip in [false, true] {
            let answers = String::from_utf8(files("UTC", skip)[0].1.clone()).unwrap();
            assert_eq!(answers.contains("LabConfig"), skip);
            // Setup ignores a file without settings for its first phase.
            assert!(answers.contains("<settings pass=\"windowsPE\">"));
            let commands = answers.matches("<RunSynchronousCommand ").count();
            assert_eq!(commands, if skip { 3 } else { 2 });
            let ends = answers.matches("</RunSynchronousCommand>").count();
            assert_eq!(ends, commands);
            assert!(!answers.contains('@'));
        }
    }
}
