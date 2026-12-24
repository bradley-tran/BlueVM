//! Direct Linux boot. Both media readers operate on the already locked files.
use crate::{
    machine::*,
    partition::{partitions, u32_at},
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
    let graphics = match (display, installer) {
        (DisplayMode::Gpu, _) => "",
        (DisplayMode::Framebuffer, InstallerId::Debian) => "nomodeset ",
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
fn xfce_defaults(dpi: u32) -> String {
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
    // Outside Debian, simpledrm keeps the VESA framebuffer as a second monitor
    // alongside our non-VGA virtio GPU. GNOME can put the dock there.
    if display == DisplayMode::Framebuffer || boot.installer == InstallerId::Debian {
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
    let reserve_fb = display == DisplayMode::Framebuffer || boot.installer == InstallerId::Debian;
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
    acpi(&m.ram, m.cpus)?;
    smbios(&m.ram)?;
    p[0x70..0x78].copy_from_slice(&0xe0000u64.to_le_bytes());
    m.ram.put(PARAMS, &p)?;
    m.ram.put(CMD, cmd.as_bytes())?;
    m.ram.put(KERNEL, payload)?;
    m.ram.put(initrd as u64, &boot.initrd)?;
    m.enter(KERNEL, PARAMS)
}

fn checksum(t: &[u8]) -> u8 {
    t.iter().fold(0u8, |c, x| c.wrapping_sub(*x))
}
fn table(sig: &[u8], mut data: Vec<u8>) -> Vec<u8> {
    let n = data.len() as u32;
    data[..4].copy_from_slice(sig);
    data[4..8].copy_from_slice(&n.to_le_bytes());
    data[8] = 1;
    data[10..16].copy_from_slice(b"BLUEVM");
    data[16..24].copy_from_slice(b"BLUEVM01");
    data[28..32].copy_from_slice(b"BLUE");
    data[9] = checksum(&data);
    data
}
fn aml_pkg_len(body_len: usize) -> Vec<u8> {
    if body_len < 63 {
        vec![(body_len + 1) as u8]
    } else {
        let total = body_len + 2;
        assert!(total <= 0x0fff);
        vec![0x40 | (total & 0x0f) as u8, (total >> 4) as u8]
    }
}

/// Names the computer, as firmware does. Without a chassis type, for example, the
/// installer of CachyOS stops.
fn smbios(r: &Ram) -> Result<()> {
    const BASE: u64 = 0xf0000; // where Linux looks for it
    let mut bios = [0; 0x18];
    bios[4..6].copy_from_slice(&[1, 2]); // vendor, version
    bios[8] = 3; // date
    bios[10] = 1 << 3; // no characteristics
    bios[19] = 1 << 4; // a virtual machine
    bios[20..].copy_from_slice(&[1, 0, 255, 255]); // release, no embedded controller
    let mut system = [0; 0x1b]; // without serial number and UUID
    system[4..6].copy_from_slice(&[1, 2]); // manufacturer, product
    system[24] = 6; // started by the power switch
    let mut chassis = [0; 0x15];
    chassis[4..6].copy_from_slice(&[1, 1]); // manufacturer, type "other"
    chassis[9..13].copy_from_slice(&[3, 3, 3, 2]); // states: safe, security unknown

    let mut tables = Vec::new();
    let structures: [(u8, &mut [u8], &[&str]); 4] = [
        (0, &mut bios, &["BlueVM", "1.0", "01/01/2026"]),
        (1, &mut system, &["BlueVM", "BlueVM Virtual Machine"]),
        (3, &mut chassis, &["BlueVM"]),
        (127, &mut [0; 4], &[]), // the end
    ];
    for (kind, data, strings) in structures {
        let len = data.len() as u8;
        data[..4].copy_from_slice(&[kind, len, kind, 0]);
        tables.extend_from_slice(data);
        for string in strings {
            tables.extend_from_slice(string.as_bytes());
            tables.push(0);
        }
        tables.push(0);
        if strings.is_empty() {
            tables.push(0);
        }
    }

    let mut entry = *b"_SM3_\0\x18\x03\0\0\x01\0\0\0\0\0\0\0\0\0\0\0\0\0";
    entry[12..16].copy_from_slice(&(tables.len() as u32).to_le_bytes());
    entry[16..].copy_from_slice(&(BASE + 0x20).to_le_bytes());
    entry[5] = checksum(&entry);
    r.put(BASE, &entry)?;
    r.put(BASE + 0x20, &tables)
}

fn acpi(r: &Ram, cpus: u32) -> Result<()> {
    // ACPI 1.0 with MADT (Local APIC + 24-pin I/O APIC) and DSDT PCI0._PRT.
    let mut rsdp = *b"RSD PTR \0BLUEVM\0\0\0\0\0";
    rsdp[16..20].copy_from_slice(&0xe0100u32.to_le_bytes());
    rsdp[8] = checksum(&rsdp);
    r.put(0xe0000, &rsdp)?;

    let mut rsdt = vec![0; 36];
    rsdt.extend_from_slice(&0xe0200u32.to_le_bytes()); // FACP
    rsdt.extend_from_slice(&0xe0400u32.to_le_bytes()); // APIC (MADT)
    r.put(0xe0100, &table(b"RSDT", rsdt))?;

    let mut fadt = vec![0; 116];
    fadt[46] = 9;
    for (i, v) in [
        (36, 0xe0300u32), // FACS
        (40, 0xe0600),    // DSDT
        (56, 0x600),
        (64, 0x604),
        (76, 0x608),
    ] {
        fadt[i..i + 4].copy_from_slice(&v.to_le_bytes());
    }
    fadt[88] = 4;
    fadt[89] = 2;
    fadt[91] = 4;
    fadt[96..100].fill(255);
    r.put(0xe0200, &table(b"FACP", fadt))?;
    r.put(0xe0300, b"FACS\x40\0\0\0")?;

    // MADT at 0xe0400 for all CPU counts (1..=8).
    let mut madt = vec![0; 36];
    madt.extend_from_slice(&0xfee0_0000u32.to_le_bytes());
    madt.extend_from_slice(&1u32.to_le_bytes()); // PCAT_COMPAT
    for id in 0..cpus as u8 {
        madt.extend_from_slice(&[0, 8, id, id, 1, 0, 0, 0]);
    }
    // Type 1: I/O APIC (id=8, addr=0xfec0_0000, gsi_base=0)
    madt.extend_from_slice(&[1, 12, crate::ioapic::IO_APIC_ID, 0]);
    madt.extend_from_slice(&(crate::ioapic::BASE as u32).to_le_bytes());
    madt.extend_from_slice(&0u32.to_le_bytes());
    // Type 2: ISO IRQ 0 -> GSI 2 (edge, default polarity)
    madt.extend_from_slice(&[2, 10, 0, 0, 2, 0, 0, 0, 0, 0]);
    // Type 2: ISO IRQ 9 -> GSI 9 (active-high, level-triggered ACPI SCI)
    madt.extend_from_slice(&[2, 10, 0, 9, 9, 0, 0, 0, 0x0d, 0x00]);
    r.put(0xe0400, &table(b"APIC", madt))?;

    // DSDT at 0xe0600 with _S5_, _PIC, and \_SB.PCI0._PRT (slots 1..=31 -> GSIs 16..=23).
    let mut dsdt = vec![0u8; 36];
    dsdt.extend_from_slice(b"\x08_S5_\x12\x06\x02\x0a\x05\x0a\x05");
    // Method (_PIC, 1) {}
    dsdt.extend_from_slice(&[0x14, 0x06, b'_', b'P', b'I', b'C', 0x01]);

    // Build _PRT Package (31)
    let mut prt_elems = Vec::new();
    for slot in 1..=31u32 {
        let gsi = 16 + ((slot - 1) & 7) as u8;
        let addr = (slot << 16) | 0xffff;
        let mut entry = Vec::with_capacity(11);
        entry.push(4); // element count
        entry.push(0x0c); // DWordPrefix
        entry.extend_from_slice(&addr.to_le_bytes());
        entry.push(0x00); // pin 0 (INTA#)
        entry.push(0x00); // source 0 (hardwired GSI)
        entry.push(0x0a); // BytePrefix
        entry.push(gsi);
        prt_elems.push(0x12); // PackageOp
        prt_elems.extend_from_slice(&aml_pkg_len(entry.len()));
        prt_elems.extend_from_slice(&entry);
    }
    let mut prt_pkg = Vec::with_capacity(1 + prt_elems.len());
    prt_pkg.push(31);
    prt_pkg.extend_from_slice(&prt_elems);

    let mut pci_body = b"PCI0\x08_HID\x0dPNP0A03\0\x08_ADR\0\x08_BBN\0\x08_UID\0".to_vec();
    pci_body.extend_from_slice(b"\x08_PRT\x12");
    pci_body.extend_from_slice(&aml_pkg_len(prt_pkg.len()));
    pci_body.extend_from_slice(&prt_pkg);

    let mut scope_body = b"\\_SB_\x5b\x82".to_vec();
    scope_body.extend_from_slice(&aml_pkg_len(pci_body.len()));
    scope_body.extend_from_slice(&pci_body);

    dsdt.push(0x10); // ScopeOp
    dsdt.extend_from_slice(&aml_pkg_len(scope_body.len()));
    dsdt.extend_from_slice(&scope_body);
    r.put(0xe0600, &table(b"DSDT", dsdt))
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cmdline_follows_the_display_and_mounts_shares() {
        for (display, nomodeset) in [(DisplayMode::Framebuffer, true), (DisplayMode::Gpu, false)] {
            let cmd = cmdline(InstallerId::Debian, 2, display, "root=UUID=abc ro rootwait");
            assert_eq!(cmd.contains("nomodeset "), nomodeset);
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
    fn smbios_describes_a_virtual_machine() {
        let r = Ram::new(8 << 20).unwrap();
        smbios(&r).unwrap();
        let entry = r.read::<24>(0xf0000).unwrap();
        assert_eq!((&entry[..5], checksum(&entry)), (&b"_SM3_"[..], 0));
        let mut tables = vec![0; u32_at(&entry, 12) as usize];
        let start = u32_at(&entry, 16) as u64;
        r.get(start, &mut tables).unwrap();
        // Walk the structures as Linux does.
        let mut at = 0;
        let mut found = Vec::new();
        while at < tables.len() {
            let (kind, len) = (tables[at], tables[at + 1] as usize);
            let end = at
                + len
                + tables[at + len..]
                    .windows(2)
                    .position(|w| w == [0; 2])
                    .unwrap();
            let strings = std::str::from_utf8(&tables[at + len..end]).unwrap();
            found.push((kind, strings.split('\0').collect::<Vec<_>>()));
            if kind == 3 {
                assert_eq!(tables[at + 5], 1);
            }
            at = end + 2;
        }
        assert_eq!(at, tables.len());
        assert_eq!(
            found,
            [
                (0, vec!["BlueVM", "1.0", "01/01/2026"]),
                (1, vec!["BlueVM", "BlueVM Virtual Machine"]),
                (3, vec!["BlueVM"]),
                (127, vec![""]),
            ]
        );
    }

    #[test]
    fn acpi_checksums() {
        let r = Ram::new(8 << 20).unwrap();
        for n in 1..=bluevm_core::MAX_CPUS {
            acpi(&r, n).unwrap();
            assert_eq!(checksum(&r.read::<20>(0xe0000).unwrap()), 0);
            let rsdt = r.read::<44>(0xe0100).unwrap();
            assert_eq!(u32_at(&rsdt, 4), 44);
            assert_eq!(checksum(&rsdt), 0);
            assert_eq!(u32_at(&rsdt, 36), 0xe0200);
            assert_eq!(u32_at(&rsdt, 40), 0xe0400);

            let fadt = r.read::<116>(0xe0200).unwrap();
            assert_eq!(checksum(&fadt), 0);
            assert_eq!(u32_at(&fadt, 40), 0xe0600);

            let madt_len = 44 + n as usize * 8 + 12 + 10 + 10;
            let mut madt = vec![0; madt_len];
            r.get(0xe0400, &mut madt).unwrap();
            assert_eq!(&madt[..4], b"APIC");
            assert_eq!(u32_at(&madt, 4) as usize, madt.len());
            assert_eq!(checksum(&madt), 0);
            assert_eq!(u32_at(&madt, 36), 0xfee0_0000);
            assert_eq!(u32_at(&madt, 40), 1);
            for (id, entry) in madt[44..44 + n as usize * 8]
                .as_chunks::<8>()
                .0
                .iter()
                .enumerate()
            {
                assert_eq!(*entry, [0, 8, id as u8, id as u8, 1, 0, 0, 0]);
            }
            let ioapic_off = 44 + n as usize * 8;
            assert_eq!(madt[ioapic_off], 1);
            assert_eq!(madt[ioapic_off + 2], crate::ioapic::IO_APIC_ID);
            assert_eq!(u32_at(&madt, ioapic_off + 4), crate::ioapic::BASE as u32);
            // ISO IRQ0 -> GSI2 and IRQ9 -> GSI9 level active-high.
            assert_eq!(
                &madt[ioapic_off + 12..ioapic_off + 22],
                &[2, 10, 0, 0, 2, 0, 0, 0, 0, 0]
            );
            assert_eq!(
                &madt[ioapic_off + 22..ioapic_off + 32],
                &[2, 10, 0, 9, 9, 0, 0, 0, 0x0d, 0x00]
            );

            // DSDT checksum and no overlap with MADT.
            let dsdt_hdr = r.read::<8>(0xe0600).unwrap();
            assert_eq!(&dsdt_hdr[..4], b"DSDT");
            let dsdt_len = u32_at(&dsdt_hdr, 4) as usize;
            let mut dsdt = vec![0; dsdt_len];
            r.get(0xe0600, &mut dsdt).unwrap();
            assert_eq!(checksum(&dsdt), 0);
            assert!(0xe0400 + madt_len <= 0xe0600);
            assert!(dsdt.windows(4).any(|w| w == b"_PRT"));
            assert!(dsdt.windows(4).any(|w| w == b"_PIC"));
        }
    }
}
