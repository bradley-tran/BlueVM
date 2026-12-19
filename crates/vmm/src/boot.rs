//! Direct Linux boot. Both media readers operate on the already locked files.
use crate::machine::*;
use anyhow::{Context, Result, bail, ensure};
use bluevm_core::Disk;
use ext4_view::{Ext4, Ext4Read};
use std::{
    fs::File,
    io::{Read, Seek, SeekFrom},
    sync::Arc,
};

fn u32_at(d: &[u8], i: usize) -> u32 {
    u32::from_le_bytes(d[i..i + 4].try_into().unwrap())
}
fn u64_at(d: &[u8], i: usize) -> u64 {
    u64::from_le_bytes(d[i..i + 8].try_into().unwrap())
}
fn read(f: &mut File, pos: u64, n: usize) -> Result<Vec<u8>> {
    ensure!(n <= 256 << 20, "boot file too large");
    let mut v = vec![0; n];
    f.seek(SeekFrom::Start(pos))?;
    f.read_exact(&mut v)?;
    Ok(v)
}
fn extent(f: &mut File, rec: &[u8]) -> Result<Vec<u8>> {
    read(
        f,
        u64::from(u32_at(rec, 2)) * 2048,
        u32_at(rec, 10) as usize,
    )
}
fn iso_entry(f: &mut File, dir: &[u8], name: &str) -> Result<Vec<u8>> {
    for sector in dir.chunks(2048) {
        let mut d = sector;
        while !d.is_empty() && d[0] != 0 {
            let n = d[0] as usize;
            ensure!(
                n >= 34 && n <= d.len() && 33 + d[32] as usize <= n,
                "invalid ISO record"
            );
            let raw = &d[33..33 + d[32] as usize];
            let key = raw.split(|&c| c == b';').next().unwrap();
            if key.strip_suffix(b".").unwrap_or(key) == name.as_bytes() {
                return extent(f, d);
            }
            d = &d[n..];
        }
    }
    bail!("missing {name} on live ISO")
}
pub struct Boot {
    pub kernel: Vec<u8>,
    pub initrd: Vec<u8>,
    pub args: String,
}
pub fn live(iso: &mut File) -> Result<Boot> {
    let pvd = read(iso, 16 * 2048, 2048)?;
    ensure!(
        &pvd[..6] == b"\x01CD001",
        "invalid ISO9660 primary descriptor"
    );
    let root = extent(iso, &pvd[156..])?;
    let dir = iso_entry(iso, &root, "LIVE")?;
    Ok(Boot {
        kernel: iso_entry(iso, &dir, "VMLINUZ")?,
        initrd: iso_entry(iso, &dir, "INITRD.IMG")?,
        args: "boot=live components live-media=/dev/vdb noeject".into(),
    })
}
struct Slice {
    file: Arc<Disk>,
    start: u64,
    len: u64,
}
impl Ext4Read for Slice {
    fn read(
        &mut self,
        offset: u64,
        dst: &mut [u8],
    ) -> std::result::Result<(), Box<dyn std::error::Error + Send + Sync>> {
        if offset > self.len || dst.len() as u64 > self.len - offset {
            return Err("read beyond partition".into());
        }
        self.file.read_at(self.start + offset, dst)?;
        Ok(())
    }
}
fn partitions(disk: &Disk) -> Result<Vec<(u64, u64)>> {
    let mut m = [0; 1024];
    disk.read_at(0, &mut m)?;
    let sectors = disk.capacity() / 512;
    let mut out = vec![];
    if m[510..512] != [0x55, 0xaa] {
        return Ok(out);
    }
    if &m[512..520] == b"EFI PART" {
        let start = u64_at(&m, 584);
        let count = u32_at(&m, 592) as usize;
        let size = u32_at(&m, 596) as usize;
        ensure!(
            start < sectors && (1..=1024).contains(&count) && (128..=1024).contains(&size),
            "invalid GPT"
        );
        let mut table = vec![0; count * size];
        disk.read_at(start * 512, &mut table)?;
        for rec in table.chunks_exact(size) {
            if rec[..16] == [0; 16] {
                continue;
            }
            let (first, last) = (u64_at(rec, 32), u64_at(rec, 40));
            ensure!(
                first > 0 && first <= last && last < sectors,
                "GPT outside disk"
            );
            out.push((first * 512, (last - first + 1) * 512))
        }
    } else {
        for rec in m[446..510]
            .as_chunks::<16>()
            .0
            .iter()
            .filter(|r| r[4] == 0x83)
        {
            let (first, len) = (u64::from(u32_at(rec, 8)), u64::from(u32_at(rec, 12)));
            ensure!(first > 0 && first + len <= sectors, "MBR outside disk");
            out.push((first * 512, len * 512))
        }
    }
    Ok(out)
}
pub fn installed(disk: &Arc<Disk>) -> Result<Option<Boot>> {
    for (start, len) in partitions(disk)? {
        if len < 2048 {
            continue;
        }
        let mut magic = [0; 2];
        disk.read_at(start + 1080, &mut magic)?;
        if magic != [0x53, 0xef] {
            continue;
        }
        let fs = Ext4::load(Box::new(Slice {
            file: disk.clone(),
            start,
            len,
        }))
        .context("read ext4")?;
        if !fs.exists("/etc/debian_version")? {
            continue;
        }
        let get = |name: &str| -> Result<Vec<u8>> {
            let path = if fs.exists(name)? {
                name.to_owned()
            } else {
                format!("/boot{name}")
            };
            ensure!(fs.metadata(&path)?.len() <= 256 << 20, "oversized {name}");
            Ok(fs.read(&path)?)
        };
        return Ok(Some(Boot {
            kernel: get("/vmlinuz")?,
            initrd: get("/initrd.img")?,
            args: format!("root=UUID={} ro rootwait", fs.uuid()),
        }));
    }
    Ok(None)
}
const PARAMS: u64 = 0x7000;
const KERNEL: u64 = 0x100000;
const CMD: u64 = 0x20000;

fn cmdline(cpus: u32, boot_args: &str, mount_shares: bool) -> String {
    let interrupts = if cpus == 1 {
        "noapic nolapic"
    } else {
        "noapic"
    };
    let shares = if mount_shares {
        format!(
            "systemd.mount-extra={}:{}:virtiofs:defaults,nofail ",
            bluevm_core::SHARE_TAG,
            bluevm_core::GUEST_SHARE_ROOT
        )
    } else {
        String::new()
    };
    format!(
        "console=ttyS0,115200 earlyprintk=serial,ttyS0,115200 console=tty0 {interrupts} pci=conf1,nocrs,noacpi tsc=reliable clocksource=tsc i8042.nopnp reboot=k nomodeset plymouth.enable=0 {shares}{boot_args} \0"
    )
}

pub fn load(m: &Machine, boot: &Boot, mount_shares: bool) -> Result<()> {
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
    let cmd = cmdline(m.cpus, &boot.args, mount_shares);
    ensure!(
        cmd.len() <= u32_at(k, 0x238) as usize,
        "kernel command line too long"
    );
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
    for (addr, len, kind) in [
        (0usize, 0x9f000, 1u32),
        (0x9f000, 0x61000, 2),
        (0x100000, low - 0x100000, 1),
        (HIGH_BASE, m.ram.len - low, 1),
    ] {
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
fn acpi(r: &Ram, cpus: u32) -> Result<()> {
    // ACPI 1.0 fixed power button and S5 soft-off. SCI is routed through IRQ9.
    let mut rsdp = *b"RSD PTR \0BLUEVM\0\0\0\0\0";
    rsdp[16..20].copy_from_slice(&0xe0100u32.to_le_bytes());
    rsdp[8] = checksum(&rsdp);
    r.put(0xe0000, &rsdp)?;
    let mut rsdt = vec![0; 40];
    rsdt[36..].copy_from_slice(&0xe0200u32.to_le_bytes());
    if cpus > 1 {
        // The two 8259s feed LINT0 on the boot CPU. No I/O APIC.
        rsdt.extend_from_slice(&0xe0500u32.to_le_bytes());
        let mut madt = vec![0; 36];
        madt.extend_from_slice(&0xfee00000u32.to_le_bytes());
        madt.extend_from_slice(&1u32.to_le_bytes()); // PCAT_COMPAT
        for id in 0..cpus as u8 {
            madt.extend_from_slice(&[0, 8, id, id, 1, 0, 0, 0]);
        }
        r.put(0xe0500, &table(b"APIC", madt))?;
    }
    r.put(0xe0100, &table(b"RSDT", rsdt))?;
    let mut fadt = vec![0; 116];
    fadt[46] = 9;
    for (i, v) in [
        (36, 0xe0300u32),
        (40, 0xe0400),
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
    let mut dsdt = vec![0u8; 36];
    dsdt.extend_from_slice(b"\x08_S5_\x12\x06\x02\x0a\x05\x0a\x05");
    // Scope (\_SB) { Device (PCI0) { Name (_HID, "PNP0A03") ... } }
    let mut pci = b"PCI0\x08_HID\x0dPNP0A03\0".to_vec();
    pci.extend_from_slice(b"\x08_ADR\0\x08_BBN\0\x08_UID\0");
    dsdt.extend_from_slice(&[0x10, (pci.len() + 9) as u8]);
    dsdt.extend_from_slice(b"\\_SB_\x5b\x82");
    dsdt.push((pci.len() + 1) as u8);
    dsdt.extend_from_slice(&pci);
    r.put(0xe0400, &table(b"DSDT", dsdt))
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cmdline_includes_share_mount_only_when_active() {
        let without = cmdline(2, "root=UUID=abc ro rootwait", false);
        assert!(!without.contains("systemd.mount-extra="));
        assert!(without.ends_with("root=UUID=abc ro rootwait \0"));

        let with = cmdline(2, "root=UUID=abc ro rootwait", true);
        assert!(with.contains("systemd.mount-extra=bluevm:/mnt/shared:virtiofs:defaults,nofail "));
        assert!(with.ends_with("root=UUID=abc ro rootwait \0"));
    }

    #[test]
    fn acpi_checksums() {
        let r = Ram::new(8 << 20).unwrap();
        acpi(&r, 1).unwrap();
        assert_eq!(checksum(&r.read::<20>(0xe0000).unwrap()), 0);
        assert_eq!(checksum(&r.read::<40>(0xe0100).unwrap()), 0);
        assert_eq!(checksum(&r.read::<116>(0xe0200).unwrap()), 0);
        assert_eq!(r.read::<4>(0xe0500).unwrap(), [0; 4]);
        for n in 2..=bluevm_core::MAX_CPUS {
            acpi(&r, n).unwrap();
            let rsdt = r.read::<44>(0xe0100).unwrap();
            assert_eq!(u32_at(&rsdt, 4), 44);
            assert_eq!(checksum(&rsdt), 0);
            assert_eq!(u32_at(&rsdt, 36), 0xe0200);
            let mut madt = vec![0; 44 + n as usize * 8];
            r.get(u32_at(&rsdt, 40).into(), &mut madt).unwrap();
            assert_eq!(&madt[..4], b"APIC");
            assert_eq!(u32_at(&madt, 4) as usize, madt.len());
            assert_eq!(checksum(&madt), 0);
            assert_eq!(u32_at(&madt, 36), 0xfee00000);
            assert_eq!(u32_at(&madt, 40), 1);
            for (id, entry) in madt[44..].as_chunks::<8>().0.iter().enumerate() {
                assert_eq!(*entry, [0, 8, id as u8, id as u8, 1, 0, 0, 0]);
            }
        }
    }
}
