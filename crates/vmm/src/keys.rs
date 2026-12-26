//! Secure Boot: the firmware only starts what is signed with a key that it has
//! in its variables. BlueVM puts Microsoft's keys there, like the firmware of
//! any PC, before a VM starts. The firmware's own menu can change them too, so
//! BlueVM leaves everything alone that is already there.
//!
//! The variables are in a store of EDK II with authenticated variables: a header
//! in front of each name and its value, which follow each other directly. Only
//! the next header is aligned to 4 bytes.
use crate::flash::VARS;
use anyhow::{Context, Result, anyhow, ensure};
use firmware_uefi_custom_vars::Signature;
use guid::Guid;
use std::ops::Range;

const GLOBAL: Guid = guid::guid!("8be4df61-93ca-11d2-aa0d-00e098032b8c");
const IMAGE_SECURITY: Guid = guid::guid!("d719b2cb-3d3a-4596-a3bc-dad00e67656f");
const SWITCH: Guid = guid::guid!("f0a30bc7-af08-4556-99c4-001009c93a44");
/// The setting in the firmware's menu.
const SWITCH_NAME: &str = "SecureBootEnable";
const PLATFORM_KEY: &str = "PK";

/// Store of variables with signatures.
const STORE: Guid = guid::guid!("aaf32c78-947b-439a-a180-2e144ec37792");
const X509: Guid = guid::guid!("a5c059a1-94e4-4aa7-87b5-ab155c2bf072");
const SHA256: Guid = guid::guid!("c1c41626-504c-4092-aca9-41f936934328");
/// Microsoft as the owner of a key.
const MICROSOFT: Guid = guid::guid!("77fa9abd-0359-4d32-bd60-28f4e78f784b");

const NON_VOLATILE: u32 = 1;
const BOOT: u32 = 2;
const RUNTIME: u32 = 4;
/// Only the owner of a key can change such a variable.
const SIGNED: u32 = 0x20;
/// 6 March 2010, 19:17:21, which Microsoft recommends for the first keys. Any
/// later update replaces them.
const TIME: [u8; 16] = [0xda, 7, 3, 6, 19, 17, 21, 0, 0, 0, 0, 0, 0, 0, 0, 0];

/// Magic, state, attributes and time. The size of the name and of the value,
/// and the vendor follow.
const START: usize = 36;
const HEADER: usize = 60;
const VALID: u8 = 0x3f;
/// A newer value of this variable was on its way.
const REPLACED: u8 = 0x3e;

#[derive(Debug, Clone, PartialEq)]
struct Variable {
    start: [u8; START],
    name: String,
    vendor: Guid,
    data: Vec<u8>,
}

impl Variable {
    fn new(vendor: Guid, name: &str, attributes: u32, data: Vec<u8>) -> Self {
        let mut start = [0; START];
        start[..2].copy_from_slice(&0x55aau16.to_le_bytes());
        start[2] = VALID;
        start[4..8].copy_from_slice(&attributes.to_le_bytes());
        if attributes & SIGNED != 0 {
            start[16..32].copy_from_slice(&TIME);
        }
        Self {
            start,
            name: name.into(),
            vendor,
            data,
        }
    }

    fn is(&self, vendor: Guid, name: &str) -> bool {
        self.vendor == vendor && self.name == name
    }
}

/// Where the variables are.
fn store(file: &[u8]) -> Result<Range<usize>> {
    ensure!(file.len() == VARS, "wrong size");
    let start = usize::from(u16::from_le_bytes([file[48], file[49]]));
    let head = file.get(start..start + 28).context("no store")?;
    ensure!(guid(&head[..16]) == STORE, "another kind of store");
    let size = u32::from_le_bytes(head[16..20].try_into().unwrap()) as usize;
    let end = start + size;
    ensure!(size > 28 && end <= VARS, "wrong size of the store");
    Ok((start + 28).next_multiple_of(4)..end)
}

fn guid(bytes: &[u8]) -> Guid {
    Guid::from_slice(bytes.try_into().unwrap())
}

fn parse(file: &[u8]) -> Result<Vec<Variable>> {
    let mut rest = &file[store(file)?];
    let mut found: Vec<Variable> = Vec::new();
    while let Some((header, after)) = rest.split_first_chunk::<HEADER>()
        && header[..2] == 0x55aau16.to_le_bytes()
    {
        let long = |at: usize| u32::from_le_bytes(header[at..at + 4].try_into().unwrap()) as usize;
        let (name_size, data_size) = (long(36), long(40));
        let state = header[2];
        // The firmware goes on behind a header that was never completed.
        if state == 0xff || name_size == u32::MAX as usize || data_size == u32::MAX as usize {
            rest = after;
            continue;
        }
        let name = after.get(..name_size).context("a name is too long")?;
        let end = name_size + data_size;
        let data = after.get(name_size..end).context("a value is too long")?;
        let next = end.next_multiple_of(4);
        rest = after.get(next..).unwrap_or_default();
        if !matches!(state, VALID | REPLACED) {
            continue;
        }
        let name: Vec<u16> = name
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes(*c))
            .take_while(|&c| c != 0)
            .collect();
        let mut variable = Variable {
            start: *header.first_chunk().unwrap(),
            name: String::from_utf16_lossy(&name),
            vendor: guid(&header[44..]),
            data: data.to_vec(),
        };
        variable.start[2] = VALID;
        // After an interrupted change there can be two. The new one counts.
        let old = found
            .iter()
            .position(|v| v.is(variable.vendor, &variable.name));
        match old {
            Some(old) if state == VALID => found[old] = variable,
            Some(_) => (),
            None => found.push(variable),
        }
    }
    Ok(found)
}

fn write(file: &mut [u8], variables: &[Variable]) -> Result<()> {
    let mut area = Vec::new();
    for variable in variables {
        let name: Vec<u8> = variable
            .name
            .encode_utf16()
            .chain([0])
            .flat_map(u16::to_le_bytes)
            .collect();
        area.extend(variable.start);
        area.extend((name.len() as u32).to_le_bytes());
        area.extend((variable.data.len() as u32).to_le_bytes());
        area.extend(<[u8; 16]>::from(variable.vendor));
        area.extend(name);
        area.extend(&variable.data);
        area.resize(area.len().next_multiple_of(4), 0xff);
    }
    let store = store(file)?;
    ensure!(area.len() <= store.len(), "the UEFI variables are full");
    let store = &mut file[store];
    store.fill(0xff);
    store[..area.len()].copy_from_slice(&area);
    Ok(())
}

/// How much space old values may take. The firmware needs 33 KiB of free space.
const OLD_VALUES: usize = 64 << 10;

/// Remove the old values of variables if there are many. Returns whether that
/// changed anything.
///
/// The firmware only marks a value as old when it writes a new one. Without
/// enough free space, it writes the whole store again when it starts, byte by
/// byte. That took 44 seconds, about every 30th time that Windows started.
pub fn tidy(file: &mut Vec<u8>) -> Result<bool> {
    let variables = parse(file)?;
    let mut tidied = file.clone();
    write(&mut tidied, &variables)?;
    ensure!(parse(&tidied)? == variables, "the variables have changed");
    let used = |file: &[u8]| -> Result<usize> {
        let last = file[store(file)?].iter().rposition(|&byte| byte != 0xff);
        Ok(last.map_or(0, |at| at + 1))
    };
    let changed = used(file)? > used(&tidied)? + OLD_VALUES;
    if changed {
        *file = tidied;
    }
    Ok(changed)
}

/// Whether the firmware checks signatures with these variables.
pub fn is_on(file: &[u8]) -> Result<bool> {
    let variables = parse(file)?;
    let get = |vendor, name| variables.iter().find(|v| v.is(vendor, name));
    let has_key = get(GLOBAL, PLATFORM_KEY).is_some_and(|key| !key.data.is_empty());
    // The firmware turns it on by itself when there is a key.
    let is_off = get(SWITCH, SWITCH_NAME).is_some_and(|switch| switch.data == [0]);
    Ok(has_key && !is_off)
}

/// Turn Secure Boot on or off. Returns whether that changed anything.
pub fn switch(file: &mut [u8], on: bool, windows: bool) -> Result<bool> {
    if is_on(file)? == on {
        return Ok(false);
    }
    let mut variables = parse(file)?;
    if on && !variables.iter().any(|v| v.is(GLOBAL, PLATFORM_KEY)) {
        for (vendor, name, data) in microsoft(windows)? {
            if !variables.iter().any(|v| v.is(vendor, name)) {
                let attributes = NON_VOLATILE | BOOT | RUNTIME | SIGNED;
                variables.push(Variable::new(vendor, name, attributes, data));
            }
        }
    }
    let value = vec![on.into()];
    match variables.iter_mut().find(|v| v.is(SWITCH, SWITCH_NAME)) {
        Some(switch) => switch.data = value,
        None => {
            let attributes = NON_VOLATILE | BOOT;
            variables.push(Variable::new(SWITCH, SWITCH_NAME, attributes, value));
        }
    }
    write(file, &variables)?;
    Ok(true)
}

/// The keys that Hyper-V gives to its VMs. Linux distributions have their boot
/// loaders signed with another key of Microsoft than Windows. A Windows guest
/// does not get it, because BitLocker then trusts Secure Boot less.
fn microsoft(windows: bool) -> Result<Vec<(Guid, &'static str, Vec<u8>)>> {
    use hyperv_secure_boot_templates::x64;
    let template = match windows {
        true => x64::microsoft_windows(),
        false => x64::microsoft_uefi_ca(),
    };
    let template = hyperv_uefi_custom_vars_json::parse_template_json(template.json.as_bytes())
        .map_err(|error| anyhow!("read Microsoft's keys: {error}"))?;
    let keys = template.signatures().context("no keys")?;
    let lists = |signatures: &[Signature]| signatures.iter().flat_map(list).collect();
    Ok(vec![
        (GLOBAL, PLATFORM_KEY, list(&keys.pk)),
        (GLOBAL, "KEK", lists(&keys.kek)),
        (IMAGE_SECURITY, "db", lists(&keys.db)),
        (IMAGE_SECURITY, "dbx", lists(&keys.dbx)),
    ])
}

/// As the UEFI specification wants it. All signatures of a list have the same
/// size.
fn list(signature: &Signature) -> Vec<u8> {
    let list = |kind: Guid, signatures: &[&[u8]]| {
        let size = 16 + signatures[0].len();
        let mut list = <[u8; 16]>::from(kind).to_vec();
        for field in [28 + size * signatures.len(), 0, size] {
            list.extend((field as u32).to_le_bytes());
        }
        for signature in signatures {
            list.extend(<[u8; 16]>::from(MICROSOFT));
            list.extend(*signature);
        }
        list
    };
    match signature {
        Signature::X509(certs) => certs.iter().flat_map(|c| list(X509, &[&c.0])).collect(),
        Signature::Sha256(hashes) if hashes.is_empty() => Vec::new(),
        Signature::Sha256(hashes) => {
            let hashes: Vec<&[u8]> = hashes.iter().map(|h| h.0.as_slice()).collect();
            list(SHA256, &hashes)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const EMPTY: &[u8] = include_bytes!("../firmware/vars.fd");

    fn variable(name: &str, data: &[u8]) -> Variable {
        Variable::new(GLOBAL, name, NON_VOLATILE | BOOT | RUNTIME, data.to_vec())
    }

    #[test]
    fn keys_join_the_other_variables() -> Result<()> {
        for windows in [false, true] {
            let mut file = EMPTY.to_vec();
            assert_eq!(parse(&file)?, []);
            assert!(!is_on(&file)?);
            assert!(!switch(&mut file, false, windows)?);
            assert!(file == EMPTY);
            // Values of odd lengths need padding.
            let own = [
                variable("Boot0000", b"loader"),
                variable("BootOrder", &[0, 0, 1]),
                variable("Lang", b""),
            ];
            write(&mut file, &own)?;
            assert_eq!(parse(&file)?, own);
            assert!(switch(&mut file, true, windows)?);
            assert!(is_on(&file)?);
            let with_keys = parse(&file)?;
            assert_eq!(with_keys[..3], own);
            let names: Vec<_> = with_keys[3..].iter().map(|v| v.name.as_str()).collect();
            assert_eq!(names, ["PK", "KEK", "db", "dbx", SWITCH_NAME]);
            for key in &with_keys[3..7] {
                assert_eq!(key.start[4], 0x27);
                assert_eq!(key.start[16..32], TIME);
                // OVMF refuses larger ones.
                assert!(key.data.len() < 0x8400 - 100, "{}", key.data.len());
            }
            // Nothing outside the store has changed.
            let store = store(&file)?;
            assert!(file[..store.start] == EMPTY[..store.start]);
            assert!(file[store.end..] == EMPTY[store.end..]);

            let before = file.clone();
            assert!(!switch(&mut file, true, windows)?);
            assert!(switch(&mut file, false, windows)?);
            assert!(!is_on(&file)?);
            assert_eq!(parse(&file)?[..7], with_keys[..7]);
            assert!(switch(&mut file, true, windows)?);
            assert!(file == before);
        }
        Ok(())
    }

    /// Two variables as OVMF has written them, with the end of the first one
    /// not aligned.
    #[test]
    fn variables_look_like_the_firmware_writes_them() -> Result<()> {
        #[rustfmt::skip]
        let written = [
            // PlatformLang
            0xaa, 0x55, 0x3f, 0, 7, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
            0, 0, 0, 0, 0, 0, 0, 0, 0, 26, 0, 0, 0, 3, 0, 0, 0, 0x61, 0xdf, 0xe4, 0x8b, 0xca, 0x93,
            0xd2, 0x11, 0xaa, 0x0d, 0, 0xe0, 0x98, 3, 0x2b, 0x8c, b'P', 0, b'l', 0, b'a', 0, b't', 0,
            b'f', 0, b'o', 0, b'r', 0, b'm', 0, b'L', 0, b'a', 0, b'n', 0, b'g', 0, 0, 0, b'e', b'n',
            0, 0xff, 0xff, 0xff,
            // Lang
            0xaa, 0x55, 0x3f, 0, 7, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
            0, 0, 0, 0, 0, 0, 0, 0, 0, 10, 0, 0, 0, 4, 0, 0, 0, 0x61, 0xdf, 0xe4, 0x8b, 0xca, 0x93,
            0xd2, 0x11, 0xaa, 0x0d, 0, 0xe0, 0x98, 3, 0x2b, 0x8c, b'L', 0, b'a', 0, b'n', 0, b'g', 0,
            0, 0, b'e', b'n', b'g', 0, 0xff, 0xff,
        ];
        let mut file = EMPTY.to_vec();
        let start = store(&file)?.start;
        file[start..start + written.len()].copy_from_slice(&written);
        let variables = [
            variable("PlatformLang", b"en\0"),
            variable("Lang", b"eng\0"),
        ];
        assert_eq!(parse(&file)?, variables);
        let mut own = EMPTY.to_vec();
        write(&mut own, &variables)?;
        assert!(own == file);
        Ok(())
    }

    #[test]
    fn only_windows_trusts_nothing_but_windows() -> Result<()> {
        let certificates = |windows, name: &str| -> Result<Vec<Vec<u8>>> {
            let keys = microsoft(windows)?;
            let mut lists = &keys.iter().find(|k| k.1 == name).unwrap().2[..];
            let mut found = Vec::new();
            while !lists.is_empty() {
                let long = |at: usize| u32::from_le_bytes(lists[at..at + 4].try_into().unwrap());
                let (size, signature) = (long(16) as usize, long(24) as usize);
                assert_eq!(long(20), 0);
                assert_eq!((size - 28) % signature, 0);
                let kind = guid(&lists[..16]);
                for one in lists[28..size].chunks(signature) {
                    assert_eq!(guid(&one[..16]), MICROSOFT);
                    assert_eq!(one.len() == 48, kind == SHA256);
                    found.push(one[16..].to_vec());
                }
                lists = &lists[size..];
            }
            Ok(found)
        };
        let names = |windows| -> Result<Vec<bool>> {
            let all = certificates(windows, "db")?.concat();
            let has = |name: &[u8]| all.windows(name.len()).any(|w| w == name);
            Ok(vec![
                has(b"Microsoft Windows Production PCA 2011"),
                has(b"Windows UEFI CA 2023"),
                has(b"Microsoft Corporation UEFI CA 2011"),
                has(b"Microsoft UEFI CA 2023"),
            ])
        };
        assert_eq!(names(true)?, [true, true, false, false]);
        assert_eq!(names(false)?, [false, false, true, true]);
        for windows in [false, true] {
            assert_eq!(certificates(windows, "PK")?.len(), 1);
            assert_eq!(certificates(windows, "KEK")?.len(), 2);
            assert!(certificates(windows, "dbx")?.len() > 400);
        }
        Ok(())
    }

    #[test]
    fn keys_of_the_user_stay() -> Result<()> {
        let mut file = EMPTY.to_vec();
        let own = Variable::new(GLOBAL, PLATFORM_KEY, 0x27, b"own key".to_vec());
        let off = Variable::new(SWITCH, SWITCH_NAME, 3, vec![0]);
        write(&mut file, &[own.clone(), off])?;
        assert!(!is_on(&file)?);
        assert!(switch(&mut file, true, true)?);
        assert!(is_on(&file)?);
        let found = parse(&file)?;
        assert_eq!((found.len(), &found[0]), (2, &own));
        // Without the platform key, the other keys stay as they are.
        let own = Variable::new(IMAGE_SECURITY, "db", 0x27, b"own loader".to_vec());
        write(&mut file, std::slice::from_ref(&own))?;
        assert!(switch(&mut file, true, false)?);
        let found = parse(&file)?;
        assert_eq!((found.len(), &found[0]), (5, &own));
        Ok(())
    }

    #[test]
    fn only_old_values_are_removed() -> Result<()> {
        let mut file = EMPTY.to_vec();
        let owned = Variable::new(GLOBAL, PLATFORM_KEY, 0x27, b"own key".to_vec());
        let mut all = vec![owned.clone()];
        all.extend((0..200u8).map(|i| variable("ConOut", &[i; 501])));
        let last = variable("Lang", b"en");
        all.push(last.clone());
        write(&mut file, &all)?;
        // The firmware has replaced all values of this variable but one.
        let area = store(&file)?;
        let at = |i: usize| {
            let own = (HEADER + 6 + 7usize).next_multiple_of(4);
            area.start + own + i * (HEADER + 14 + 501usize).next_multiple_of(4)
        };
        for i in 0..199 {
            file[at(i) + 2] = 0x3c;
        }
        let wanted = [owned, variable("ConOut", &[199; 501]), last];
        assert_eq!(parse(&file)?, wanted);
        assert!(tidy(&mut file)?);
        assert_eq!(parse(&file)?, wanted);
        assert!(file[area.start + 1000..area.end].iter().all(|&b| b == 0xff));
        assert!(file[..area.start] == EMPTY[..area.start]);
        assert!(file[area.end..] == EMPTY[area.end..]);
        // A few old ones do no harm, and neither do many that are in use.
        assert!(!tidy(&mut file)?);
        let used: Vec<_> = (0..200u8)
            .map(|i| variable(&format!("Boot{i:04}"), &[i; 501]))
            .collect();
        write(&mut file, &used)?;
        assert!(!tidy(&mut file)?);
        assert_eq!(parse(&file)?, used);
        assert!(tidy(&mut vec![0; VARS]).is_err());
        Ok(())
    }

    #[test]
    fn interrupted_changes_are_understood() -> Result<()> {
        let mut file = EMPTY.to_vec();
        let start = store(&file)?.start;
        let all = [
            variable("A", b"old!"),
            variable("A", b"new!"),
            variable("B", b"gone"),
        ];
        write(&mut file, &all)?;
        let size = HEADER + 4 + 4;
        let mut with = |states: [u8; 3]| {
            for (i, state) in states.into_iter().enumerate() {
                file[start + i * size + 2] = state;
            }
            let found = parse(&file).unwrap();
            let text = |v: &Variable| format!("{}={}", v.name, str::from_utf8(&v.data).unwrap());
            found.iter().map(text).collect::<Vec<_>>()
        };
        assert_eq!(with([0x3e, 0x7f, 0x3c]), ["A=old!"]);
        assert_eq!(with([0x3e, 0x3f, 0x3d]), ["A=new!"]);
        assert_eq!(with([0x3c, 0x3f, 0x3f]), ["A=new!", "B=gone"]);
        // The next variable directly follows a header that was never completed.
        write(&mut file, &all[1..])?;
        let area = start..start + 1000;
        file.copy_within(area.clone(), start + HEADER);
        file[area.start + 2] = 0xff;
        let names: Vec<_> = parse(&file)?.into_iter().map(|v| v.name).collect();
        assert_eq!(names, ["A", "B"]);
        Ok(())
    }

    #[test]
    fn unusable_stores_are_reported() -> Result<()> {
        let mut file = EMPTY.to_vec();
        let store = store(&file)?;
        let fill = |size: usize| [variable("Large", &vec![1; size])];
        write(&mut file, &fill(store.len() - 1000))?;
        let full = file.clone();
        assert!(switch(&mut file, true, true).is_err());
        assert!(file == full);
        assert!(write(&mut file, &fill(store.len())).is_err());
        file[store.start + 40..store.start + 44].copy_from_slice(&0x7fff_0000u32.to_le_bytes());
        assert!(is_on(&file).is_err());
        for bad in [vec![0; VARS], EMPTY[1..].to_vec(), Vec::new()] {
            assert!(is_on(&bad).is_err() && switch(&mut bad.clone(), true, true).is_err());
        }
        Ok(())
    }
}
