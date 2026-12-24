//! Menus of the Syslinux family: ISOLINUX on installation media, and EXTLINUX
//! on disks.
use super::{BootEntry, BootFs, MAX_ENTRIES, MAX_FILES, text};
use anyhow::Result;

pub const MEDIA: [&str; 6] = [
    "/isolinux/isolinux.cfg",
    "/boot/isolinux/isolinux.cfg",
    "/isolinux.cfg",
    "/syslinux/syslinux.cfg",
    "/boot/syslinux/syslinux.cfg",
    "/syslinux.cfg",
];
/// Relative to the folder that holds the kernels.
pub const INSTALLED: [&str; 3] = [
    "/extlinux.conf",
    "/extlinux/extlinux.conf",
    "/syslinux/syslinux.cfg",
];

/// The entries of a menu, with its default entry first. Without a menu, there
/// are none.
pub fn menu(fs: &impl BootFs, path: &str) -> Result<Vec<BootEntry>> {
    let Some(cfg) = text(fs, path)? else {
        return Ok(Vec::new());
    };
    let mut menu = Menu {
        fs,
        dir: path.rsplit_once('/').map_or("", |(dir, _)| dir),
        entries: Vec::new(),
        default: String::new(),
        args: String::new(),
        files: 1,
        open: vec![path.into()],
    };
    menu.run(&cfg);
    let Menu {
        mut entries,
        default,
        ..
    } = menu;
    entries.retain(|e| !e.kernel.is_empty());
    entries.sort_by_key(|e| !e.id.eq_ignore_ascii_case(&default));
    Ok(entries)
}

struct Menu<'a, F> {
    fs: &'a F,
    /// Other files are relative to the folder of the menu.
    dir: &'a str,
    entries: Vec<BootEntry>,
    default: String,
    /// Arguments for entries without their own.
    args: String,
    files: usize,
    /// The files being read, each included by the one before it.
    open: Vec<String>,
}

impl<F: BootFs> Menu<'_, F> {
    fn path(&self, name: &str) -> String {
        match name.starts_with('/') {
            true => name.into(),
            false => format!("{}/{}", self.dir, name.trim_start_matches("./")),
        }
    }

    fn run(&mut self, cfg: &str) {
        for line in cfg.lines() {
            let (mut key, mut value) = split(line);
            // `MENU` can come before some of the words below.
            let in_menu = key.eq_ignore_ascii_case("menu");
            if in_menu {
                (key, value) = split(value);
            }
            match (key.to_ascii_lowercase().as_str(), in_menu) {
                ("include", _) => {
                    let name = value.split_whitespace().next().unwrap_or_default();
                    self.include(&self.path(name));
                }
                ("label", false) => {
                    if self.entries.len() == MAX_ENTRIES {
                        return;
                    }
                    self.entries.push(BootEntry {
                        id: value.into(),
                        title: value.into(),
                        args: self.args.clone(),
                        ..Default::default()
                    });
                }
                ("label", true) => {
                    if let Some(entry) = self.entries.last_mut() {
                        // A caret marks the key that selects the entry.
                        entry.title = value.replace('^', "");
                    }
                }
                ("default", false) => self.default = value.into(),
                ("default", true) => {
                    if let Some(entry) = self.entries.last() {
                        self.default = entry.id.clone();
                    }
                }
                ("kernel" | "linux", false) => {
                    let kernel = self.path(value);
                    if let Some(entry) = self.entries.last_mut() {
                        entry.kernel = kernel;
                    }
                }
                ("initrd", false) => self.initrds(value),
                ("append", false) => {
                    // A single dash means no arguments at all.
                    let value = if value == "-" { "" } else { value };
                    let mut args = Vec::new();
                    for word in value.split_whitespace() {
                        match word.strip_prefix("initrd=") {
                            Some(names) if !self.entries.is_empty() => self.initrds(names),
                            _ => args.push(word),
                        }
                    }
                    let args = args.join(" ");
                    match self.entries.last_mut() {
                        Some(entry) => entry.args = args,
                        None => self.args = args,
                    }
                }
                _ => (),
            }
        }
    }

    fn initrds(&mut self, names: &str) {
        let paths = names
            .split([',', ' ', '\t'])
            .filter(|name| !name.is_empty())
            .map(|name| self.path(name))
            .collect();
        if let Some(entry) = self.entries.last_mut() {
            entry.initrds = paths;
        }
    }

    fn include(&mut self, path: &str) {
        if self.files == MAX_FILES || self.open.iter().any(|open| open == path) {
            return;
        }
        self.files += 1;
        match text(self.fs, path) {
            Ok(Some(cfg)) => {
                self.open.push(path.into());
                self.run(&cfg);
                self.open.pop();
            }
            Ok(None) => (),
            Err(error) => tracing::warn!("skipping a part of the boot menu: {error:#}"),
        }
    }
}

/// The first word of a line and the rest.
fn split(line: &str) -> (&str, &str) {
    let line = line.trim();
    let (key, value) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
    (key, value.trim())
}

#[cfg(test)]
mod tests {
    use super::super::{installed, media, tests::Files};
    use super::*;

    // The menus below are shortened copies from the published images.
    const MX_GRUB: &str = r#"
if [ -s $prefix/config/defaults.cfg ]; then
source $prefix/config/defaults.cfg
fi
set default=linux
menuentry " MX-25.4 fluxbox x64 (sysvinit)" "$kernel" "$initrd" "$kopts" --id=linux {
kernel="$2"
initrd="$3"
shift 3
linux /antiX/${kernel} quiet splasht nosplash $@ init=/lib/sysvinit/init
initrd /antiX/${initrd}.gz
}
"#;
    const MX_ISOLINUX: &str = "UI gfxboot gfx-cpio readme.msg
timeout 600
default live
MENU TITLE Welcome to MX-25.4_fluxbox_x64 (Infinity)

LABEL live
    MENU LABEL  MX-25.4_fluxbox_x64 (December 13, 2026) (sysvinit)
    KERNEL /antiX/vmlinuz
    APPEND quiet splasht nosplash init=/lib/sysvinit/init
    INITRD /antiX/initrd.gz

LABEL systemd
    MENU LABEL  MX-25.4_fluxbox_x64 (December 13, 2026) (systemd)
    KERNEL /antiX/vmlinuz
    APPEND quiet splasht nosplash init=/lib/systemd/systemd
    INITRD /antiX/initrd.gz

LABEL checkmedia
\tMENU LABEL  Check_integrity_of_the_live_media
\tCONFIG /boot/syslinux/checkmedia.cfg

LABEL harddisk
    COM32 chain.c32
    APPEND hd0

LABEL memtest
    KERNEL /boot/memtest
";

    #[test]
    fn mx_media_starts_systemd_and_finds_its_disk() {
        let mut fs = Files::new(&[
            ("/boot/grub/grub.cfg", MX_GRUB),
            (
                "/boot/grub/config/defaults.cfg",
                "set_default_entry\nset_kopts",
            ),
            ("/boot/isolinux/isolinux.cfg", MX_ISOLINUX),
            ("/antiX/vmlinuz", "k"),
            ("/antiX/initrd.gz", "i"),
            ("/boot/memtest", "m"),
        ]);
        let entry = media(&fs).unwrap().unwrap();
        assert_eq!(entry.id, "systemd");
        assert_eq!(entry.kernel, "/antiX/vmlinuz");
        assert_eq!(entry.initrds, ["/antiX/initrd.gz"]);
        assert_eq!(
            entry.args,
            "splasht nosplash init=/lib/systemd/systemd from=all"
        );
        // antiX has no systemd.
        let only = MX_ISOLINUX.split("LABEL systemd").next().unwrap();
        fs.0.insert("/boot/isolinux/isolinux.cfg".into(), only.into());
        let entry = media(&fs).unwrap().unwrap();
        assert_eq!(entry.id, "live");
        assert!(entry.args.ends_with("init=/lib/sysvinit/init from=all"));
    }

    #[test]
    fn grub_comes_before_syslinux_on_media() {
        let entry = media(&Files::new(&[
            (
                "/boot/grub/grub.cfg",
                "menuentry \"Linux lts\" {\nlinux\t/boot/vmlinuz-lts modules=loop,squashfs quiet\ninitrd\t/boot/initramfs-lts\n}",
            ),
            (
                "/boot/syslinux/syslinux.cfg",
                "DEFAULT lts\nLABEL lts\nKERNEL /boot/vmlinuz-lts\nINITRD /boot/initramfs-lts\nFDTDIR /boot/dtbs-lts\nAPPEND modules=other quiet\n",
            ),
            ("/boot/vmlinuz-lts", "k"),
            ("/boot/initramfs-lts", "i"),
        ]))
        .unwrap()
        .unwrap();
        assert_eq!(entry.args, "modules=loop,squashfs");
    }

    #[test]
    fn installed_extlinux_follows_its_default() {
        let cfg = "DEFAULT menu.c32
PROMPT 0
MENU TITLE Alpine/Linux Boot Menu
APPEND shared
LABEL virt
  MENU LABEL Linux ^virt
  LINUX vmlinuz-virt
  INITRD intel-ucode.img,initramfs-virt
LABEL lts
  MENU DEFAULT
  MENU LABEL Linux lts
  LINUX ./vmlinuz-lts
  APPEND initrd=initramfs-lts root=UUID=ab modules=sd-mod,ext4 quiet
MENU INCLUDE more.conf
";
        let mut fs = Files::new(&[
            ("/extlinux.conf", cfg),
            (
                "/more.conf",
                "LABEL edge\nLINUX vmlinuz-edge\nINITRD e\nAPPEND -\nINCLUDE more.conf\n",
            ),
            ("/vmlinuz-virt", "k"),
            ("/vmlinuz-lts", "k"),
            ("/vmlinuz-edge", "k"),
            ("/intel-ucode.img", "u"),
            ("/initramfs-virt", "i"),
            ("/initramfs-lts", "i"),
            ("/e", "i"),
        ]);
        let entry = installed(&fs).unwrap().unwrap();
        assert_eq!(
            (entry.id.as_str(), entry.title.as_str()),
            ("lts", "Linux lts")
        );
        assert_eq!(entry.kernel, "/vmlinuz-lts");
        assert_eq!(entry.initrds, ["/initramfs-lts"]);
        assert_eq!(entry.args, "root=UUID=ab modules=sd-mod,ext4");

        fs.0.remove("/vmlinuz-lts");
        let entry = installed(&fs).unwrap().unwrap();
        assert_eq!(entry.title, "Linux virt");
        assert_eq!(entry.initrds, ["/intel-ucode.img", "/initramfs-virt"]);
        assert_eq!(entry.args, "shared");

        // The included file ends although it includes itself.
        fs.0.remove("/vmlinuz-virt");
        let entry = installed(&fs).unwrap().unwrap();
        assert_eq!((entry.id.as_str(), entry.args.as_str()), ("edge", ""));

        let nested = fs.0.keys().map(|k| (format!("/boot{k}"), "x".to_owned()));
        let mut nested = Files(nested.collect());
        let cfg = "LABEL a\nKERNEL ../vmlinuz-edge\nLABEL b\nKERNEL /boot/vmlinuz-edge\nINITRD ../e\nINITRD /boot/e";
        nested
            .0
            .insert("/boot/extlinux/extlinux.conf".into(), cfg.into());
        assert_eq!(installed(&nested).unwrap().unwrap().id, "b");
    }

    #[test]
    fn malformed_menus_do_not_panic() {
        for cfg in [
            "label\nkernel\ninitrd ,\nappend initrd=\nmenu\nmenu label\nmenu default",
            "append initrd=x -\ninitrd a\nkernel b\ninclude\nmenu include\ndefault",
            "\u{a0}LABEL é\nKERNEL ü\0",
        ] {
            for end in (0..=cfg.len()).filter(|&i| cfg.is_char_boundary(i)) {
                menu(&Files::new(&[("/s", &cfg[..end])]), "/s").unwrap();
            }
        }
        let many = "label a\nkernel k\n".repeat(MAX_ENTRIES * 2);
        let entries = menu(&Files::new(&[("/s", &many)]), "/s").unwrap();
        assert_eq!(entries.len(), MAX_ENTRIES);
    }
}
