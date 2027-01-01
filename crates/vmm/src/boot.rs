//! Direct Linux boot. Both media readers operate on the already locked files.
use crate::{
    machine::*,
    partition::{partitions, u32_at},
    tables,
    volume::{BootVolume, Kind, Volume},
};
use anyhow::{Context, Result, bail, ensure};
use bluevm_core::{
    Disk, DisplayMode, InstallerId,
    bootcfg::{self, BootEntry, BootFs, version_key},
    iso::{Iso, MAX_BOOT_FILE},
};
use ext4_view::Ext4;
use std::{fs::File, sync::Arc};

pub struct Boot {
    pub kernel: Vec<u8>,
    pub initrd: Vec<u8>,
    pub args: String,
    pub installer: InstallerId,
}
impl Boot {
    fn from_entry(fs: &impl BootFs, entry: BootEntry, installer: InstallerId) -> Result<Self> {
        let get = |path: &str| {
            fs.read(path, MAX_BOOT_FILE)?
                .with_context(|| format!("missing boot file {path}"))
        };
        // Linux unpacks concatenated archives in order. Microcode comes first.
        let mut initrd = Vec::new();
        for path in &entry.initrds {
            initrd.resize(initrd.len().next_multiple_of(4), 0);
            initrd.extend(get(path)?);
            ensure!(initrd.len() <= MAX_BOOT_FILE, "initrd too large");
        }
        tracing::info!(kernel=%entry.kernel, title=%entry.title, "selected boot entry");
        Ok(Self {
            kernel: get(&entry.kernel)?,
            initrd,
            args: entry.args,
            installer,
        })
    }
}
pub fn live(file: &File, installer: InstallerId) -> Result<Boot> {
    let iso = Iso::open(file)?;
    let (kernel, initrd, args) = match installer {
        InstallerId::Debian => (
            "LIVE/VMLINUZ",
            "LIVE/INITRD.IMG",
            "boot=live components live-media=/dev/vdb noeject",
        ),
        InstallerId::Ubuntu => (
            "CASPER/VMLINUZ",
            "CASPER/INITRD",
            "boot=casper live-media=/dev/vdb noprompt fsck.mode=skip systemd.condition_needs_update=0",
        ),
        InstallerId::Fedora => (
            "boot/x86_64/loader/linux",
            "boot/x86_64/loader/initrd",
            "root=live:CDLABEL=Fedora-WS-Live-45 rd.live.image",
        ),
        InstallerId::Other => {
            let entry =
                bootcfg::media(&iso)?.context("no Linux kernel and initrd in the ISO boot menu")?;
            return Boot::from_entry(&iso, entry, installer);
        }
    };
    let mut initrd = iso.require(initrd)?;
    if installer == InstallerId::Ubuntu {
        append_live_helpers(&mut initrd);
    }
    Ok(Boot {
        installer,
        kernel: iso.require(kernel)?,
        initrd,
        args: args.into(),
    })
}
/// Files added to the Ubuntu live session: path, mode, contents.
const LIVE_HELPERS: [(&str, u32, &str); 7] = [
    ("bluevm", 0o040755, ""),
    ("conf/conf.d/bluevm", 0o100644, include_str!("live/conf.sh")),
    (
        "scripts/init-bottom/bluevm",
        0o100755,
        include_str!("live/init-bottom.sh"),
    ),
    (
        "bluevm/mount.squashfs",
        0o100755,
        include_str!("live/mount.squashfs"),
    ),
    (
        "bluevm/unattended-upgrades",
        0o100755,
        include_str!("live/unattended-upgrades"),
    ),
    (
        "bluevm/install.service",
        0o100644,
        include_str!("live/install.service"),
    ),
    (
        "bluevm/install.py",
        0o100644,
        include_str!("live/install.py"),
    ),
];
/// Appends a `newc` cpio archive, which the kernel unpacks over the ISO's own.
fn append_live_helpers(initrd: &mut Vec<u8>) {
    let trailer = ("TRAILER!!!", 0, "");
    for (i, (name, mode, data)) in LIVE_HELPERS.into_iter().chain([trailer]).enumerate() {
        initrd.resize(initrd.len().next_multiple_of(4), 0);
        let header = [
            i as u32 + 1, // inode
            mode,
            0, // uid
            0, // gid
            1, // links
            0, // mtime
            data.len() as u32,
            0, // device
            0,
            0, // rdevice
            0,
            name.len() as u32 + 1,
            0, // checksum, unused by newc
        ];
        initrd.extend_from_slice(b"070701");
        for field in header {
            initrd.extend_from_slice(format!("{field:08x}").as_bytes());
        }
        initrd.extend_from_slice(name.as_bytes());
        initrd.push(0);
        initrd.resize(initrd.len().next_multiple_of(4), 0);
        initrd.extend_from_slice(data.as_bytes());
    }
    initrd.resize(initrd.len().next_multiple_of(4), 0);
}
fn os_id(release: &str) -> Option<&str> {
    release.lines().find_map(|line| {
        line.strip_prefix("ID=")
            .map(|v| v.trim().trim_matches(['\'', '"']))
    })
}

fn matches_guest(fs: &Ext4, installer: InstallerId) -> Result<bool> {
    let release = "/etc/os-release";
    if fs.exists(release)? {
        ensure!(
            fs.metadata(release)?.len() <= 64 * 1024,
            "oversized os-release"
        );
        let contents = fs.read_to_string(release)?;
        if let Some(id) = os_id(&contents) {
            let expected = match installer {
                InstallerId::Debian => "debian",
                InstallerId::Ubuntu => "ubuntu",
                InstallerId::Fedora | InstallerId::Other => return Ok(false),
            };
            if matches!(id, "debian" | "ubuntu") {
                ensure!(
                    id == expected,
                    "Installed {id} root does not match the configured {expected} image"
                );
                return Ok(true);
            }
            return Ok(false);
        }
    }
    // Preserve older Debian disks. Ubuntu also ships debian_version.
    Ok(installer == InstallerId::Debian && fs.exists("/etc/debian_version")?)
}

fn pair_versions(kernel: &str, initrd: &str) -> bool {
    let k = kernel.rsplit('/').next().unwrap().strip_prefix("vmlinuz-");
    let i = initrd
        .rsplit('/')
        .next()
        .unwrap()
        .strip_prefix("initrd.img-");
    k == i
}

fn boot_pair(fs: &Ext4) -> Result<(String, String)> {
    // Respect the distribution's active links, including deliberate rollbacks.
    for dir in ["", "/boot"] {
        let k = format!("{dir}/vmlinuz");
        let i = format!("{dir}/initrd.img");
        if fs.exists(&k)? && fs.exists(&i)? {
            let kernel = fs.canonicalize(&k)?;
            let initrd = fs.canonicalize(&i)?;
            if pair_versions(kernel.to_str()?, initrd.to_str()?) {
                return Ok((k, i));
            }
        }
    }
    let mut best = None;
    for entry in fs.read_dir("/boot")? {
        let entry = entry?;
        let name = entry.file_name();
        let Ok(name) = name.as_str() else { continue };
        let Some(version) = name.strip_prefix("vmlinuz-") else {
            continue;
        };
        if !version.starts_with(|c: char| c.is_ascii_digit()) || version.ends_with(".old") {
            continue;
        }
        let initrd = format!("/boot/initrd.img-{version}");
        let kernel = format!("/boot/{name}");
        let key = version_key(version);
        if fs.exists(&initrd)?
            && fs.exists(&kernel)?
            && best.as_ref().is_none_or(|(previous, _, _)| key > *previous)
        {
            best = Some((key, kernel, initrd));
        }
    }
    best.map(|(_, k, i)| (k, i)).context(
        "missing matching kernel and initrd on the ext4 root, and no other volume has a boot menu that BlueVM can use",
    )
}

pub enum Installed {
    System(Boot),
    /// What is on a partitioned disk instead of a system BlueVM can start.
    Missing(Option<String>),
}

/// Start what a boot menu on this volume names. Installers write the menu last,
/// which rules out unfinished systems.
fn from_menu(volume: &Volume, kind: Kind, installer: InstallerId) -> Result<Option<Boot>> {
    for fs in volume.trees(kind)? {
        if let Some(mut entry) = bootcfg::installed(&fs)? {
            entry.args = without_scaling(entry.args);
            return Boot::from_entry(&fs, entry, installer).map(Some);
        }
    }
    Ok(None)
}

/// A volume can be damaged in ways that its reader did not expect.
fn guard<T>(read: impl FnOnce() -> Result<T>) -> Result<T> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(read))
        .unwrap_or_else(|_| bail!("the reader stopped unexpectedly"))
}

/// Whether legacy BIOS firmware finds a bootable MBR (and for Windows, an
/// active partition with a bootable VBR).
pub fn has_bios_loader(disk: &Arc<Disk>, windows: bool) -> Result<bool> {
    let mut mbr = [0u8; 512];
    disk.read_at(0, &mut mbr)?;
    if mbr[510..512] != [0x55, 0xaa] || mbr[..440].iter().all(|&b| b == 0) {
        return Ok(false);
    }
    if !windows {
        return Ok(true);
    }
    let capacity = disk.capacity();
    for entry in mbr[446..510].as_chunks::<16>().0 {
        let status = entry[0];
        let lba = u64::from(u32::from_le_bytes(entry[8..12].try_into().unwrap()));
        let len = u32::from_le_bytes(entry[12..16].try_into().unwrap());
        if status == 0x80 && lba > 0 && len > 0 {
            let offset = lba.saturating_mul(512);
            if offset.saturating_add(512) <= capacity {
                let mut vbr = [0u8; 512];
                disk.read_at(offset, &mut vbr)?;
                if vbr[510..512] == [0x55, 0xaa] {
                    return Ok(true);
                }
            }
        }
    }
    Ok(false)
}

/// Whether UEFI firmware finds a boot loader on this disk. Its installer writes
/// one, and until then the ISO has to start.
pub fn has_efi_loader(disk: &Arc<Disk>) -> Result<bool> {
    let loader = |name: &String| name.to_ascii_lowercase().ends_with(".efi");
    for partition in partitions(disk)? {
        let volume = Volume::new(disk, &partition);
        if volume.kind()? != Some(Kind::Fat) {
            continue;
        }
        let found = guard(|| {
            for fs in volume.trees(Kind::Fat)? {
                for vendor in fs.list("/EFI")? {
                    if fs.list(&format!("/EFI/{vendor}"))?.iter().any(loader) {
                        return Ok(true);
                    }
                }
            }
            Ok(false)
        });
        match found {
            Ok(true) => return Ok(true),
            Ok(false) => (),
            Err(e) => tracing::warn!("skipping {partition:?}: {e:#}"),
        }
    }
    Ok(false)
}

pub fn installed(disk: &Arc<Disk>, installer: InstallerId) -> Result<Installed> {
    let partitions = partitions(disk)?;
    let mut skipped = Vec::new();
    let mut skip = |what: String| {
        if !skipped.contains(&what) {
            skipped.push(what);
        }
    };
    let unreadable = |kind: Kind| format!("{} volume that is damaged or unsupported", kind.name());

    // Up to v0.19, BlueVM only looked at ext4 in these partitions. What it finds
    // there still comes first, so that no VM changes its kernel.
    let mut others = Vec::new();
    let mut incomplete = None;
    for partition in &partitions {
        let volume = Volume::new(disk, partition);
        let Some(kind) = volume.kind()? else {
            continue;
        };
        if kind != Kind::Ext4 || !partition.linux {
            others.push((volume, kind));
            continue;
        }
        if matches!(installer, InstallerId::Fedora | InstallerId::Other) {
            // The root can be on another volume, so trust only the menu here.
            match from_menu(&volume, kind, installer) {
                Ok(Some(boot)) => return Ok(Installed::System(boot)),
                Ok(None) => (),
                // Data volumes can use features the reader lacks. An unfinished
                // one must not keep the installer from starting again.
                Err(e) => {
                    tracing::warn!("skipping {partition:?}: {e:#}");
                    skip(unreadable(kind));
                }
            }
            continue;
        }
        let fs = volume.ext4()?;
        if matches_guest(&fs, installer)? {
            match boot_pair(&fs) {
                Ok((kernel, initrd)) => {
                    let args = format!("root=UUID={} ro rootwait", fs.uuid());
                    let fs = BootVolume(fs);
                    let get = |path: &str| {
                        fs.read(path, MAX_BOOT_FILE)?
                            .with_context(|| format!("missing {path}"))
                    };
                    return Ok(Installed::System(Boot {
                        installer,
                        kernel: get(&kernel)?,
                        initrd: get(&initrd)?,
                        args,
                    }));
                }
                Err(e) => incomplete = incomplete.or(Some(e)),
            }
        }
        // This can also be the `/boot` of a root on another volume.
        others.push((volume, kind));
    }

    for (volume, kind) in others {
        let volumes = match kind {
            Kind::Lvm => guard(|| volume.logical()),
            _ => Ok(vec![Ok(volume)]),
        };
        let volumes = volumes.unwrap_or_else(|e| vec![Err(e)]);
        for volume in volumes {
            let mut kind = kind;
            let found = volume.and_then(|volume| {
                let Some(inner) = volume.kind()? else {
                    return Ok(None);
                };
                kind = inner;
                guard(|| from_menu(&volume, kind, installer))
            });
            match (found, kind) {
                (Ok(Some(boot)), _) => return Ok(Installed::System(boot)),
                (Ok(None), Kind::Encrypted) => skip(format!("{} volume", kind.name())),
                (Ok(None), Kind::Xfs | Kind::Btrfs) => {
                    skip(format!("{} volume without a boot menu", kind.name()));
                }
                (Ok(None), _) => (),
                (Err(e), _) => {
                    tracing::warn!("skipping {} volume: {e:#}", kind.name());
                    skip(unreadable(kind));
                }
            }
        }
    }
    if let Some(e) = incomplete {
        return Err(e);
    }
    let reason = "no Linux system that BlueVM can start";
    Ok(Installed::Missing(if partitions.is_empty() {
        None
    } else if skipped.is_empty() {
        Some(format!("The virtual disk has partitions but {reason}."))
    } else {
        let found = skipped.join(" and ");
        Some(format!(
            "The virtual disk has {reason}. It contains {found}."
        ))
    }))
}
const PARAMS: u64 = 0x7000;
const KERNEL: u64 = 0x100000;
const CMD: u64 = 0x20000;

fn cmdline(installer: InstallerId, _cpus: u32, display: DisplayMode, boot_args: &str) -> String {
    // Virtio GPU requires kernel mode setting on every guest (omitting nomodeset).
    // In software framebuffer mode, Debian keeps vesafb while the others use simpledrm.
    // By default vesafb does not cache its writes at all, and then every scrolled
    // line of text takes 65 ms.
    let graphics = match (display, installer) {
        (DisplayMode::Gpu, _) => "",
        (DisplayMode::Framebuffer, InstallerId::Debian) => "nomodeset video=vesafb:mtrr:3 ",
        (DisplayMode::Framebuffer, _) => "",
    };
    // Also without folders, so that the running guest can get some later.
    let shares = format!(
        "systemd.mount-extra={}:{}:virtiofs:defaults,nofail ",
        bluevm_core::SHARE_TAG,
        bluevm_core::GUEST_SHARE_ROOT
    );
    // Linux panics if too few timer interrupts arrive within a few milliseconds,
    // which happens when the host is busy. It skips this check by itself on KVM
    // and Hyper-V.
    format!(
        "console=ttyS0,115200 earlyprintk=serial,ttyS0,115200 console=tty0 pci=conf1,nocrs no_timer_check tsc=reliable clocksource=tsc i8042.nopnp reboot=k {graphics}plymouth.enable=0 {shares}{boot_args} \0"
    )
}

pub(crate) fn base64(data: &[u8]) -> String {
    const DIGITS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for part in data.chunks(3) {
        let bits =
            part.iter().fold(0, |bits, &b| bits << 8 | u32::from(b)) << (8 * (3 - part.len()));
        for i in 0..4 {
            let digit = DIGITS[(bits >> (18 - 6 * i)) as usize & 63] as char;
            out.push(if i <= part.len() { digit } else { '=' });
        }
    }
    out
}

/// Xfce ignores the monitor's DPI, so its defaults have to name it. These lines
/// for systemd-tmpfiles put them in `/run`, where they end with this boot. What
/// the user chose in Xfce still comes first.
pub(crate) fn xfce_defaults(dpi: u32) -> String {
    // Xfce scales whole windows only by 2. The font DPI covers the rest.
    let (dpi, windows) = if dpi < 192 {
        (dpi, "")
    } else {
        (
            dpi / 2,
            r#"<property name="Gdk" type="empty"><property name="WindowScalingFactor" type="int" value="2"/></property>"#,
        )
    };
    format!(
        r#"f /run/systemd/user/xfconfd.service.d/bluevm.conf 0644 - - - [Service]\nEnvironment=XDG_CONFIG_DIRS=/run/bluevm:/etc/xdg\n
f /run/bluevm/xfce4/xfconf/xfce-perchannel-xml/xsettings.xml 0644 - - - <channel name="xsettings" version="1.0">{windows}<property name="Xft" type="empty"><property name="DPI" type="int" value="{dpi}"/></property></channel>
"#
    )
}

/// Kernel arguments that adapt the desktop to the DPI of the host's monitor.
fn scaling(dpi: u32) -> String {
    if dpi <= 96 {
        return String::new();
    }
    format!(
        "systemd.set_credential_binary=tmpfiles.extra:{} ",
        base64(xfce_defaults(dpi).as_bytes())
    )
}

/// The installers of openSUSE and MX Linux copy the arguments that they were
/// started with into the new system's menu. The DPI in them is the one of that
/// day's monitor.
fn without_scaling(args: String) -> String {
    let lines = xfce_defaults(96);
    let ours = format!(
        "systemd.set_credential_binary=tmpfiles.extra:{}",
        base64(&lines.as_bytes()[..48])
    );
    if !args.contains(&ours) {
        return args;
    }
    let others: Vec<_> = args
        .split(' ')
        .filter(|arg| !arg.starts_with(&ours))
        .collect();
    others.join(" ")
}

pub fn load(m: &Machine, boot: &Boot, display: DisplayMode, dpi: u32) -> Result<()> {
    let k = &boot.kernel;
    ensure!(
        k.len() > 0x290 && &k[0x202..0x206] == b"HdrS" && k[0x211] & 1 == 1,
        "not a Linux bzImage"
    );
    let setup = (if k[0x1f1] == 0 { 4 } else { k[0x1f1] as usize }) + 1;
    let payload = k
        .get(setup * 512..)
        .filter(|p| !p.is_empty())
        .context("truncated kernel")?;
    let low = m.ram.len.min(LOW_LIMIT);
    let top = (u32_at(k, 0x22c) as usize + 1).min(low);
    let initrd = top
        .checked_sub(boot.initrd.len())
        .context("initrd too large")?
        & !4095;
    ensure!(
        initrd > KERNEL as usize + payload.len().max(u32_at(k, 0x260) as usize),
        "insufficient boot memory"
    );
    let limit = u32_at(k, 0x238) as usize;
    let mut cmd = cmdline(boot.installer, m.cpus, display, &boot.args);
    let scaling = scaling(dpi);
    if cmd.len() + scaling.len() <= limit {
        // systemd keeps the first credential of a name.
        cmd.insert_str(0, &scaling);
    } else {
        tracing::warn!("no room for the display scaling on the kernel command line");
    }
    ensure!(cmd.len() <= limit, "kernel command line too long");
    let mut p = [0u8; 4096];
    let end = 0x202 + k[0x201] as usize;
    ensure!((0x23c..=0x290).contains(&end), "invalid setup header");
    p[0x1f1..end].copy_from_slice(&k[0x1f1..end]);
    p[0x210] = 0xff;
    p[0x211] |= 0x80;
    p[0x224..0x226].copy_from_slice(&0xfe00u16.to_le_bytes());
    for (off, v) in [
        (0x214, KERNEL as u32),
        (0x218, initrd as u32),
        (0x21c, boot.initrd.len() as u32),
        (0x228, CMD as u32),
    ] {
        p[off..off + 4].copy_from_slice(&v.to_le_bytes());
    }
    // With our non-VGA virtio GPU, Linux would keep this framebuffer as a second
    // monitor, where GNOME can put the dock. On Debian the text consoles would
    // stay on it.
    let reserve_fb = display == DisplayMode::Framebuffer;
    if reserve_fb {
        // Linux screen_info: VESA linear XRGB8888 framebuffer.
        let fb = m.ram.display;
        p[15] = 0x23;
        for (off, v) in [
            (18, fb.width),
            (20, fb.height),
            (22, 32),
            (36, fb.width * 4),
        ] {
            p[off..off + 2].copy_from_slice(&(v as u16).to_le_bytes());
        }
        p[24..28].copy_from_slice(&(FB_BASE as u32).to_le_bytes());
        p[28..32].copy_from_slice(&((fb.mapped_len / 65536) as u32).to_le_bytes());
        p[38..46].copy_from_slice(&[8, 16, 8, 8, 8, 0, 8, 24]);
    }
    let mut e820 = vec![
        (0usize, 0x9f000, 1u32),
        (0x9f000, 0x61000, 2),
        (0x100000, low - 0x100000, 1),
        (HIGH_BASE, m.ram.len - low, 1),
    ];
    if reserve_fb {
        e820.push((FB_BASE, m.ram.display.mapped_len, 2));
    }
    e820.push((crate::ioapic::BASE as usize, 0x1000, 2));
    e820.push((0xfed8_0000, 0x1000, 2));
    e820.push((0xfee0_0000, 0x1000, 2));
    for (addr, len, kind) in e820 {
        if len == 0 {
            continue;
        }
        let i = 0x2d0 + 20 * p[0x1e8] as usize;
        p[i..i + 8].copy_from_slice(&addr.to_le_bytes());
        p[i + 8..i + 16].copy_from_slice(&len.to_le_bytes());
        p[i + 16..i + 20].copy_from_slice(&kind.to_le_bytes());
        p[0x1e8] += 1;
    }
    tables::place(&m.ram, m.cpus)?;
    p[0x70..0x78].copy_from_slice(&0xe0000u64.to_le_bytes());
    m.ram.put(PARAMS, &p)?;
    m.ram.put(CMD, cmd.as_bytes())?;
    m.ram.put(KERNEL, payload)?;
    m.ram.put(initrd as u64, &boot.initrd)?;
    m.enter(KERNEL, PARAMS)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cmdline_follows_the_display_and_mounts_shares() {
        for (display, nomodeset) in [(DisplayMode::Framebuffer, true), (DisplayMode::Gpu, false)] {
            let cmd = cmdline(InstallerId::Debian, 2, display, "root=UUID=abc ro rootwait");
            assert_eq!(cmd.contains("nomodeset video=vesafb:mtrr:3 "), nomodeset);
            assert!(
                cmd.contains("systemd.mount-extra=bluevm:/mnt/shared:virtiofs:defaults,nofail ")
            );
            assert!(cmd.ends_with("root=UUID=abc ro rootwait \0"));
        }
    }

    #[test]
    fn xfce_follows_the_host_dpi() {
        for (data, text) in [("", ""), ("M", "TQ=="), ("Ma", "TWE="), ("Man", "TWFu")] {
            assert_eq!(base64(data.as_bytes()), text);
        }
        assert_eq!(scaling(0), "");
        assert_eq!(scaling(96), "");
        for (host, doubled, dpi) in [
            (120, false, 120),
            (168, false, 168),
            (192, true, 96),
            (240, true, 120),
            (288, true, 144),
        ] {
            let lines = xfce_defaults(host);
            assert!(lines.contains(&format!(r#""DPI" type="int" value="{dpi}""#)));
            assert_eq!(
                lines.contains(r#""WindowScalingFactor" type="int" value="2""#),
                doubled
            );
            // One line for each file, with the line breaks of the unit escaped.
            assert_eq!(lines.lines().count(), 2);
            assert!(lines.lines().all(|line| line.starts_with("f /run/")));
            assert!(lines.contains(r"[Service]\nEnvironment="));
            let args = scaling(host);
            // Linux accepts 2047 bytes in total.
            assert!(args.len() < 800 && args.trim_end().bytes().all(|b| b.is_ascii_graphic()));
            // A copy of it in an installed menu does not come back.
            assert_eq!(
                without_scaling(format!("root=UUID=x {args}splash=silent quiet")),
                "root=UUID=x splash=silent quiet"
            );
        }
        let own = "root=UUID=x  systemd.set_credential_binary=tmpfiles.extra:ZiAvZXRj";
        assert_eq!(without_scaling(own.into()), own);
    }

    #[test]
    fn guest_identity_and_kernel_versions() {
        assert_eq!(
            os_id("NAME=Ubuntu\nID=\"ubuntu\"\nID_LIKE=debian"),
            Some("ubuntu")
        );
        assert_eq!(os_id("ID=debian\nVERSION_ID=13"), Some("debian"));
        assert_eq!(os_id("ID_LIKE=debian"), None);
        assert!(pair_versions(
            "/boot/vmlinuz-7.0.0-30-generic",
            "/boot/initrd.img-7.0.0-30-generic"
        ));
        assert!(!pair_versions(
            "/vmlinuz-7.0.0-31-generic",
            "/boot/initrd.img-7.0.0-30-generic"
        ));
    }

    // Synthetic ISO9660 records for the two live image layouts.
    fn record(name: &str, sector: u32, len: u32) -> Vec<u8> {
        let mut rec = vec![0u8; 33 + name.len()];
        rec[0] = rec.len() as u8;
        rec[2..6].copy_from_slice(&sector.to_le_bytes());
        rec[10..14].copy_from_slice(&len.to_le_bytes());
        rec[32] = name.len() as u8;
        rec[33..].copy_from_slice(name.as_bytes());
        rec
    }

    #[test]
    fn installer_layouts_and_command_lines() -> Result<()> {
        use std::io::{Seek, SeekFrom, Write};
        for (id, dir, initrd, args) in [
            (
                InstallerId::Debian,
                "LIVE",
                "INITRD.IMG;1",
                "boot=live components live-media=/dev/vdb noeject",
            ),
            (
                InstallerId::Ubuntu,
                "CASPER",
                "INITRD.;1",
                "boot=casper live-media=/dev/vdb noprompt fsck.mode=skip systemd.condition_needs_update=0",
            ),
        ] {
            let mut f = tempfile::tempfile()?;
            let files = [record("VMLINUZ.;1", 19, 3), record(initrd, 20, 4)].concat();
            let mut root = record(dir, 18, files.len() as u32);
            root[25] = 2; // directory
            f.seek(SeekFrom::Start(16 * 2048))?;
            f.write_all(b"\x01CD001")?;
            f.seek(SeekFrom::Start(16 * 2048 + 156))?;
            f.write_all(&record("X", 17, root.len() as u32))?;
            f.seek(SeekFrom::Start(17 * 2048))?;
            f.write_all(&root)?;
            f.seek(SeekFrom::Start(18 * 2048))?;
            f.write_all(&files)?;
            f.seek(SeekFrom::Start(19 * 2048))?;
            f.write_all(b"abc")?;
            f.seek(SeekFrom::Start(20 * 2048))?;
            f.write_all(b"init")?;
            let boot = live(&f, id)?;
            assert_eq!(boot.kernel, b"abc");
            assert!(boot.initrd.starts_with(b"init"));
            assert_eq!(boot.initrd.len() > 4, id == InstallerId::Ubuntu);
            assert_eq!(boot.args, args);
            let cmd = cmdline(id, 2, DisplayMode::Framebuffer, &boot.args);
            assert_eq!(cmd.contains("nomodeset"), id == InstallerId::Debian);
            assert!(!cmdline(id, 2, DisplayMode::Gpu, &boot.args).contains("nomodeset"));
            assert!(cmd.contains("systemd.mount-extra="));
            assert!(cmd.contains(args));
            assert!(cmd.ends_with('\0'));
            assert!(
                !cmdline(id, 2, DisplayMode::Framebuffer, "root=UUID=x ro rootwait")
                    .contains("live-media=")
            );
        }
        Ok(())
    }

    #[test]
    fn live_helpers_form_a_cpio_archive() {
        // An odd length stands in for the compressed tail of the ISO's initrd.
        let mut initrd = vec![7; 5];
        append_live_helpers(&mut initrd);
        assert_eq!(initrd[..8], [7, 7, 7, 7, 7, 0, 0, 0]);
        let mut found = vec![];
        let mut at = 8;
        loop {
            assert_eq!(&initrd[at..at + 6], b"070701");
            let field = |n: usize| {
                let hex = std::str::from_utf8(&initrd[at + 6 + n * 8..at + 14 + n * 8]).unwrap();
                usize::from_str_radix(hex, 16).unwrap()
            };
            let (mode, size, name_len) = (field(1), field(6), field(11));
            let name = std::str::from_utf8(&initrd[at + 110..at + 109 + name_len]).unwrap();
            assert_eq!(initrd[at + 109 + name_len], 0);
            let data = (at + 110 + name_len).next_multiple_of(4);
            at = (data + size).next_multiple_of(4);
            if name == "TRAILER!!!" {
                break;
            }
            let text = std::str::from_utf8(&initrd[data..data + size]).unwrap();
            assert!(!text.contains('\r'), "{name} must keep Unix line endings");
            found.push((name.to_owned(), mode as u32, text.to_owned()));
        }
        assert_eq!(at, initrd.len());
        let expected = LIVE_HELPERS.map(|(n, m, d)| (n.to_owned(), m, d.to_owned()));
        assert_eq!(found, expected);
    }

    #[test]
    fn missing_systems_are_explained() -> Result<()> {
        use std::io::{Seek, SeekFrom, Write};
        const START: u64 = 2048 * 512;
        let explain = |parts: &[(u64, &[u8])], id| -> Result<Option<String>> {
            let mut f = tempfile::tempfile()?;
            f.set_len(16 << 20)?;
            for (i, (offset, magic)) in parts.iter().enumerate() {
                let start = START * (i as u64 + 1);
                f.seek(SeekFrom::Start(446 + 16 * i as u64 + 4))?;
                f.write_all(&[0x83, 0, 0, 0])?;
                f.write_all(&((start / 512) as u32).to_le_bytes())?;
                f.write_all(&2048u32.to_le_bytes())?;
                f.seek(SeekFrom::Start(510))?;
                f.write_all(&[0x55, 0xaa])?;
                f.seek(SeekFrom::Start(start + offset))?;
                f.write_all(magic)?;
            }
            match installed(&Arc::new(Disk::raw(f)?), id)? {
                Installed::Missing(reason) => Ok(reason),
                Installed::System(_) => panic!("an empty disk cannot boot"),
            }
        };
        let ext4: (u64, &[u8]) = (1080, &[0x53, 0xef]);
        for id in [InstallerId::Debian, InstallerId::Fedora, InstallerId::Other] {
            // A new disk has no partitions, so there is nothing to explain.
            assert_eq!(explain(&[], id)?, None);
            assert!(
                explain(&[(0, b"")], id)?
                    .unwrap()
                    .contains("no Linux system")
            );
            for (part, name) in [
                (
                    (0x10040, &b"_BHRfS_M"[..]),
                    "a Btrfs volume that is damaged",
                ),
                ((0, b"XFSB"), "an XFS volume that is damaged"),
                ((82, b"FAT32   "), "a FAT volume that is damaged"),
                ((512, b"LABELONE"), "an LVM volume that is damaged"),
                ((0, b"LUKS\xba\xbe"), "an encrypted volume."),
            ] {
                let reason = explain(&[part, part], id)?.unwrap();
                assert_eq!(reason.matches(name).count(), 1, "{reason}");
            }
        }
        // A damaged volume does not hide the installer from other guests.
        let both = [ext4, (0x10040, &b"_BHRfS_M"[..])];
        let reason = explain(&both, InstallerId::Other)?.unwrap();
        assert!(
            reason.contains("an ext4 volume that is damaged or unsupported and a Btrfs volume"),
            "{reason}"
        );
        assert!(explain(&both, InstallerId::Debian).is_err());
        Ok(())
    }

    #[test]
    fn custom_media_boots_its_first_entry() -> Result<()> {
        struct Media;
        impl BootFs for Media {
            fn read(&self, path: &str, _: usize) -> Result<Option<Vec<u8>>> {
                Ok(match path {
                    "/k" => Some(b"kernel".to_vec()),
                    "/ucode" => Some(vec![1; 5]),
                    "/i" => Some(vec![2; 3]),
                    _ => None,
                })
            }
            fn is_file(&self, _: &str) -> Result<bool> {
                Ok(true)
            }
            fn list(&self, _: &str) -> Result<Vec<String>> {
                Ok(vec![])
            }
        }
        let mut entry = BootEntry {
            kernel: "/k".into(),
            initrds: vec!["/ucode".into(), "/i".into()],
            args: "root=live:X".into(),
            ..Default::default()
        };
        let boot = Boot::from_entry(&Media, entry.clone(), InstallerId::Other)?;
        assert_eq!(boot.kernel, b"kernel");
        // Each archive starts on a four-byte boundary.
        assert_eq!(boot.initrd, [1, 1, 1, 1, 1, 0, 0, 0, 2, 2, 2]);
        for display in DisplayMode::ALL {
            let cmd = cmdline(boot.installer, 2, display, &boot.args);
            assert!(!cmd.contains("nomodeset") && cmd.ends_with(" root=live:X \0"));
        }
        entry.initrds.push("/gone".into());
        assert!(Boot::from_entry(&Media, entry, InstallerId::Other).is_err());
        Ok(())
    }

    #[test]
    fn detects_bios_boot_loader_on_mbr_disks() -> Result<()> {
        use std::io::{Seek, SeekFrom, Write};
        let make = |setup: fn(&mut std::fs::File) -> Result<()>| -> Result<Arc<Disk>> {
            let mut f = tempfile::tempfile()?;
            f.set_len(2 << 20)?;
            setup(&mut f)?;
            Ok(Arc::new(Disk::raw(f)?))
        };
        let blank = make(|_| Ok(()))?;
        assert!(!has_bios_loader(&blank, false)?);
        assert!(!has_bios_loader(&blank, true)?);

        // Partitioned only (zero bootstrap code) is not installed.
        let part_only = make(|f| {
            f.seek(SeekFrom::Start(510))?;
            Ok(f.write_all(&[0x55, 0xaa])?)
        })?;
        assert!(!has_bios_loader(&part_only, false)?);

        // GRUB/Linux MBR with boot code and 55 aa.
        let linux_mbr = make(|f| {
            f.write_all(&[0xfa, 0xeb, 0xfe])?;
            f.seek(SeekFrom::Start(510))?;
            Ok(f.write_all(&[0x55, 0xaa])?)
        })?;
        assert!(has_bios_loader(&linux_mbr, false)?);
        assert!(!has_bios_loader(&linux_mbr, true)?);

        // Windows MBR with active partition and bootable VBR.
        let win_mbr = make(|f| {
            f.write_all(&[0xfa, 0xeb, 0xfe])?;
            f.seek(SeekFrom::Start(446))?;
            let mut entry = [0u8; 16];
            entry[0] = 0x80;
            entry[4] = 0x07;
            entry[8..12].copy_from_slice(&2048u32.to_le_bytes());
            entry[12..16].copy_from_slice(&2048u32.to_le_bytes());
            f.write_all(&entry)?;
            f.seek(SeekFrom::Start(510))?;
            f.write_all(&[0x55, 0xaa])?;
            f.seek(SeekFrom::Start(2048 * 512 + 510))?;
            Ok(f.write_all(&[0x55, 0xaa])?)
        })?;
        assert!(has_bios_loader(&win_mbr, false)?);
        assert!(has_bios_loader(&win_mbr, true)?);
        Ok(())
    }
}
