//! Menus of the Limine boot loader.
use super::{BootEntry, BootFs, Env, MAX_ENTRIES, expand, text};
use anyhow::Result;

/// Relative to the folder that holds the kernels.
pub const INSTALLED: [&str; 2] = ["/limine/limine.conf", "/limine.conf"];

/// The entries of a menu that start Linux, with its default entry first.
/// Without a menu, there are none.
pub fn menu(fs: &impl BootFs, path: &str) -> Result<Vec<BootEntry>> {
    Ok(text(fs, path)?.map_or_else(Vec::new, |cfg| parse(&cfg)))
}

struct Item {
    /// The names of its folders and its own.
    names: Vec<String>,
    /// Shows its own entries from the start.
    expanded: bool,
    /// Whether the menu shows it from the start.
    visible: bool,
    linux: bool,
    hidden: bool,
    entry: BootEntry,
}

fn parse(cfg: &str) -> Vec<BootEntry> {
    let mut macros = Env::from([("ARCH".into(), "x86-64".into())]);
    let mut items: Vec<Item> = Vec::new();
    // The folders around the present entry, as positions in `items`.
    let mut open: Vec<usize> = Vec::new();
    let mut default = String::from("1");
    for line in cfg.lines().map(str::trim) {
        if line.starts_with('#') {
            continue;
        }
        if let Some((name, value)) = line.strip_prefix("${").and_then(|l| l.split_once("}=")) {
            macros.insert(name.into(), value.into());
            continue;
        }
        if line.starts_with('/') {
            if items.len() == MAX_ENTRIES {
                break;
            }
            let title = line.trim_start_matches('/');
            let depth = line.len() - title.len();
            open.truncate(depth - 1);
            let parent = open.last().map(|&i| &items[i]);
            let name = title.strip_prefix('+').unwrap_or(title).trim();
            let mut names = parent.map_or_else(Vec::new, |p| p.names.clone());
            names.push(name.to_owned());
            items.push(Item {
                expanded: title.starts_with('+'),
                visible: parent.is_none_or(|p| p.visible && p.expanded),
                linux: false,
                hidden: false,
                entry: BootEntry {
                    id: names.join("/"),
                    title: name.to_owned(),
                    ..Default::default()
                },
                names,
            });
            open.push(items.len() - 1);
            continue;
        }
        let line = expand(line, &macros);
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let (key, value) = (key.trim().to_ascii_lowercase(), value.trim());
        let Some(item) = items.last_mut() else {
            if key == "default_entry" {
                default = value.into();
            }
            continue;
        };
        match key.as_str() {
            "protocol" => item.linux = value.eq_ignore_ascii_case("linux"),
            "path" | "kernel_path" => item.entry.kernel = file(value),
            "module_path" => item.entry.initrds.push(file(value)),
            "cmdline" | "kernel_cmdline" => item.entry.args = value.into(),
            "if_fw_type" => item.hidden = !value.eq_ignore_ascii_case("bios"),
            _ => (),
        }
    }
    items.retain(|item| !item.hidden);
    // Either a position in the menu, counted from 1, or the names on the way.
    let chosen = match default.parse::<usize>() {
        Ok(n) => {
            let mut visible = items.iter().filter(|item| item.visible);
            visible.nth(n.saturating_sub(1)).map(|i| i.entry.id.clone())
        }
        Err(_) => Some(default),
    };
    let mut entries: Vec<_> = items
        .into_iter()
        .filter(|item| item.linux && !item.entry.kernel.is_empty())
        .map(|item| item.entry)
        .collect();
    entries.sort_by_key(|e| Some(&e.id) != chosen.as_ref());
    entries
}

/// The path in `boot():/path#hash`. The drive is assumed to be the one with the
/// menu, and the file is looked up there anyway.
fn file(value: &str) -> String {
    let path = value.split_once("):").map_or(value, |(_, path)| path);
    let end = path.rfind('#').filter(|&i| {
        let hash = &path[i + 1..];
        matches!(hash.len(), 64 | 128 | 256) && hash.bytes().all(|b| b.is_ascii_hexdigit())
    });
    path[..end.unwrap_or(path.len())].into()
}

#[cfg(test)]
mod tests {
    use super::super::{installed, tests::Files};
    use super::*;

    const MACHINE: &str = "4f1d9a2be0c84d0c9a3a5d0e7b1c2d3e";

    fn conf(default: &str) -> String {
        let hash = "0f".repeat(64);
        format!(
            "timeout: 5
{default}
# A theme
${{ROOT}}=root=UUID=ab rw
/+CachyOS
comment: machine-id={MACHINE}
    //linux-cachyos
    comment: 7.0.3-2
    protocol: linux
    module_path: boot():/{MACHINE}/linux-cachyos/amd-ucode.img
    module_path: boot():/{MACHINE}/linux-cachyos/initramfs-linux-cachyos#{hash}
    path: boot():/{MACHINE}/linux-cachyos/vmlinuz-linux-cachyos#{hash}
    kernel_cmdline: quiet ${{ROOT}} rootflags=subvol=/@ splash

    //linux-cachyos-lts
    PROTOCOL: linux
    KERNEL_PATH: boot(1):/lts/vmlinuz
    MODULE_PATH: boot(1):/lts/initramfs
    CMDLINE: ${{ROOT}}
    //Snapshots
        ///Yesterday
        protocol: linux
        path: boot():/old/vmlinuz
        module_path: boot():/old/initramfs
/EFI fallback
protocol: efi
if_fw_type: UEFI
path: boot():/EFI/BOOT/BOOTX64.EFI
"
        )
    }

    fn files(prefix: &str, default: &str) -> Files {
        let menu = conf(default);
        let mut files = Files::new(&[]);
        for (path, data) in [
            ("/limine.conf", menu.as_str()),
            (
                &format!("/{MACHINE}/linux-cachyos/vmlinuz-linux-cachyos"),
                "k",
            ),
            (
                &format!("/{MACHINE}/linux-cachyos/initramfs-linux-cachyos"),
                "i",
            ),
            (&format!("/{MACHINE}/linux-cachyos/amd-ucode.img"), "u"),
            ("/lts/vmlinuz", "k"),
            ("/lts/initramfs", "i"),
            ("/old/vmlinuz", "k"),
            ("/old/initramfs", "i"),
        ] {
            files.0.insert(format!("{prefix}{path}"), data.into());
        }
        files
    }

    #[test]
    fn installed_cachyos_follows_its_default() {
        let entry = installed(&files("", "default_entry: 2")).unwrap().unwrap();
        assert_eq!(entry.id, "CachyOS/linux-cachyos");
        assert_eq!(
            entry.kernel,
            format!("/{MACHINE}/linux-cachyos/vmlinuz-linux-cachyos")
        );
        assert_eq!(entry.initrds.len(), 2);
        assert!(entry.initrds[0].ends_with("/amd-ucode.img"));
        assert!(entry.initrds[1].ends_with("/initramfs-linux-cachyos"));
        assert_eq!(entry.args, "root=UUID=ab rw rootflags=subvol=/@");
        for (default, title) in [
            // A folder cannot start, so the first entry does.
            ("", "linux-cachyos"),
            ("default_entry: 1", "linux-cachyos"),
            ("default_entry: 3", "linux-cachyos-lts"),
            // The folder of snapshots is closed, so nothing is in 5.
            ("default_entry: 5", "linux-cachyos"),
            (
                "default_entry: CachyOS/linux-cachyos-lts",
                "linux-cachyos-lts",
            ),
            ("default_entry: CachyOS/Snapshots/Yesterday", "Yesterday"),
            ("default_entry: none", "linux-cachyos"),
        ] {
            let entry = installed(&files("", default)).unwrap().unwrap();
            assert_eq!(entry.title, title, "{default}");
        }
    }

    #[test]
    fn paths_lose_their_drive_and_hash() {
        let hash = "a".repeat(128);
        for (value, path) in [
            ("boot():/vmlinuz", "/vmlinuz"),
            ("$guid(1-2):/a b#c", "/a b#c"),
            (&format!("boot(2):/k#{hash}"), "/k"),
            ("/plain", "/plain"),
            ("#", "#"),
            ("", ""),
        ] {
            assert_eq!(file(value), path);
        }
    }

    #[test]
    fn malformed_menus_do_not_panic() {
        let cfg = conf("default_entry: 0") + "////\n/\n//é\n: \n:\n${a}=${a}\npath: ${a}ü):#";
        for end in (0..=cfg.len()).filter(|&i| cfg.is_char_boundary(i)) {
            parse(&cfg[..end]);
        }
        let many = "/a\nprotocol: linux\npath: k\n".repeat(MAX_ENTRIES * 2);
        assert_eq!(parse(&many).len(), MAX_ENTRIES);
    }
}
