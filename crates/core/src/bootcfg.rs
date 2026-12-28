//! Finds the kernel, initrd and arguments that a boot menu would start. Reads
//! Boot Loader Specification entries and the static parts of a `grub.cfg`. It
//! never runs GRUB scripts. All input comes from an untrusted disk or ISO.
use anyhow::{Context, Result};
use std::collections::HashMap;

/// The few file operations needed to look for a boot menu.
pub trait BootFs {
    /// Read a whole file of at most `cap` bytes. A missing path is `None`.
    fn read(&self, path: &str, cap: usize) -> Result<Option<Vec<u8>>>;
    /// Whether the path is a file with contents.
    fn is_file(&self, path: &str) -> Result<bool>;
    /// Names of the files in a directory. A missing directory is empty.
    fn list(&self, dir: &str) -> Result<Vec<String>>;
}

/// Paths are absolute on the volume that holds the menu.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BootEntry {
    pub id: String,
    pub title: String,
    pub version: String,
    pub kernel: String,
    pub initrds: Vec<String>,
    pub args: String,
}

type Env = HashMap<String, String>;
const MAX_CONFIG: usize = 1 << 20;
const MAX_ENTRIES: usize = 512;

fn text(fs: &impl BootFs, path: &str) -> Result<Option<String>> {
    let data = fs
        .read(path, MAX_CONFIG)
        .with_context(|| format!("read boot menu {path}"))?;
    Ok(data.map(|d| String::from_utf8_lossy(&d).into_owned()))
}

/// The entry that starts a live session. An ISO lists it first, while its
/// default can be a media check that BlueVM has already done.
pub fn media(fs: &impl BootFs) -> Result<Option<BootEntry>> {
    let mut entries = loader_entries(fs, "", &Env::new())?;
    entries.sort_by(|a, b| a.id.cmp(&b.id));
    for path in [
        "/boot/grub/grub.cfg",
        "/boot/grub2/grub.cfg",
        "/EFI/BOOT/grub.cfg",
    ] {
        if let Some(cfg) = text(fs, path)? {
            entries.extend(grub(&cfg, &Env::new()));
        }
    }
    entries.retain(|e| !e.args.split_whitespace().any(|a| a == "rd.live.check"));
    first_usable(fs, entries)
}

/// The entry an installed system would boot, from the volume holding `/boot`.
/// That volume can be the root or a separate partition.
pub fn installed(fs: &impl BootFs) -> Result<Option<BootEntry>> {
    for prefix in ["", "/boot"] {
        let mut env = Env::new();
        for dir in ["grub", "grub2"] {
            if let Some(block) = text(fs, &format!("{prefix}/{dir}/grubenv"))? {
                env.extend(grubenv(&block));
            }
        }
        // A saved entry inside a submenu is written as "menu>entry".
        let saved = env.get("saved_entry").cloned().unwrap_or_default();
        let saved = saved.rsplit('>').next().unwrap_or_default();
        let is_saved = |e: &BootEntry| !saved.is_empty() && (e.id == saved || e.title == saved);

        let mut entries = loader_entries(fs, prefix, &env)?;
        // Newest first. A rescue entry is version 0 and sorts last.
        entries.sort_by_key(|e| {
            std::cmp::Reverse(version_key(if e.version.is_empty() {
                &e.id
            } else {
                &e.version
            }))
        });
        for dir in ["grub", "grub2"] {
            if let Some(cfg) = text(fs, &format!("{prefix}/{dir}/grub.cfg"))? {
                entries.extend(grub(&cfg, &env));
            }
        }
        // Stable, so the order above decides between the other entries.
        entries.sort_by_key(|e| !is_saved(e));
        if let Some(entry) = first_usable(fs, entries)? {
            return Ok(Some(entry));
        }
    }
    Ok(None)
}

fn first_usable(fs: &impl BootFs, entries: Vec<BootEntry>) -> Result<Option<BootEntry>> {
    'entries: for mut entry in entries {
        if entry.initrds.is_empty() || !fs.is_file(&entry.kernel)? {
            continue;
        }
        for path in &entry.initrds {
            if !fs.is_file(path)? {
                continue 'entries;
            }
        }
        entry.args = clean_args(&entry.args);
        return Ok(Some(entry));
    }
    Ok(None)
}

/// Compare numeric components so 6.10 wins over 6.9 and -101 over -99.
pub fn version_key(s: &str) -> Vec<u32> {
    s.split(|c: char| !c.is_ascii_digit())
        .filter_map(|n| n.parse().ok())
        .collect()
}

/// Drop arguments that hide the boot log or belong to a BIOS video mode.
fn clean_args(args: &str) -> String {
    let mut quoted = false;
    let mut words = vec![String::new()];
    for c in args.chars() {
        // The kernel also keeps spaces inside double quotes.
        quoted ^= c == '"';
        if c.is_whitespace() && !quoted {
            words.push(String::new());
        } else if !c.is_control() {
            words.last_mut().unwrap().push(c);
        }
    }
    words.retain(|w| {
        !matches!(w.as_str(), "" | "quiet" | "rhgb" | "splash") && !w.starts_with("vga=")
    });
    // These separate arguments for an installed system or init.
    while words.last().is_some_and(|w| w == "--" || w == "---") {
        words.pop();
    }
    words.join(" ")
}

fn loader_entries(fs: &impl BootFs, prefix: &str, env: &Env) -> Result<Vec<BootEntry>> {
    let dir = format!("{prefix}/loader/entries");
    let mut entries = Vec::new();
    for name in fs.list(&dir)?.into_iter().take(MAX_ENTRIES) {
        if let Some(id) = name.strip_suffix(".conf")
            && !id.starts_with('.')
            && let Some(conf) = text(fs, &format!("{dir}/{name}"))?
            && let Some(entry) = loader_entry(id, &conf, env)
        {
            entries.push(entry);
        }
    }
    Ok(entries)
}

/// Parse one Type 1 entry. Entries that only start an EFI program are skipped.
fn loader_entry(id: &str, conf: &str, env: &Env) -> Option<BootEntry> {
    let mut entry = BootEntry {
        id: id.into(),
        ..Default::default()
    };
    for line in conf.lines() {
        let line = line.trim();
        let Some((key, value)) = line.split_once([' ', '\t']) else {
            continue;
        };
        let value = expand(value.trim(), env);
        match key {
            "title" => entry.title = value,
            "version" => entry.version = value,
            "linux" => entry.kernel = path(&value),
            "initrd" => entry.initrds.extend(value.split_whitespace().map(path)),
            "options" => {
                entry.args.push(' ');
                entry.args.push_str(&value);
            }
            _ => (),
        }
    }
    entry.args = entry.args.trim().to_owned();
    (!entry.kernel.is_empty()).then_some(entry)
}

/// Remove a GRUB device such as `($root)`. The menu's own volume is assumed.
fn path(s: &str) -> String {
    match s.strip_prefix('(').and_then(|s| s.split_once(')')) {
        Some((_, path)) => path.into(),
        None => s.into(),
    }
}

fn grubenv(block: &str) -> Env {
    block
        .lines()
        .filter(|l| !l.starts_with('#'))
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| (k.to_owned(), v.replace("\\\\", "\\")))
        .collect()
}

/// Take a variable name after `$`. Returns the name and the rest.
fn variable(s: &str) -> Option<(&str, &str)> {
    if let Some(s) = s.strip_prefix('{') {
        return s.split_once('}');
    }
    let end = s
        .find(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .unwrap_or(s.len());
    (end != 0).then(|| s.split_at(end))
}

/// Unset variables are empty, as in GRUB. Values are not expanded again.
fn expand(s: &str, env: &Env) -> String {
    let mut out = String::new();
    let mut rest = s;
    while let Some((before, after)) = rest.split_once('$') {
        out.push_str(before);
        if let Some((name, after)) = variable(after) {
            out.push_str(env.get(name).map_or("", String::as_str));
            rest = after;
        } else {
            out.push('$');
            rest = after;
        }
    }
    out + rest
}

/// Split one line into statements of words, following GRUB's quoting.
fn statements(line: &str, env: &Env) -> Vec<Vec<String>> {
    let mut all = vec![Vec::new()];
    let mut word: Option<String> = None;
    let mut rest = line;
    let mut quoted = false;
    while let Some(c) = rest.chars().next() {
        rest = &rest[c.len_utf8()..];
        match c {
            '"' => {
                quoted = !quoted;
                word.get_or_insert_default();
            }
            '\\' => {
                if let Some(c) = rest.chars().next() {
                    rest = &rest[c.len_utf8()..];
                    let word = word.get_or_insert_default();
                    // Inside quotes, only these characters can be escaped.
                    if quoted && !matches!(c, '"' | '\\' | '$') {
                        word.push('\\');
                    }
                    word.push(c);
                }
            }
            '$' => {
                if let Some((name, after)) = variable(rest) {
                    rest = after;
                    let value = env.get(name).map_or("", String::as_str);
                    // An empty value outside quotes adds no word.
                    if quoted || !value.is_empty() {
                        word.get_or_insert_default().push_str(value);
                    }
                } else {
                    word.get_or_insert_default().push('$');
                }
            }
            '\'' if !quoted => {
                let (text, after) = rest.split_once('\'').unwrap_or((rest, ""));
                word.get_or_insert_default().push_str(text);
                rest = after;
            }
            '#' if !quoted && word.is_none() => break,
            ';' if !quoted => {
                all.last_mut().unwrap().extend(word.take());
                all.push(Vec::new());
            }
            c if c.is_whitespace() && !quoted => all.last_mut().unwrap().extend(word.take()),
            c => word.get_or_insert_default().push(c),
        }
    }
    all.last_mut().unwrap().extend(word);
    all
}

/// Collect menu entries in file order, including those inside submenus.
fn grub(cfg: &str, env: &Env) -> Vec<BootEntry> {
    let mut env = env.clone();
    // Generated menus use this for `--id` when GRUB supports it.
    env.insert("menuentry_id_option".into(), "--id".into());
    let mut entries: Vec<BootEntry> = Vec::new();
    let mut open = false;
    let mut conditions = 0usize;
    // A trailing backslash joins lines.
    for line in cfg.replace("\\\r\n", " ").replace("\\\n", " ").lines() {
        for words in statements(line, &env) {
            let skip = words
                .iter()
                .take_while(|w| matches!(w.as_str(), "then" | "else" | "do" | "{"))
                .count();
            let Some((command, words)) = words[skip..].split_first() else {
                continue;
            };
            match command.as_str() {
                "if" => conditions += 1,
                "fi" => conditions = conditions.saturating_sub(1),
                // Conditions are not evaluated, so what they set is unknown.
                "set" if conditions == 0 => {
                    if let Some((k, v)) = words.first().and_then(|w| w.split_once('=')) {
                        env.insert(k.into(), v.into());
                    }
                }
                "submenu" => open = false,
                "menuentry" => {
                    if entries.len() == MAX_ENTRIES {
                        return entries;
                    }
                    entries.push(menu_entry(words));
                    open = true;
                }
                "linux" | "linuxefi" | "linux16" if open => {
                    let entry = entries.last_mut().unwrap();
                    // An entry can hold one line per platform. Use the first.
                    if entry.kernel.is_empty()
                        && let Some((kernel, args)) = words.split_first()
                    {
                        entry.kernel = path(kernel);
                        entry.args = args
                            .iter()
                            .map(|a| match a.contains(char::is_whitespace) {
                                true => format!("\"{}\"", a.replace('"', "")),
                                false => a.clone(),
                            })
                            .collect::<Vec<_>>()
                            .join(" ");
                    }
                }
                "initrd" | "initrdefi" | "initrd16" if open => {
                    let entry = entries.last_mut().unwrap();
                    if entry.initrds.is_empty() {
                        entry.initrds = words.iter().map(|w| path(w)).collect();
                    }
                }
                _ => (),
            }
        }
    }
    entries.retain(|e| !e.kernel.is_empty());
    entries
}

fn menu_entry(words: &[String]) -> BootEntry {
    let mut entry = BootEntry::default();
    let mut words = words.iter();
    while let Some(word) = words.next() {
        match word.as_str() {
            "--id" => entry.id = words.next().cloned().unwrap_or_default(),
            "--class" | "--users" | "--hotkey" | "--source" => {
                words.next();
            }
            "{" => break,
            w if w.starts_with("--") => {
                if let Some(id) = w.strip_prefix("--id=") {
                    entry.id = id.into();
                }
            }
            w if entry.title.is_empty() => entry.title = w.into(),
            _ => (),
        }
    }
    entry
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    struct Files(BTreeMap<String, String>);
    impl Files {
        fn new(files: &[(&str, &str)]) -> Self {
            Self(
                files
                    .iter()
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect(),
            )
        }
    }
    impl BootFs for Files {
        fn read(&self, path: &str, cap: usize) -> Result<Option<Vec<u8>>> {
            let data = self.0.get(path).map(|s| s.clone().into_bytes());
            anyhow::ensure!(data.as_ref().is_none_or(|d| d.len() <= cap), "too large");
            Ok(data)
        }
        fn is_file(&self, path: &str) -> Result<bool> {
            Ok(self.0.contains_key(path))
        }
        fn list(&self, dir: &str) -> Result<Vec<String>> {
            Ok(self
                .0
                .keys()
                .filter_map(|k| k.strip_prefix(dir)?.strip_prefix('/'))
                .filter(|k| !k.contains('/'))
                .map(str::to_owned)
                .collect())
        }
    }

    fn check_media(files: &[(&str, &str)], kernel: &str, initrd: &str, args: &str) {
        let entry = media(&Files::new(files)).unwrap().unwrap();
        assert_eq!(entry.kernel, kernel);
        assert_eq!(entry.initrds, [initrd]);
        assert_eq!(entry.args, args);
    }

    // The menus below are shortened copies from the published images.
    #[test]
    fn fedora_media_skips_the_check_and_device_prefix() {
        let cfg = r#"
set default="1"
if [ "$grub_platform" == "efi" ]; then
	function load_video {
		insmod efi_gop
	}
	set basicgfx="nomodeset"
else
	set basicgfx="nomodeset vga=791"
fi
search --file --set=root /boot/0x5b67ceb6
menuentry "Start Fedora-Workstation-Live" --class fedora --class os {
	linux ($root)/boot/x86_64/loader/linux quiet rhgb  root=live:CDLABEL=Fedora-WS-Live-45 rd.live.image
	initrd ($root)/boot/x86_64/loader/initrd
}
menuentry "Test this media & start Fedora-Workstation-Live" --class fedora {
	linux ($root)/boot/x86_64/loader/linux quiet rhgb  root=live:CDLABEL=Fedora-WS-Live-45 rd.live.image rd.live.check
	initrd ($root)/boot/x86_64/loader/initrd
}
"#;
        let kernel = "/boot/x86_64/loader/linux";
        let initrd = "/boot/x86_64/loader/initrd";
        let args = "root=live:CDLABEL=Fedora-WS-Live-45 rd.live.image";
        let files = [
            ("/boot/grub2/grub.cfg", cfg),
            (kernel, "k"),
            (initrd, "i"),
            (
                "/EFI/BOOT/grub.cfg",
                "configfile ($root)/boot/grub2/grub.cfg",
            ),
        ];
        check_media(&files, kernel, initrd, args);
        // The order of the two entries does not matter.
        let (start, test) = cfg.split_at(cfg.find("menuentry \"Test").unwrap());
        let (head, start) = start.split_at(start.find("menuentry").unwrap());
        let swapped = format!("{head}{test}{start}");
        check_media(
            &[("/boot/grub2/grub.cfg", &swapped), files[1], files[2]],
            kernel,
            initrd,
            args,
        );
        // Entries whose files are missing cannot be started.
        assert_eq!(media(&Files::new(&files[..2])).unwrap(), None);
        assert_eq!(media(&Files::new(&[])).unwrap(), None);
    }

    #[test]
    fn mint_opensuse_and_debian_media() {
        check_media(
            &[
                (
                    "/boot/grub/grub.cfg",
                    "menuentry \"Start Linux Mint 27\" --class linuxmint {\n\tset gfxpayload=keep\n\tlinux\t/casper/vmlinuz  boot=casper uuid=6e72 username=mint iso-scan/filename=${iso_path} quiet splash --\n\tinitrd\t/casper/initrd.lz\n}",
                ),
                ("/boot/grub/loopback.cfg", "source /boot/grub/grub.cfg"),
                ("/casper/vmlinuz", "k"),
                ("/casper/initrd.lz", "i"),
            ],
            "/casper/vmlinuz",
            "/casper/initrd.lz",
            "boot=casper uuid=6e72 username=mint iso-scan/filename=",
        );
        // openSUSE sets isoboot only when GRUB boots the ISO from a file.
        check_media(
            &[
                (
                    "/boot/grub2/grub.cfg",
                    "submenu \"Bootable snapshot $snapshot_num\" {\n menuentry \"If OK, run snapper rollback and reboot.\" { true; }\n}\nif [ -n \"${iso_path}\" ]; then\n isoboot=\"iso-scan/filename=${iso_path}\"\n set isoboot=\"iso-scan/filename=${iso_path}\"\nfi\nmenuentry \"openSUSE Tumbleweed GNOME Live\" --class os --unrestricted {\n linux ($root)/k ${extra_cmdline} ${isoboot} splash=silent quiet  root=live:CDLABEL=openSUSE rd.live.image\n initrd ($root)/i\n}",
                ),
                ("/k", "k"),
                ("/i", "i"),
            ],
            "/k",
            "/i",
            "splash=silent root=live:CDLABEL=openSUSE rd.live.image",
        );
        check_media(
            &[
                (
                    "/boot/grub/grub.cfg",
                    "if background_image /isolinux/splash.png; then set color_normal=light-gray/black; else set x=y; fi\nmenuentry --hotkey=g 'Graphical install' {\n linux /k vga=788 --- quiet\n initrd /i\n}",
                ),
                ("/k", "k"),
                ("/i", "i"),
            ],
            "/k",
            "/i",
            "",
        );
    }

    #[test]
    fn arch_media_uses_loader_entries() {
        let linux = "title    Arch Linux install medium (x86_64, UEFI)\nsort-key 01\nlinux    /arch/vmlinuz-linux\ninitrd   /arch/initramfs-linux.img\noptions  archisobasedir=arch archisosearchuuid=2026-12-01-16-10-24-00 \n";
        check_media(
            &[
                (
                    "/loader/entries/03-archiso-memtest86+x64.conf",
                    "title Memtest86+\nefi /boot/memtest86+/memtest86x64.efi\narchitecture x64\n",
                ),
                (
                    "/loader/entries/02-archiso-speech-linux.conf",
                    &linux.replace("-00 ", "-00 accessibility=on"),
                ),
                ("/loader/entries/01-archiso-linux.conf", linux),
                ("/arch/vmlinuz-linux", "k"),
                ("/arch/initramfs-linux.img", "i"),
            ],
            "/arch/vmlinuz-linux",
            "/arch/initramfs-linux.img",
            "archisobasedir=arch archisosearchuuid=2026-12-01-16-10-24-00",
        );
    }

    const MACHINE: &str = "4f1d9a2be0c84d0c9a3a5d0e7b1c2d3e";

    fn fedora_boot(prefix: &str, saved: &str) -> Files {
        let mut files = BTreeMap::new();
        for (version, title) in [
            ("6.19.9-300.fc45.x86_64", "Fedora Linux (6.19.9) 45"),
            ("6.19.10-300.fc45.x86_64", "Fedora Linux (6.19.10) 45"),
            (
                "0-rescue-4f1d9a2be0c84d0c9a3a5d0e7b1c2d3e",
                "Fedora Linux (0-rescue) 45",
            ),
        ] {
            files.insert(
                format!("{prefix}/loader/entries/{MACHINE}-{version}.conf"),
                format!(
                    "title {title}\nversion {version}\nlinux {prefix}/vmlinuz-{version}\ninitrd {prefix}/initramfs-{version}.img $tuned_initrd\noptions root=UUID=ab-cd ro rootflags=subvol=root rhgb quiet $tuned_params\ngrub_users $grub_users\ngrub_class fedora\n"
                ),
            );
            files.insert(format!("{prefix}/vmlinuz-{version}"), "k".into());
            files.insert(format!("{prefix}/initramfs-{version}.img"), "i".into());
        }
        files.insert(
            format!("{prefix}/grub2/grubenv"),
            format!("# GRUB Environment Block\n{saved}\nboot_success=0\n######"),
        );
        files.insert(
            format!("{prefix}/grub2/grub.cfg"),
            "insmod blscfg\nblscfg\nif [ -s x ]; then\n menuentry 'UEFI Firmware Settings' $menuentry_id_option 'uefi-firmware' {\n fwsetup\n }\nfi".into(),
        );
        Files(files)
    }

    #[test]
    fn installed_fedora_with_separate_and_shared_boot() {
        for prefix in ["", "/boot"] {
            let newest = installed(&fedora_boot(prefix, "")).unwrap().unwrap();
            assert_eq!(
                newest.kernel,
                format!("{prefix}/vmlinuz-6.19.10-300.fc45.x86_64")
            );
            assert_eq!(
                newest.initrds,
                [format!("{prefix}/initramfs-6.19.10-300.fc45.x86_64.img")]
            );
            assert_eq!(newest.args, "root=UUID=ab-cd ro rootflags=subvol=root");

            // A deliberate rollback is respected, with variables from grubenv.
            let saved = format!(
                "saved_entry={MACHINE}-6.19.9-300.fc45.x86_64\ntuned_params=skew_tick=1 nohz=on"
            );
            let old = installed(&fedora_boot(prefix, &saved)).unwrap().unwrap();
            assert_eq!(old.version, "6.19.9-300.fc45.x86_64");
            assert_eq!(
                old.args,
                "root=UUID=ab-cd ro rootflags=subvol=root skew_tick=1 nohz=on"
            );

            // A saved entry can outlive its kernel. Rescue is the last resort.
            let stale = format!("saved_entry={MACHINE}-6.18.1-300.fc45.x86_64");
            let mut fs = fedora_boot(prefix, &stale);
            let version = |fs: &Files| installed(fs).unwrap().map(|e| e.version);
            assert_eq!(version(&fs).unwrap(), "6.19.10-300.fc45.x86_64");
            fs.0.retain(|k, _| !k.contains("vmlinuz-6"));
            assert!(version(&fs).unwrap().starts_with("0-rescue"));
            fs.0.retain(|k, _| !k.contains("vmlinuz"));
            assert_eq!(version(&fs), None);
        }
    }

    #[test]
    fn installed_grub_menu() {
        let cfg = r#"
if [ -s $prefix/grubenv ]; then
  set have_grubenv=true
  load_env
fi
if [ "${next_entry}" ] ; then
   set default="${next_entry}"
else
   set default="0"
fi
if [ x"${feature_menuentry_id}" = xy ]; then
  menuentry_id_option="--id"
else
  menuentry_id_option=""
fi
menuentry 'Arch Linux' --class arch --class os $menuentry_id_option 'gnulinux-simple-ab' {
	load_video
	if [ x$grub_platform = xxen ]; then insmod xzio; fi
	echo	'Loading Linux linux ...'
	linux	/vmlinuz-linux root=UUID=ab rw  loglevel=3 quiet dyndbg="file drivers/usb/* +p" $vt_handoff
	initrd	/intel-ucode.img /initramfs-linux.img
}
submenu 'Advanced options for Arch Linux' $menuentry_id_option 'gnulinux-advanced-ab' {
	menuentry 'Arch Linux, with Linux linux-lts' --class arch $menuentry_id_option 'gnulinux-lts-ab' {
		linux	/vmlinuz-linux-lts root=UUID=ab rw
		initrd	/initramfs-linux-lts.img
	}
}
"#;
        let mut fs = Files::new(&[
            ("/grub/grub.cfg", cfg),
            ("/vmlinuz-linux", "k"),
            ("/intel-ucode.img", "u"),
            ("/initramfs-linux.img", "i"),
            ("/vmlinuz-linux-lts", "k"),
            ("/initramfs-linux-lts.img", "i"),
        ]);
        let entry = installed(&fs).unwrap().unwrap();
        assert_eq!(
            (entry.id.as_str(), entry.title.as_str()),
            ("gnulinux-simple-ab", "Arch Linux")
        );
        assert_eq!(entry.kernel, "/vmlinuz-linux");
        assert_eq!(entry.initrds, ["/intel-ucode.img", "/initramfs-linux.img"]);
        assert_eq!(
            entry.args,
            "root=UUID=ab rw loglevel=3 \"dyndbg=file drivers/usb/* +p\""
        );
        for saved in [
            "gnulinux-advanced-ab>gnulinux-lts-ab",
            "Arch Linux, with Linux linux-lts",
        ] {
            fs.0.insert("/grub/grubenv".into(), format!("saved_entry={saved}\n"));
            let entry = installed(&fs).unwrap().unwrap();
            assert_eq!(entry.kernel, "/vmlinuz-linux-lts");
        }
    }

    #[test]
    fn quoting_and_expansion() {
        let env = Env::from([("a".into(), "1 2".into()), ("b_c".into(), "x".into())]);
        assert_eq!(expand("$a-${b_c}$missing$", &env), "1 2-x$");
        assert_eq!(expand("${unclosed", &env), "${unclosed");
        let words = |s: &str| statements(s, &env).concat();
        assert_eq!(
            words(r#"a "b $a" 'c $a' d\ e"#),
            ["a", "b 1 2", "c $a", "d e"]
        );
        assert_eq!(words(r#"$none "" x"y"z "\$a \n""#), ["", "xyz", r"$a \n"]);
        assert_eq!(words("a # b"), ["a"]);
        assert_eq!(words("a#b"), ["a#b"]);
        assert_eq!(statements("a;b c", &env), [vec!["a"], vec!["b", "c"]]);
        assert_eq!(
            clean_args("a=\"b  c\" quiet\0 --- vga=791 --"),
            "a=\"b  c\""
        );
        assert!(version_key("6.10.0-9-amd64") > version_key("6.9.0-10-amd64"));
        assert!(version_key("7.0.0-103-generic") > version_key("7.0.0-98-generic"));
    }

    #[test]
    fn malformed_menus_do_not_panic() {
        let seeds = [
            "menuentry 'x' --id {\nlinux ($root/k \"a\ninitrd (\n}",
            "menuentry\nlinux\ninitrd\nset\nset =\nset a\nsubmenu\nfi\nfi\n}",
            "linux /k\ninitrd /i",
            "title\nlinux\ninitrd \noptions ${",
            "menuentry é'ü${ö}\\",
            "# \\\n;;;;{ { then else if",
        ];
        for seed in seeds {
            // Every prefix also covers cuts inside quotes and variables.
            for end in (0..=seed.len()).filter(|&i| seed.is_char_boundary(i)) {
                let part = &seed[..end];
                for entry in grub(part, &Env::new()) {
                    assert!(!entry.kernel.is_empty());
                }
                let _ = loader_entry("x", part, &Env::new());
                let _ = grubenv(part);
            }
        }
        let many = "menuentry a {\nlinux /k\n}\n".repeat(MAX_ENTRIES * 2);
        assert_eq!(grub(&many, &Env::new()).len(), MAX_ENTRIES);
        let large = "#".repeat(MAX_CONFIG + 1);
        assert!(media(&Files::new(&[("/boot/grub/grub.cfg", &large)])).is_err());
    }
}
