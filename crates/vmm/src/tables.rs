//! The tables that describe the machine to the guest: ACPI for its devices and
//! power, SMBIOS for its name. Without firmware, BlueVM puts them where Linux
//! looks for them. UEFI firmware gets them as files and places them itself.
use crate::{
    fwcfg::Loader,
    ioapic,
    machine::{BIOS_LOW_LIMIT, LOW_LIMIT, Ram},
    q35::{BIOS_ECAM_BASE, ECAM_BASE, ECAM_SIZE, LPC_SLOT},
    tpm,
};
use anyhow::Result;
use guid::Guid;
use std::ops::Range;

const RSDP: u64 = 0xe0000;
const SMBIOS: u64 = 0xf0000;

/// Put the tables of a VM without firmware into its memory.
pub fn place(r: &Ram, cpus: u32) -> Result<()> {
    r.put(RSDP, &rsdp(0xe0100))?;
    r.put(0xe0100, &rsdt(&[0xe0200, 0xe0400]))?;
    r.put(0xe0200, &fadt(0xe0300, 0xe0600, false, false))?;
    r.put(0xe0300, b"FACS\x40\0\0\0")?;
    r.put(0xe0400, &madt(cpus))?;
    r.put(0xe0600, &dsdt(None, false, false, ECAM_BASE, false))?;
    let (entry, tables) = smbios(SMBIOS + 0x20, 0, LOW_LIMIT, None, &[], false);
    r.put(SMBIOS, &entry)?;
    r.put(SMBIOS + 0x20, &tables)
}

/// The same for UEFI or BIOS firmware, as files for `fw_cfg`. The guest also
/// finds these strings in its SMBIOS tables. Windows guests get the ID of the
/// VM, and tables that suit them.
pub fn files(
    ram: usize,
    cpus: u32,
    windows: Option<[u8; 16]>,
    has_tpm: bool,
    bios: bool,
    strings: &[String],
) -> Vec<(&'static str, Vec<u8>)> {
    const TABLES: &str = "etc/acpi/tables";
    const ROOT: &str = "etc/acpi/rsdp";
    let ecam = if bios { BIOS_ECAM_BASE } else { ECAM_BASE };
    let low_limit = if bios { BIOS_LOW_LIMIT } else { LOW_LIMIT };
    let mut loader = Loader::default();
    loader.allocate(TABLES, 64, false);
    loader.allocate(ROOT, 16, true);

    let mut tables = Vec::new();
    // Pointers count from the start of the file until the firmware places it.
    let mut add = |table: &[u8]| {
        let at = tables.len();
        tables.extend_from_slice(table);
        tables.resize(tables.len().next_multiple_of(64), 0);
        at as u32
    };
    let mut facs = [0; 64];
    facs[..8].copy_from_slice(b"FACS\x40\0\0\0");
    let facs = add(&facs);
    let dsdt = add(&dsdt(
        Some(pci_window(ram, bios)),
        windows.is_some(),
        has_tpm,
        ecam,
        bios,
    ));
    let fadt_table = fadt(facs, dsdt, true, bios);
    let fadt_at = add(&fadt_table);
    let mut listed = vec![fadt_at, add(&madt(cpus)), add(&mcfg(ecam))];
    if has_tpm {
        listed.push(add(&tpm2()));
    }
    let rsdt_table = rsdt(&listed);
    let rsdt_at = add(&rsdt_table);

    let listed = (0..listed.len() as u32).map(|i| (rsdt_at, 36 + i * 4));
    for (at, field) in [(fadt_at, 36), (fadt_at, 40)].into_iter().chain(listed) {
        loader.pointer(TABLES, (at + field) as usize, 4, TABLES);
    }
    if bios {
        loader.pointer(TABLES, (fadt_at + 132) as usize, 8, TABLES);
        loader.pointer(TABLES, (fadt_at + 140) as usize, 8, TABLES);
    }
    // The firmware adds up the old checksum as well, so it must be 0.
    for (at, table) in [(fadt_at, fadt_table), (rsdt_at, rsdt_table)] {
        let at = at as usize;
        tables[at + 9] = 0;
        loader.checksum(TABLES, at + 9, at, table.len());
    }
    let mut root = rsdp(rsdt_at);
    root[8] = 0;
    loader.pointer(ROOT, 16, 4, TABLES);
    loader.checksum(ROOT, 8, 0, root.len());

    let strings: Vec<_> = strings.iter().map(String::as_str).collect();
    let (entry, smbios) = smbios(0, ram as u64, low_limit, windows, &strings, bios);
    vec![
        (TABLES, tables),
        (ROOT, root),
        ("etc/table-loader", loader.finish()),
        ("etc/smbios/smbios-anchor", entry),
        ("etc/smbios/smbios-tables", smbios),
    ]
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
/// The length in front of an AML object with a body of this size.
fn aml_pkg_len(body_len: usize) -> Vec<u8> {
    if body_len < 63 {
        vec![(body_len + 1) as u8]
    } else {
        let total = body_len + 2;
        assert!(total <= 0x0fff);
        vec![0x40 | (total & 0x0f) as u8, (total >> 4) as u8]
    }
}
/// An AML object that starts with this opcode.
fn aml(opcode: &[u8], body: &[u8]) -> Vec<u8> {
    [opcode, &aml_pkg_len(body.len()), body].concat()
}

/// Names the computer, as firmware does. Without a chassis type, for example, the
/// installer of CachyOS stops. Returns the entry point for tables at this
/// address, and the tables. UEFI firmware shows this amount of memory in its
/// setup. Without firmware it is 0, which leaves it out.
fn smbios(
    address: u64,
    ram: u64,
    low_limit: usize,
    id: Option<[u8; 16]>,
    strings: &[&str],
    smbios_21: bool,
) -> (Vec<u8>, Vec<u8>) {
    let mut bios = [0; 0x18];
    bios[4..6].copy_from_slice(&[1, 2]); // vendor, version
    bios[8] = 3; // date
    bios[10] = 1 << 3; // no characteristics
    bios[19] = 1 << 4; // a virtual machine
    bios[20..].copy_from_slice(&[1, 0, 255, 255]); // release, no embedded controller
    let mut system = [0; 0x1b]; // without serial number
    system[4..6].copy_from_slice(&[1, 2]); // manufacturer, product
    if let Some(id) = id {
        system[8..24].copy_from_slice(&id);
    }
    system[24] = 6; // started by the power switch
    let mut chassis = [0; 0x15];
    chassis[4..6].copy_from_slice(&[1, 1]); // manufacturer, type "other"
    chassis[9..13].copy_from_slice(&[3, 3, 3, 2]); // states: safe, security unknown
    let mut oem = [0, 0, 0, 0, strings.len() as u8];

    let mut tables = Vec::new();
    let mut count = 0u16;
    let mut max_size = 0usize;
    let mut add = |kind: u8, nth: u8, data: &mut [u8], strings: &[&str]| {
        let start = tables.len();
        let len = data.len() as u8;
        data[..4].copy_from_slice(&[kind, len, kind, nth]);
        tables.extend_from_slice(data);
        for string in strings {
            tables.extend_from_slice(string.as_bytes());
            tables.push(0);
        }
        tables.push(0);
        if strings.is_empty() {
            tables.push(0);
        }
        count += 1;
        max_size = max_size.max(tables.len() - start);
    };
    add(0, 0, &mut bios, &["BlueVM", "1.0", "01/01/2026"]);
    add(1, 0, &mut system, &["BlueVM", "BlueVM Virtual Machine"]);
    add(3, 0, &mut chassis, &["BlueVM"]);
    if !strings.is_empty() {
        add(11, 0, &mut oem, strings);
    }
    if ram > 0 {
        const ARRAY: [u8; 2] = [16, 0];
        let mut array = [0; 0x17];
        array[4..7].copy_from_slice(&[3, 3, 3]); // mainboard, system memory, no ECC
        array[7..11].copy_from_slice(&0x8000_0000u32.to_le_bytes()); // see below
        array[11..15].copy_from_slice(&[0xfe, 0xff, 1, 0]); // no errors, one module
        array[15..].copy_from_slice(&ram.to_le_bytes());
        add(16, 0, &mut array, &[]);
        let mut module = [0; 0x22];
        module[4..6].copy_from_slice(&ARRAY);
        module[6..14].copy_from_slice(&[0xfe, 0xff, 255, 255, 255, 255, 255, 0x7f]);
        module[14] = 9; // DIMM
        module[16] = 1; // name of the slot
        module[18] = 7; // RAM
        module[19] = 2; // type "other"
        if (ram >> 20) < 0x7fff {
            module[12..14].copy_from_slice(&((ram >> 20) as u16).to_le_bytes());
        } else {
            module[28..32].copy_from_slice(&((ram >> 20) as u32).to_le_bytes());
        }
        add(17, 0, &mut module, &["RAM"]);
        let low = ram.min(low_limit as u64);
        for (nth, start, len) in [(0, 0, low), (1, 1 << 32, ram - low)] {
            if len > 0 {
                let mut range = [0; 0x1f];
                range[4..12].fill(255); // see the 64-bit addresses
                range[12..14].copy_from_slice(&ARRAY);
                range[14] = 1; // module
                range[15..23].copy_from_slice(&u64::to_le_bytes(start));
                range[23..].copy_from_slice(&(start + len - 1).to_le_bytes());
                add(19, nth, &mut range, &[]);
            }
        }
    }
    add(127, 0, &mut [0; 4], &[]); // the end

    if smbios_21 {
        let mut entry = [0u8; 31];
        entry[..4].copy_from_slice(b"_SM_");
        entry[5] = 31;
        entry[6] = 2; // major
        entry[7] = 8; // minor
        entry[8..10].copy_from_slice(&(max_size as u16).to_le_bytes());
        entry[16..21].copy_from_slice(b"_DMI_");
        entry[22..24].copy_from_slice(&(tables.len() as u16).to_le_bytes());
        entry[24..28].copy_from_slice(&(address as u32).to_le_bytes());
        entry[28..30].copy_from_slice(&count.to_le_bytes());
        entry[30] = 0x28; // SMBIOS 2.8 BCD
        entry[21] = checksum(&entry[16..]);
        entry[4] = checksum(&entry);
        return (entry.to_vec(), tables);
    }

    let mut entry = *b"_SM3_\0\x18\x03\0\0\x01\0\0\0\0\0\0\0\0\0\0\0\0\0";
    entry[12..16].copy_from_slice(&(tables.len() as u32).to_le_bytes());
    entry[16..].copy_from_slice(&address.to_le_bytes());
    entry[5] = checksum(&entry);
    (entry.to_vec(), tables)
}

fn rsdp(rsdt: u32) -> Vec<u8> {
    let mut rsdp = *b"RSD PTR \0BLUEVM\0\0\0\0\0";
    rsdp[16..20].copy_from_slice(&rsdt.to_le_bytes());
    rsdp[8] = checksum(&rsdp);
    rsdp.to_vec()
}

fn rsdt(tables: &[u32]) -> Vec<u8> {
    let mut rsdt = vec![0; 36];
    rsdt.extend(tables.iter().flat_map(|address| address.to_le_bytes()));
    table(b"RSDT", rsdt)
}

/// ACPI 1.0, or 2.0 with a register for a reset and a description of the
/// legacy devices.
fn fadt(facs: u32, dsdt: u32, firmware: bool, bios: bool) -> Vec<u8> {
    let mut fadt = vec![0; if firmware { 244 } else { 116 }];
    fadt[46] = 9;
    for (i, v) in [
        (36, facs),
        (40, dsdt),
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
    if firmware {
        // Legacy devices and a keyboard controller; clear VGA_NOT_PRESENT on BIOS.
        fadt[109] = if bios { 0b011 } else { 0b111 };
        // Cache flushes, C1, no sleep button, reset register.
        fadt[112..116].copy_from_slice(&(1u32 | 1 << 2 | 1 << 5 | 1 << 10).to_le_bytes());
        let mut register = |at: usize, port: u64, bytes: u8| {
            // I/O space, width in bits, offset, access size.
            fadt[at..at + 4].copy_from_slice(&[1, bytes * 8, 0, bytes.ilog2() as u8 + 1]);
            fadt[at + 4..at + 12].copy_from_slice(&port.to_le_bytes());
        };
        register(116, 0xcf9, 1); // reset
        register(148, 0x600, 4);
        register(172, 0x604, 2);
        register(208, 0x608, 4);
        fadt[128] = 6; // value that resets
        if bios {
            fadt[132..140].copy_from_slice(&u64::from(facs).to_le_bytes());
            fadt[140..148].copy_from_slice(&u64::from(dsdt).to_le_bytes());
        }
    }
    let mut fadt = table(b"FACP", fadt);
    if firmware {
        fadt[8] = 3;
        fadt[9] = 0;
        fadt[9] = checksum(&fadt);
    }
    fadt
}

/// Local APICs and the 24-pin I/O APIC.
fn madt(cpus: u32) -> Vec<u8> {
    let mut madt = vec![0; 36];
    madt.extend_from_slice(&0xfee0_0000u32.to_le_bytes());
    madt.extend_from_slice(&1u32.to_le_bytes()); // PCAT_COMPAT
    for id in 0..cpus as u8 {
        madt.extend_from_slice(&[0, 8, id, id, 1, 0, 0, 0]);
    }
    // Type 1: I/O APIC (id=8, addr=0xfec0_0000, gsi_base=0)
    madt.extend_from_slice(&[1, 12, ioapic::IO_APIC_ID, 0]);
    madt.extend_from_slice(&(ioapic::BASE as u32).to_le_bytes());
    madt.extend_from_slice(&0u32.to_le_bytes());
    // Type 2: ISO IRQ 0 -> GSI 2 (edge, default polarity)
    madt.extend_from_slice(&[2, 10, 0, 0, 2, 0, 0, 0, 0, 0]);
    // Type 2: ISO IRQ 9 -> GSI 9 (active-high, level-triggered ACPI SCI)
    madt.extend_from_slice(&[2, 10, 0, 9, 9, 0, 0, 0, 0x0d, 0x00]);
    table(b"APIC", madt)
}

/// Where PCI configuration registers are in memory.
fn mcfg(ecam: u64) -> Vec<u8> {
    let mut mcfg = vec![0; 44];
    mcfg.extend_from_slice(&ecam.to_le_bytes());
    mcfg.extend_from_slice(&[0, 0, 0, 255, 0, 0, 0, 0]); // segment, buses
    table(b"MCFG", mcfg)
}

/// Where the commands for the TPM go.
fn tpm2() -> Vec<u8> {
    let mut tpm2 = vec![0; 36 + 4]; // for a client computer
    tpm2.extend_from_slice(&tpm::CONTROL.to_le_bytes());
    tpm2.extend_from_slice(&7u32.to_le_bytes()); // started by a register
    // No parameters, and no log here. The firmware offers one in another way.
    tpm2.resize(76, 0);
    let mut tpm2 = table(b"TPM2", tpm2);
    tpm2[8] = 4;
    tpm2[9] = 0;
    tpm2[9] = checksum(&tpm2);
    tpm2
}

/// First and last address where firmware puts PCI devices. SeaBIOS uses
/// `0xc000_0000..0xfec0_0000`; OVMF rounds the gap above RAM down below its ECAM.
pub fn pci_window(ram: usize, bios: bool) -> Range<u64> {
    if bios {
        return 0xc000_0000..0xfec0_0000;
    }
    let above = (1u64 << 32) - ram.min(LOW_LIMIT) as u64;
    (1 << 32) - (1 << above.ilog2())..ECAM_BASE
}

/// `_CRS` of the PCI bus: which addresses its devices can use.
fn pci_resources(window: &Range<u64>, bios: bool) -> Vec<u8> {
    let (first, last) = (window.start as u32, window.end as u32 - 1);
    let mut out = Vec::new();
    // Kind (1 I/O, 2 bus numbers), flags, first and last value.
    let mut word = |kind: u8, flags: u8, first: u16, last: u16| {
        out.extend([0x88, 13, 0, kind, 0x0c, flags, 0, 0]);
        out.extend([first, last, 0].iter().flat_map(|v| v.to_le_bytes()));
        out.extend((last - first).wrapping_add(1).to_le_bytes());
    };
    word(2, 0, 0, 255);
    word(1, 3, 0, 0xcf7);
    word(1, 3, 0xd00, 0xffff);
    out.extend([0x47, 1, 0xf8, 0x0c, 0xf8, 0x0c, 1, 8]); // the bridge's own ports
    if bios {
        out.extend([0x87, 23, 0, 0, 0x0c, 1]); // legacy VGA memory window
        let vga = [0u32, 0x000a_0000, 0x000b_ffff, 0, 0x0002_0000];
        out.extend(vga.iter().flat_map(|v| v.to_le_bytes()));
    }
    out.extend([0x87, 23, 0, 0, 0x0c, 1]); // memory, writable
    let fields = [0, first, last, 0, last - first + 1];
    out.extend(fields.iter().flat_map(|v| v.to_le_bytes()));
    crs(&out)
}

fn crs(resources: &[u8]) -> Vec<u8> {
    let size = resources.len() + 2;
    let body = [
        &[0x0b][..],
        &(size as u16).to_le_bytes(),
        resources,
        &[0x79, 0],
    ]
    .concat();
    [&b"\x08_CRS"[..], &aml(&[0x11], &body)].concat()
}

/// Resources of a device: this many ports from the first one.
fn ports(first: u16, count: u8) -> [u8; 8] {
    let [low, high] = first.to_le_bytes();
    [0x47, 1, low, high, low, high, 1, count]
}

/// A device with these resources.
fn device(name: &[u8], id: [u8; 2], resources: &[u8]) -> Vec<u8> {
    // _HID as a compressed ID that starts with "PNP".
    let hid = [&b"\x08_HID\x0c\x41\xd0"[..], &id].concat();
    aml(&[0x5b, 0x82], &[name, &hid, &crs(resources)].concat())
}

/// PS/2 keyboard and mouse. Linux otherwise needs an argument to look for them.
fn ps2_devices() -> Vec<u8> {
    let irq = |n: u32| [&[0x22][..], &(1u16 << n).to_le_bytes()].concat();
    let keyboard = [&ports(0x60, 1)[..], &ports(0x64, 1), &irq(1)].concat();
    [
        device(b"KBD_", [3, 3], &keyboard),
        device(b"MOU_", [0xf, 0x13], &irq(12)),
    ]
    .concat()
}

/// The bridge to the legacy devices, with those behind it. The PCI bus has all
/// ports, and Windows does not give them to a device that is not on the bus.
fn legacy_bridge(bios: bool) -> Vec<u8> {
    let mut bridge = b"ISA_\x08_ADR\x0c\0\0".to_vec();
    bridge.extend((LPC_SLOT as u16).to_le_bytes());
    bridge.extend(ps2_devices());
    let rtc_res = if bios {
        [&ports(0x70, 2)[..], &[0x22, 0x00, 0x01]].concat() // IRQ 8
    } else {
        ports(0x70, 2).to_vec()
    };
    bridge.extend(device(b"RTC_", [0xb, 0], &rtc_res));
    // Ports that belong to the mainboard: interrupt controllers, timer, power
    // management, firmware.
    let board = [
        ports(0x20, 2),
        ports(0xa0, 2),
        ports(0x40, 4),
        ports(0x61, 1),
        ports(0x92, 1),
        ports(0x4d0, 2),
        ports(0x510, 12),
        ports(0x600, 16),
    ];
    bridge.extend(device(b"BRD_", [0xc, 2], &board.concat()));
    aml(&[0x5b, 0x82], &bridge)
}

/// Resources of a device: fixed, writable memory.
fn memory(address: u64, size: u64) -> Vec<u8> {
    let mut memory = vec![0x86, 9, 0, 1];
    memory.extend((address as u32).to_le_bytes());
    memory.extend((size as u32).to_le_bytes());
    memory
}

/// Windows uses the memory-mapped configuration of PCI devices only if a
/// device of the mainboard reserves it.
fn reserved_memory(ecam: u64) -> Vec<u8> {
    device(b"MEM_", [0xc, 1], &memory(ecam, ECAM_SIZE))
}

fn tpm_device() -> Vec<u8> {
    let resources = crs(&memory(tpm::BASE, tpm::SIZE as u64));
    let body = [
        &b"TPM_\x08_HID\x0dMSFT0101\0"[..],
        &resources,
        &physical_presence(),
    ]
    .concat();
    aml(&[0x5b, 0x82], &body)
}

/// `_DSM` with the interface for requests that someone at the PC has to
/// confirm, such as clearing the TPM. BlueVM supports none of them, but
/// without the interface, Windows cannot even show the state of the TPM.
fn physical_presence() -> Vec<u8> {
    const ID: Guid = guid::guid!("3dddfaa6-361b-4eb4-a424-8d10089d1653");
    let answers: [&[u8]; 9] = [
        &[0x11, 5, 0x0a, 2, 0xff, 1], // there are functions 0 to 8
        b"\x0d1.2\0",                 // version of the interface
        &[1],                         // request: not supported
        &[0x12, 4, 2, 0, 0],          // no request is pending
        &[0],                         // so nothing has to restart
        &[0x12, 5, 3, 0, 0, 0],       // there was no request before
        &[0x0a, 3],                   // language: not implemented
        &[1],                         // request: not supported
        &[0],                         // what can be requested: nothing
    ];
    // `If (a == b) { Return (answer) }`
    let when = |a: u8, b: &[u8], then: &[u8]| aml(&[0xa0], &[&[0x93, a], b, then].concat());
    let functions = answers.iter().enumerate().map(|(function, answer)| {
        let function = [0x0a, function as u8];
        when(0x6a, &function, &[&[0xa4], *answer].concat()) // third argument
    });
    let functions: Vec<u8> = functions.flatten().collect();
    let id = [&[0x0a, 16][..], &<[u8; 16]>::from(ID)].concat();
    let mut method = b"_DSM\x04".to_vec(); // four arguments
    method.extend(when(0x68, &aml(&[0x11], &id), &functions)); // first argument
    method.extend([0xa4, 0x11, 3, 1, 0]); // otherwise a buffer with a zero
    aml(&[0x14], &method)
}

fn prt_package(irq_for_slot: impl Fn(u32) -> u8) -> Vec<u8> {
    let mut prt = vec![31];
    for slot in 1..=31u32 {
        let gsi = irq_for_slot(slot);
        let addr = (slot << 16) | 0xffff;
        let mut entry = Vec::with_capacity(11);
        entry.push(4); // element count
        entry.push(0x0c); // DWordPrefix
        entry.extend_from_slice(&addr.to_le_bytes());
        entry.push(0x00); // pin 0 (INTA#)
        entry.push(0x00); // source 0 (hardwired GSI)
        entry.push(0x0a); // BytePrefix
        entry.push(gsi);
        prt.extend(aml(&[0x12], &entry));
    }
    aml(&[0x12], &prt)
}

/// `_S5_`, `_PIC` and `\_SB.PCI0` with `_PRT` (slots 1..=31 -> GSIs 16..=23, or
/// SeaBIOS Q35 PIC IRQs 10/11 when `bios` is true and `_PIC(0)` is active).
/// The addresses for PCI devices are only needed with firmware.
fn dsdt(
    window: Option<Range<u64>>,
    windows: bool,
    has_tpm: bool,
    ecam: u64,
    bios: bool,
) -> Vec<u8> {
    let mut dsdt = vec![0u8; 36];
    dsdt.extend_from_slice(b"\x08_S5_\x12\x06\x02\x0a\x05\x0a\x05");
    if bios {
        // Name (PICM, Zero)
        dsdt.extend_from_slice(&[0x08, b'P', b'I', b'C', b'M', 0x00]);
        // Method (_PIC, 1, NotSerialized) { Store (Arg0, PICM) }
        dsdt.extend(aml(&[0x14], b"_PIC\x01\x70\x68PICM"));
    } else {
        // Method (_PIC, 1) {}
        dsdt.extend_from_slice(&[0x14, 0x06, b'_', b'P', b'I', b'C', 0x01]);
    }

    let mut pci = b"PCI0\x08_HID\x0dPNP0A03\0\x08_ADR\0\x08_BBN\0\x08_UID\0".to_vec();
    let apic_prt = prt_package(|slot| 16 + ((slot - 1) & 7) as u8);
    if bios {
        // SeaBIOS Q35 mch_pci_slot_get_irq: pci_irqs[(pin-1 + slot) & 3] with {10, 10, 11, 11}.
        let pic_prt = prt_package(|slot| [10u8, 10, 11, 11][(slot as usize) & 3]);
        let if_apic = aml(&[0xa0], &[&b"\\PICM"[..], &[0xa4], &apic_prt].concat());
        let prt_method = aml(
            &[0x14],
            &[&b"_PRT\x00"[..], &if_apic, &[0xa4], &pic_prt].concat(),
        );
        pci.extend(prt_method);
    } else {
        pci.extend_from_slice(b"\x08_PRT");
        pci.extend(apic_prt);
    }
    if let Some(window) = &window {
        pci.extend(pci_resources(window, bios));
    }
    if windows {
        pci.extend(legacy_bridge(bios));
    }

    let mut scope = b"\\_SB_".to_vec();
    scope.extend(aml(&[0x5b, 0x82], &pci));
    if windows {
        scope.extend(reserved_memory(ecam));
    } else if window.is_some() {
        scope.extend(ps2_devices());
    }
    if has_tpm {
        scope.extend(tpm_device());
    }
    dsdt.extend(aml(&[0x10], &scope));
    table(b"DSDT", dsdt)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::partition::u32_at;
    use std::collections::BTreeMap;

    /// Walk the structures as Linux does: type, data and strings.
    fn structures(tables: &[u8]) -> Vec<(u8, &[u8], Vec<&str>)> {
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
            let strings = str::from_utf8(&tables[at + len..end]).unwrap();
            found.push((kind, &tables[at..at + len], strings.split('\0').collect()));
            at = end + 2;
        }
        assert_eq!(at, tables.len());
        found
    }

    #[test]
    fn smbios_lists_the_memory_for_the_firmware() {
        let gib = |n: u64| n << 30;
        for (ram, ranges) in [
            (gib(2), vec![(0, gib(2) - 1)]),
            (gib(8), vec![(0, gib(3) - 1), (gib(4), gib(9) - 1)]),
        ] {
            let (_, tables) = smbios(0, ram, LOW_LIMIT, None, &["text"], false);
            let found = structures(&tables);
            let word =
                |data: &[u8], at: usize| u64::from_le_bytes(data[at..at + 8].try_into().unwrap());
            let listed: Vec<_> = found
                .iter()
                .filter(|s| s.0 == 19)
                .map(|s| (word(s.1, 15), word(s.1, 23)))
                .collect();
            assert_eq!(listed, ranges);
            let module = found.iter().find(|s| s.0 == 17).unwrap().1;
            let size = u16::from_le_bytes(module[12..14].try_into().unwrap());
            assert_eq!(u64::from(size), ram >> 20);
            assert_eq!(u32_at(module, 28), 0);
            assert_eq!(found.last().unwrap().0, 127);
        }
    }

    #[test]
    fn smbios_sets_type17_size_for_small_ram() {
        let gib = |n: u64| n << 30;
        for smbios_21 in [false, true] {
            for (ram, expected_size, expected_ext) in [
                (gib(2), 2048u16, 0u32),
                (gib(6), 6144u16, 0u32),
                (gib(8), 8192u16, 0u32),
                (gib(32), 0x7fffu16, 32768u32),
            ] {
                let (_, tables) = smbios(0, ram, LOW_LIMIT, None, &[], smbios_21);
                let found = structures(&tables);
                let module = found.iter().find(|s| s.0 == 17).unwrap().1;
                let size = u16::from_le_bytes(module[12..14].try_into().unwrap());
                assert_eq!(size, expected_size);
                assert_eq!(u32_at(module, 28), expected_ext);
            }
        }
    }

    #[test]
    fn smbios_describes_a_virtual_machine() {
        let r = Ram::new(8 << 20).unwrap();
        place(&r, 1).unwrap();
        let entry = r.read::<24>(0xf0000).unwrap();
        assert_eq!((&entry[..5], checksum(&entry)), (&b"_SM3_"[..], 0));
        let mut tables = vec![0; u32_at(&entry, 12) as usize];
        let start = u32_at(&entry, 16) as u64;
        r.get(start, &mut tables).unwrap();
        let found = structures(&tables);
        assert_eq!(found.iter().find(|s| s.0 == 3).unwrap().1[5], 1);
        let found: Vec<_> = found.into_iter().map(|s| (s.0, s.2)).collect();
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
    fn tables_of_direct_vms_never_change() -> Result<()> {
        let hash = |cpus| -> Result<u32> {
            let ram = Ram::new(8 << 20)?;
            place(&ram, cpus)?;
            let mut tables = vec![0; 0x20000];
            ram.get(0xe0000, &mut tables)?;
            Ok(crc32fast::hash(&tables))
        };
        assert_eq!(
            [hash(1)?, hash(2)?, hash(8)?],
            [4213315025, 2118167744, 477774238]
        );
        Ok(())
    }

    /// Do what the firmware does with the files.
    #[test]
    fn tables_of_uefi_vms_with_linux_do_not_change() {
        let hash = |gib: usize, cpus| {
            let strings = ["one".to_owned(), "two".to_owned()];
            let mut all = Vec::new();
            for (name, data) in files(gib << 30, cpus, None, false, false, &strings) {
                all.extend(name.as_bytes());
                all.extend(data);
            }
            crc32fast::hash(&all)
        };
        // Updated in v0.30 for spec-compliant SMBIOS 3.0 Type 17 Size (< 32 GiB RAM).
        assert_eq!(
            [hash(2, 1), hash(4, 4), hash(16, 8)],
            [243840759, 768575782, 3141361142]
        );
    }

    #[test]
    fn firmware_finds_valid_tables() {
        for windows in [None, Some([7; 16])] {
            for tpm in [false, true] {
                check_files(files(4 << 30, 2, windows, tpm, false, &[]), tpm, false);
            }
            check_files(files(4 << 30, 2, windows, false, true, &[]), false, true);
        }
    }

    fn check_files(files: Vec<(&str, Vec<u8>)>, tpm: bool, bios: bool) {
        let mut files: BTreeMap<_, _> = files.into_iter().collect();
        let anchor = &files["etc/smbios/smbios-anchor"];
        if bios {
            assert_eq!(anchor.len(), 31);
            assert_eq!((&anchor[..4], checksum(anchor)), (&b"_SM_"[..], 0));
            assert_eq!(
                (&anchor[16..21], checksum(&anchor[16..])),
                (&b"_DMI_"[..], 0)
            );
        } else {
            assert_eq!(anchor.len(), 24);
            assert_eq!((&anchor[..5], checksum(anchor)), (&b"_SM3_"[..], 0));
        }
        let script = files.remove("etc/table-loader").unwrap();
        let base = |name: &str| {
            if name == "etc/acpi/rsdp" {
                0xf0000
            } else {
                0x7fff_0000u32
            }
        };
        for command in script.chunks(128) {
            let name = |at: usize| {
                let end = command[at..].iter().position(|b| *b == 0).unwrap();
                str::from_utf8(&command[at..at + end]).unwrap().to_owned()
            };
            let word =
                |at: usize| u32::from_le_bytes(command[at..at + 4].try_into().unwrap()) as usize;
            match word(0) {
                1 => assert!(files.contains_key(name(4).as_str())),
                2 => {
                    let (at, target) = (word(116), name(60));
                    let size = command[120];
                    let file = files.get_mut(name(4).as_str()).unwrap();
                    match size {
                        4 => {
                            let old = u32::from_le_bytes(file[at..at + 4].try_into().unwrap());
                            file[at..at + 4].copy_from_slice(&(old + base(&target)).to_le_bytes());
                        }
                        8 => {
                            let old = u64::from_le_bytes(file[at..at + 8].try_into().unwrap());
                            file[at..at + 8]
                                .copy_from_slice(&(old + u64::from(base(&target))).to_le_bytes());
                        }
                        _ => panic!("pointer size {size}"),
                    }
                }
                3 => {
                    let (at, start, len) = (word(60), word(64), word(68));
                    let file = files.get_mut(name(4).as_str()).unwrap();
                    file[at] = checksum(&file[start..start + len]);
                }
                command => panic!("command {command}"),
            }
        }
        let root = &files["etc/acpi/rsdp"];
        assert_eq!(checksum(root), 0);
        let tables = &files["etc/acpi/tables"];
        let word = |b: &[u8], at: usize| u32::from_le_bytes(b[at..at + 4].try_into().unwrap());
        let table = |address: u32| {
            let at = (address - base("etc/acpi/tables")) as usize;
            let table = &tables[at..at + word(tables, at + 4) as usize];
            assert!(&table[..4] == b"FACS" || checksum(table) == 0);
            table
        };
        let rsdt = table(word(root, 16));
        let names = rsdt[36..].chunks(4).map(|at| &table(word(at, 0))[..4]);
        let mut expected = vec![b"FACP", b"APIC", b"MCFG"];
        expected.extend(tpm.then_some(b"TPM2"));
        assert_eq!(names.collect::<Vec<_>>(), expected);
        let fadt = table(word(rsdt, 36));
        assert_eq!(fadt[109], if bios { 0b011 } else { 0b111 });
        let mcfg_table = table(word(rsdt, 44));
        assert_eq!(
            u64::from_le_bytes(mcfg_table[44..52].try_into().unwrap()),
            if bios { BIOS_ECAM_BASE } else { ECAM_BASE }
        );
        assert_eq!(&table(word(fadt, 36))[..4], b"FACS");
        let x_facs = u64::from_le_bytes(fadt[132..140].try_into().unwrap());
        let x_dsdt = u64::from_le_bytes(fadt[140..148].try_into().unwrap());
        if bios {
            assert_eq!(x_facs, u64::from(word(fadt, 36)));
            assert_eq!(x_dsdt, u64::from(word(fadt, 40)));
        } else {
            assert_eq!(x_facs, 0);
            assert_eq!(x_dsdt, 0);
        }
        let dsdt = table(word(fadt, 40));
        assert_eq!(&dsdt[..4], b"DSDT");
        assert_eq!(dsdt.windows(8).any(|w| w == b"MSFT0101"), tpm);
        assert_eq!(dsdt.windows(4).any(|w| w == b"_DSM"), tpm);
        let vga_window = [0x87u8, 23, 0, 0, 0x0c, 1]
            .into_iter()
            .chain(
                [0u32, 0x000a_0000, 0x000b_ffff, 0, 0x0002_0000]
                    .into_iter()
                    .flat_map(u32::to_le_bytes),
            )
            .collect::<Vec<_>>();
        assert_eq!(
            dsdt.windows(vga_window.len()).any(|w| w == vga_window),
            bios
        );
    }

    #[test]
    fn acpi_checksums() {
        let r = Ram::new(8 << 20).unwrap();
        for n in 1..=bluevm_core::MAX_CPUS {
            place(&r, n).unwrap();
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

    #[test]
    fn bios_dsdt_switches_prt_by_pic_mode() {
        let dsdt = dsdt(
            Some(pci_window(2 << 30, true)),
            false,
            false,
            BIOS_ECAM_BASE,
            true,
        );
        assert_eq!(&dsdt[..4], b"DSDT");
        assert_eq!(checksum(&dsdt), 0);
        assert!(dsdt.windows(4).any(|w| w == b"PICM"));
        assert!(dsdt.windows(4).any(|w| w == b"_PIC"));
        assert!(dsdt.windows(4).any(|w| w == b"_PRT"));
        assert!(dsdt.windows(5).any(|w| w == b"\\PICM"));
    }
}
