use super::*;
use bluevm_core::InstallerId;
use std::{
    path::Path,
    process::Command,
    time::{Duration, Instant},
};

mod edits;
mod growth;
mod snapshots;
mod suspend;

thread_local! {
    /// More kernel arguments for VMs that this thread boots.
    pub static ARGS: std::cell::RefCell<String> = Default::default();
    /// The same for VMs with UEFI firmware: strings in their SMBIOS tables.
    pub static STRINGS: std::cell::RefCell<Vec<String>> = Default::default();
}

/// How the VMs of the live tests start: `BLUEVM_TEST_FIRMWARE=uefi`.
fn firmware() -> Firmware {
    std::env::var("BLUEVM_TEST_FIRMWARE").map_or(Firmware::Direct, |name| name.parse().unwrap())
}

/// `BLUEVM_TEST_SECURITY=on` gives them a TPM and Secure Boot as well.
fn security() -> Option<bool> {
    std::env::var("BLUEVM_TEST_SECURITY")
        .ok()
        .map(|on| on == "on")
}

/// Lets a guest with UEFI firmware write its kernel's messages to the serial
/// port, where other guests have them.
fn kernel_log() -> Vec<String> {
    let unit = "[Unit]\nDefaultDependencies=no\nAfter=systemd-journald.service\n[Service]\nStandardOutput=file:/dev/ttyS0\nExecStart=journalctl -kf -n all -o cat\n";
    vec![
        crate::firmware::credential("systemd.extra-unit.bluevm-log.service", unit),
        crate::firmware::credential(
            "systemd.unit-dropin.sysinit.target",
            "[Unit]\nWants=bluevm-log.service\n",
        ),
    ]
}

#[test]
#[ignore = "requires WHP and CPU virtualization"]
fn whp_serial() -> Result<()> {
    supervised("tests::whp_serial", [1], 15, |_, _| smoke_test())
}

#[test]
#[ignore = "requires WHP and CPU virtualization"]
fn whp_secondary_exit() -> Result<()> {
    supervised("tests::whp_secondary_exit", [3], 15, |_, cpus| {
        use whp::abi::*;
        // CPU 0 spins. CPU 1 emits a serial byte then triggers a reboot or
        // an unsupported port instruction. CPU 2 stays in startup suspend.
        for fault in [false, true] {
            let m = Machine::new(8, cpus, Default::default())?;
            m.ram.put(0x10000, &[0xeb, 0xfe])?;
            m.enter(0x10000, 0)?;
            let mut ap = vec![0xba, 0xf8, 3, 0xb0, b'A', 0xee]; // out COM1, 'A'
            if fault {
                ap.push(0x6e); // outsb
            } else {
                ap.extend_from_slice(&[0xb0, 0xfe, 0xe6, 0x64]); // i8042 reset
            }
            ap.extend_from_slice(&[0xeb, 0xfe]);
            m.ram.put(0x20000, &ap)?;
            m.partition.interrupt(
                WHvX64InterruptTypeSipi,
                WHvX64InterruptDestinationModePhysical,
                WHvX64InterruptTriggerModeEdge,
                1,
                0x20,
            )?;
            let serial = tempfile::tempfile()?;
            let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});
            let pci = pci::Pci::new(
                bluevm_core::Disk::raw(tempfile::tempfile()?)?,
                crate::pci::Drives::Virtio(None),
                None,
                None,
                None,
                None,
                serial::Serial::new(None, Default::default()),
                cpus,
                wake,
            )?;
            let sink = Arc::new(ioapic::WhpInterruptSink(m.partition.clone()));
            let board = Board::new(pci, serial.try_clone()?, sink);
            let (_tx, rx) = std::sync::mpsc::channel();
            let result = cpu::run(
                &m,
                board,
                &rx,
                &DisplayState::default(),
                &mut |_, _, _, _| {},
                &mut |_| {},
                &mut || {},
            );
            assert_eq!(serial.metadata()?.len(), 1);
            if fault {
                let error = format!("{:#}", result.err().unwrap());
                assert!(
                    error.contains("vCPU 1 failed") && error.contains("unsupported I/O"),
                    "{error}"
                );
            } else {
                let (exit, board) = result?;
                assert_eq!(exit, Exit::Reboot);
                board.pci.close()?;
            }
        }
        Ok(())
    })
}

#[test]
#[ignore = "requires WHP and CPU virtualization"]
fn whp_instruction_in_two_pages() -> Result<()> {
    supervised("tests::whp_instruction_in_two_pages", [1], 15, |_, cpus| {
        for first in 1..3 {
            let m = Machine::new(8, cpus, Default::default())?;
            // Read the version of the I/O APIC, with this many bytes of the
            // instruction in the first page.
            let mut code = vec![0xb8, 0x00, 0x00, 0xc0, 0xfe]; // mov eax, 0xfec00000
            code.extend_from_slice(&[0xc7, 0x00, 0x01, 0x00, 0x00, 0x00]); // mov dword [eax], 1
            let start = 0x11000 - first - code.len() as u64;
            code.extend_from_slice(&[0x8b, 0x40, 0x10]); // mov eax, [eax+0x10]
            code.extend_from_slice(&[0xa3, 0x00, 0x00, 0x03, 0x00]); // mov [0x30000], eax
            code.extend_from_slice(&[0xb0, 0xfe, 0xe6, 0x64, 0xeb, 0xfe]); // i8042 reset
            m.ram.put(start, &code)?;
            m.enter(start, 0)?;
            let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});
            let pci = pci::Pci::new(
                bluevm_core::Disk::raw(tempfile::tempfile()?)?,
                crate::pci::Drives::Virtio(None),
                None,
                None,
                None,
                None,
                serial::Serial::new(None, Default::default()),
                cpus,
                wake,
            )?;
            let sink = Arc::new(ioapic::WhpInterruptSink(m.partition.clone()));
            let board = Board::new(pci, tempfile::tempfile()?, sink);
            let (_tx, rx) = std::sync::mpsc::channel();
            let (exit, board) = cpu::run(
                &m,
                board,
                &rx,
                &DisplayState::default(),
                &mut |_, _, _, _| {},
                &mut |_| {},
                &mut || {},
            )?;
            assert_eq!(exit, Exit::Reboot);
            board.pci.close()?;
            let version = u32::from_le_bytes(m.ram.read(0x30000)?);
            assert_eq!(version >> 16, 23, "{version:#x}");
        }
        Ok(())
    })
}

#[test]
#[ignore = "requires WHP and CPU virtualization"]
fn whp_ioapic_and_msix() -> Result<()> {
    supervised("tests::whp_ioapic_and_msix", [2], 15, |_, cpus| {
        use whp::abi::*;
        let m = Machine::new(8, cpus, Default::default())?;
        // CPU 0 enters 32-bit flat protected mode and spins.
        m.ram.put(0x10000, &[0xeb, 0xfe])?;
        m.enter(0x10000, 0)?;

        // Shared GDT at 0x500 (same as Machine::enter: 0x10 = code, 0x18 = data)
        // and GDTR pointer at 0x520.
        m.ram.put(0x520, &31u16.to_le_bytes())?;
        m.ram.put(0x522, &0x500u32.to_le_bytes())?;

        // 32-bit IDT at 0x600 covering vectors 0x00..=0x41, IDTR pointer at 0x900.
        let put_gate = |ram: &machine::Ram, vec: u8, handler: u32| -> Result<()> {
            let mut gate = [0u8; 8];
            gate[0..2].copy_from_slice(&(handler as u16).to_le_bytes());
            gate[2..4].copy_from_slice(&0x10u16.to_le_bytes()); // code selector
            gate[5] = 0x8e; // present, DPL=0, 32-bit interrupt gate
            gate[6..8].copy_from_slice(&((handler >> 16) as u16).to_le_bytes());
            ram.put(0x600 + u64::from(vec) * 8, &gate)
        };
        put_gate(&m.ram, 0x40, 0x20180)?; // I/O APIC level-triggered IRQ 4
        put_gate(&m.ram, 0x41, 0x201c0)?; // virtio-rng MSI-X edge vector
        m.ram.put(0x900, &((0x42u16 * 8 - 1).to_le_bytes()))?;
        m.ram.put(0x902, &0x600u32.to_le_bytes())?;

        // Pre-populate virtio-rng queue 0 descriptor/avail ring at 0x40000/0x41000.
        let entropy_gpa = 0x43000u64;
        m.ram.put(0x40000, &entropy_gpa.to_le_bytes())?;
        m.ram.put(0x40008, &32u32.to_le_bytes())?;
        m.ram.put(0x4000c, &2u16.to_le_bytes())?; // VRING_DESC_F_WRITE
        m.ram.put(0x41002, &1u16.to_le_bytes())?; // avail.idx = 1
        m.ram.put(0x41004, &0u16.to_le_bytes())?; // avail.ring[0] = 0

        // Real-mode AP trampoline at 0x20000 -> protected mode at 0x20030.
        let rm: [u8; 31] = [
            0xfa, // cli
            0x31, 0xc0, // xor ax, ax
            0x8e, 0xd8, // mov ds, ax
            0x0f, 0x01, 0x16, 0x20, 0x05, // lgdt [0x520]
            0x0f, 0x01, 0x1e, 0x00, 0x09, // lidt [0x900]
            0x0f, 0x20, 0xc0, // mov eax, cr0
            0x0c, 0x01, // or al, 1
            0x0f, 0x22, 0xc0, // mov cr0, eax
            0x66, 0xea, 0x30, 0x00, 0x02, 0x00, 0x10, 0x00, // jmp 0x10:0x20030
        ];
        m.ram.put(0x20000, &rm)?;

        let mut pm = Vec::new();
        let emit_mov_m32 = |v: &mut Vec<u8>, addr: u32, imm: u32| {
            v.extend_from_slice(&[0xc7, 0x05]);
            v.extend_from_slice(&addr.to_le_bytes());
            v.extend_from_slice(&imm.to_le_bytes());
        };
        let emit_out32 = |v: &mut Vec<u8>, port: u16, imm: u32| {
            v.extend_from_slice(&[0x66, 0xba]);
            v.extend_from_slice(&port.to_le_bytes());
            v.push(0xb8);
            v.extend_from_slice(&imm.to_le_bytes());
            v.push(0xef);
        };
        let emit_out16 = |v: &mut Vec<u8>, port: u16, imm: u16| {
            v.extend_from_slice(&[0x66, 0xba]);
            v.extend_from_slice(&port.to_le_bytes());
            v.extend_from_slice(&[0x66, 0xb8]);
            v.extend_from_slice(&imm.to_le_bytes());
            v.extend_from_slice(&[0x66, 0xef]);
        };
        let emit_out8 = |v: &mut Vec<u8>, port: u16, imm: u8| {
            v.extend_from_slice(&[0x66, 0xba]);
            v.extend_from_slice(&port.to_le_bytes());
            v.extend_from_slice(&[0xb0, imm, 0xee]);
        };
        // Load flat data segments and stack.
        pm.extend_from_slice(&[
            0x66, 0xb8, 0x18, 0x00, // mov ax, 0x18
            0x8e, 0xd8, // mov ds, ax
            0x8e, 0xc0, // mov es, ax
            0x8e, 0xd0, // mov ss, ax
            0xbc, 0x00, 0x90, 0x00, 0x00, // mov esp, 0x9000
        ]);
        // Enable LAPIC spurious interrupt vector register (bit 8 = 1, vector 0xff).
        emit_mov_m32(&mut pm, 0xfee0_00f0, 0x1ff);
        // Program I/O APIC pin 4 (reg 0x18/0x19) -> vector 0x40, level-triggered, physical dest 1.
        emit_mov_m32(&mut pm, 0xfec0_0000, 0x18);
        emit_mov_m32(&mut pm, 0xfec0_0010, 0x0000_8040);
        emit_mov_m32(&mut pm, 0xfec0_0000, 0x19);
        emit_mov_m32(&mut pm, 0xfec0_0010, 0x0100_0000);
        // Enable COM1 THRE interrupt (triggers I/O APIC pin 4 level-high).
        emit_out8(&mut pm, 0x3f9, 0x02);
        // Enable virtio-rng (slot 9) PCI IO+MEM+BM+INTxDisable (0x0407) and MSI-X (offset 0x98).
        emit_out32(&mut pm, 0xcf8, 0x8000_4804);
        emit_out16(&mut pm, 0xcfc, 0x0407);
        emit_out32(&mut pm, 0xcf8, 0x8000_4898);
        emit_out16(&mut pm, 0xcfe, 0x8000);
        // Program BAR1 MSI-X table entry 1 (0xe000_9010) -> vector 0x41, physical dest APIC ID 1.
        emit_mov_m32(&mut pm, 0xe000_9010, 0xfee0_1000);
        emit_mov_m32(&mut pm, 0xe000_9014, 0);
        emit_mov_m32(&mut pm, 0xe000_9018, 0x41);
        emit_mov_m32(&mut pm, 0xe000_901c, 0);
        // Configure virtio-rng BAR0 (0x1800): FEATURES_OK + queue 0 + MSI-X vector 1 + DRIVER_OK.
        emit_out32(&mut pm, 0x1808, 1); // driver_feature_select = 1
        emit_out32(&mut pm, 0x180c, 1); // VIRTIO_F_VERSION_1
        emit_out8(&mut pm, 0x1814, 0x0b); // ACKNOWLEDGE | DRIVER | FEATURES_OK
        emit_out16(&mut pm, 0x1816, 0); // queue_select = 0
        emit_out16(&mut pm, 0x1818, 4); // queue_size = 4
        emit_out16(&mut pm, 0x181a, 1); // queue_msix_vector = 1
        emit_out32(&mut pm, 0x1820, 0x40000); // desc_lo
        emit_out32(&mut pm, 0x1828, 0x41000); // avail_lo
        emit_out32(&mut pm, 0x1830, 0x42000); // used_lo
        emit_out16(&mut pm, 0x181c, 1); // queue_enable = 1
        emit_out8(&mut pm, 0x1814, 0x0f); // DRIVER_OK
        // Kick queue 0 -> fires MSI-X vector 0x41 to APIC ID 1 and fills entropy buffer.
        emit_out16(&mut pm, 0x1838, 0);
        // Wait atomically: keep IF=0 while checking both flags; `sti; hlt`
        // keeps interrupts masked until `hlt` enters sleep (no lost wakeup).
        let loop_off = pm.len();
        pm.push(0xfa); // cli
        pm.extend_from_slice(&[
            0x80, 0x3d, 0x04, 0x00, 0x03, 0x00, 0x00, // cmp byte [0x30004], 0
            0x74, 0x00, // je wait (patched below)
            0x80, 0x3d, 0x08, 0x00, 0x03, 0x00, 0x00, // cmp byte [0x30008], 0
            0x75, 0x00, // jne done (patched below)
        ]);
        let wait_off = pm.len();
        pm.extend_from_slice(&[0xfb, 0xf4]); // sti; hlt
        let jmp_rel = (loop_off as i32 - (pm.len() as i32 + 2)) as i8;
        pm.extend_from_slice(&[0xeb, jmp_rel as u8]); // jmp loop
        let done_off = pm.len();
        pm[loop_off + 9] = (wait_off - (loop_off + 10)) as u8;
        pm[loop_off + 18] = (done_off - (loop_off + 19)) as u8;
        // ACPI PM1a S5 poweroff (0x604 = 0x2000).
        emit_out16(&mut pm, 0x604, 0x2000);
        pm.extend_from_slice(&[0xeb, 0xfe]);
        assert!(pm.len() <= 0x150, "pm code too large: {}", pm.len());
        m.ram.put(0x20030, &pm)?;

        // ISR 0x40 at 0x20180: read COM1 IIR to deassert IRQ 4, mark [0x30004]=1, LAPIC EOI.
        let mut isr40 = Vec::new();
        isr40.extend_from_slice(&[0x50, 0x52]); // push eax, edx
        isr40.extend_from_slice(&[0x66, 0xba, 0xfa, 0x03, 0xec]); // mov dx, 0x3fa; in al, dx
        isr40.extend_from_slice(&[0xc6, 0x05, 0x04, 0x00, 0x03, 0x00, 0x01]); // mov byte [0x30004], 1
        emit_mov_m32(&mut isr40, 0xfee0_00b0, 0); // LAPIC EOI (triggers ExitReason::ApicEoi)
        isr40.extend_from_slice(&[0x5a, 0x58, 0xcf]); // pop edx, eax; iretd
        m.ram.put(0x20180, &isr40)?;

        // ISR 0x41 at 0x201c0: mark [0x30008]=1, LAPIC EOI.
        let mut isr41 = Vec::new();
        isr41.extend_from_slice(&[0xc6, 0x05, 0x08, 0x00, 0x03, 0x00, 0x01]); // mov byte [0x30008], 1
        emit_mov_m32(&mut isr41, 0xfee0_00b0, 0);
        isr41.push(0xcf); // iretd
        m.ram.put(0x201c0, &isr41)?;

        m.partition.interrupt(
            WHvX64InterruptTypeSipi,
            WHvX64InterruptDestinationModePhysical,
            WHvX64InterruptTriggerModeEdge,
            1,
            0x20,
        )?;
        let serial = tempfile::tempfile()?;
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});
        let pci = pci::Pci::new(
            bluevm_core::Disk::raw(tempfile::tempfile()?)?,
            crate::pci::Drives::Virtio(None),
            None,
            None,
            None,
            None,
            serial::Serial::new(None, Default::default()),
            cpus,
            wake,
        )?;
        let sink = Arc::new(ioapic::WhpInterruptSink(m.partition.clone()));
        let board = Board::new(pci, serial, sink);
        let (_tx, rx) = std::sync::mpsc::channel();
        let (exit, board) = cpu::run(
            &m,
            board,
            &rx,
            &DisplayState::default(),
            &mut |_, _, _, _| {},
            &mut |_| {},
            &mut || {},
        )?;
        assert_eq!(exit, Exit::Off);
        board.pci.close()?;

        let mut flags = [0u8; 8];
        m.ram.get(0x30004, &mut flags)?;
        assert_eq!(
            flags[0], 1,
            "CPU 1 did not receive I/O APIC level vector 0x40"
        );
        assert_eq!(flags[4], 1, "CPU 1 did not receive MSI-X vector 0x41");
        let mut entropy = [0u8; 32];
        m.ram.get(entropy_gpa, &mut entropy)?;
        assert_ne!(entropy, [0u8; 32], "virtio-rng did not fill entropy buffer");
        Ok(())
    })
}

#[test]
#[ignore = "requires WHP and BLUEVM_TEST_ISO"]
fn live_boot() -> Result<()> {
    boot_matrix(
        "tests::live_boot",
        InstallerId::Debian,
        bluevm_core::Network::offline(),
        bluevm_core::DisplayMode::Framebuffer,
        bluevm_core::AudioMode::Off,
        bluevm_core::ClipboardMode::Off,
        false,
    )
}

#[test]
#[ignore = "requires WHP and BLUEVM_TEST_ISO"]
fn live_boot_nat() -> Result<()> {
    boot_matrix(
        "tests::live_boot_nat",
        InstallerId::Debian,
        bluevm_core::Network::default(),
        bluevm_core::DisplayMode::Gpu,
        bluevm_core::AudioMode::On,
        bluevm_core::ClipboardMode::Bidirectional,
        false,
    )
}

#[test]
#[ignore = "requires WHP and BLUEVM_TEST_UBUNTU_ISO"]
fn ubuntu_live_boot() -> Result<()> {
    boot_matrix(
        "tests::ubuntu_live_boot",
        InstallerId::Ubuntu,
        bluevm_core::Network::offline(),
        bluevm_core::DisplayMode::Framebuffer,
        bluevm_core::AudioMode::Off,
        bluevm_core::ClipboardMode::Off,
        false,
    )
}

#[test]
#[ignore = "requires WHP and BLUEVM_TEST_UBUNTU_ISO"]
fn ubuntu_live_boot_nat() -> Result<()> {
    boot_matrix(
        "tests::ubuntu_live_boot_nat",
        InstallerId::Ubuntu,
        bluevm_core::Network::default(),
        bluevm_core::DisplayMode::Gpu,
        bluevm_core::AudioMode::On,
        bluevm_core::ClipboardMode::Bidirectional,
        false,
    )
}

#[test]
#[ignore = "requires WHP and BLUEVM_TEST_FEDORA_ISO"]
fn fedora_live_boot() -> Result<()> {
    boot_matrix(
        "tests::fedora_live_boot",
        InstallerId::Fedora,
        bluevm_core::Network::offline(),
        bluevm_core::DisplayMode::Framebuffer,
        bluevm_core::AudioMode::Off,
        bluevm_core::ClipboardMode::Off,
        false,
    )
}

#[test]
#[ignore = "requires WHP and BLUEVM_TEST_FEDORA_ISO"]
fn fedora_live_boot_nat() -> Result<()> {
    boot_matrix(
        "tests::fedora_live_boot_nat",
        InstallerId::Fedora,
        bluevm_core::Network::default(),
        bluevm_core::DisplayMode::Gpu,
        bluevm_core::AudioMode::On,
        bluevm_core::ClipboardMode::Bidirectional,
        false,
    )
}

#[test]
#[ignore = "requires WHP and BLUEVM_TEST_CUSTOM_ISO"]
fn custom_live_boot() -> Result<()> {
    boot_matrix(
        "tests::custom_live_boot",
        InstallerId::Other,
        bluevm_core::Network::default(),
        bluevm_core::DisplayMode::Gpu,
        bluevm_core::AudioMode::On,
        bluevm_core::ClipboardMode::Bidirectional,
        false,
    )
}

#[test]
#[ignore = "requires WHP and BLUEVM_TEST_ISO"]
fn live_boot_suspend() -> Result<()> {
    boot_matrix(
        "tests::live_boot_suspend",
        InstallerId::Debian,
        bluevm_core::Network::offline(),
        bluevm_core::DisplayMode::Framebuffer,
        bluevm_core::AudioMode::Off,
        bluevm_core::ClipboardMode::Off,
        true,
    )
}

#[test]
#[ignore = "requires WHP and BLUEVM_TEST_ISO"]
fn live_boot_nat_suspend() -> Result<()> {
    boot_matrix(
        "tests::live_boot_nat_suspend",
        InstallerId::Debian,
        bluevm_core::Network::default(),
        bluevm_core::DisplayMode::Gpu,
        bluevm_core::AudioMode::On,
        bluevm_core::ClipboardMode::Bidirectional,
        true,
    )
}

#[test]
#[ignore = "requires WHP and BLUEVM_TEST_UBUNTU_ISO"]
fn ubuntu_live_boot_suspend() -> Result<()> {
    boot_matrix(
        "tests::ubuntu_live_boot_suspend",
        InstallerId::Ubuntu,
        bluevm_core::Network::offline(),
        bluevm_core::DisplayMode::Framebuffer,
        bluevm_core::AudioMode::Off,
        bluevm_core::ClipboardMode::Off,
        true,
    )
}

#[test]
#[ignore = "requires WHP and BLUEVM_TEST_UBUNTU_ISO"]
fn ubuntu_live_boot_nat_suspend() -> Result<()> {
    boot_matrix(
        "tests::ubuntu_live_boot_nat_suspend",
        InstallerId::Ubuntu,
        bluevm_core::Network::default(),
        bluevm_core::DisplayMode::Gpu,
        bluevm_core::AudioMode::On,
        bluevm_core::ClipboardMode::Bidirectional,
        true,
    )
}

#[test]
#[ignore = "requires WHP and BLUEVM_TEST_FEDORA_ISO"]
fn fedora_live_boot_suspend() -> Result<()> {
    boot_matrix(
        "tests::fedora_live_boot_suspend",
        InstallerId::Fedora,
        bluevm_core::Network::offline(),
        bluevm_core::DisplayMode::Framebuffer,
        bluevm_core::AudioMode::Off,
        bluevm_core::ClipboardMode::Off,
        true,
    )
}

#[test]
#[ignore = "requires WHP and BLUEVM_TEST_FEDORA_ISO"]
fn fedora_live_boot_nat_suspend() -> Result<()> {
    boot_matrix(
        "tests::fedora_live_boot_nat_suspend",
        InstallerId::Fedora,
        bluevm_core::Network::default(),
        bluevm_core::DisplayMode::Gpu,
        bluevm_core::AudioMode::On,
        bluevm_core::ClipboardMode::Bidirectional,
        true,
    )
}

#[test]
#[ignore = "requires WHP and BLUEVM_TEST_CUSTOM_ISO"]
fn custom_live_boot_suspend() -> Result<()> {
    boot_matrix(
        "tests::custom_live_boot_suspend",
        InstallerId::Other,
        bluevm_core::Network::default(),
        bluevm_core::DisplayMode::Gpu,
        bluevm_core::AudioMode::On,
        bluevm_core::ClipboardMode::Bidirectional,
        true,
    )
}

fn boot_matrix(
    test: &str,
    installer: InstallerId,
    config: bluevm_core::Network,
    display: bluevm_core::DisplayMode,
    audio: bluevm_core::AudioMode,
    clipboard: bluevm_core::ClipboardMode,
    suspend: bool,
) -> Result<()> {
    let counts: &[u32] = if suspend {
        &[1, 2, 4, 8]
    } else {
        &[1, 2, 3, 4, 5, 6, 7, 8]
    };
    supervised(
        test,
        counts.iter().copied(),
        if installer == InstallerId::Ubuntu {
            300
        } else {
            180
        },
        |dir, cpus| {
            check_boot(
                installer,
                config,
                display,
                audio,
                clipboard,
                bluevm_core::Library::at(dir.to_owned())?,
                cpus,
                suspend,
            )
        },
    )
}
// Run each hardware case in a child so a stuck WHP call or worker join
// cannot defeat the timeout. The parent owns the disposable disk.
fn supervised(
    test: &str,
    counts: impl IntoIterator<Item = u32>,
    seconds: u64,
    run_case: impl FnOnce(&Path, u32) -> Result<()>,
) -> Result<()> {
    if let Some(dir) = std::env::var_os("BLUEVM_BOOT_TMP") {
        let cpus = std::env::var("BLUEVM_BOOT_CPUS")?.parse()?;
        let root = Path::new(&dir);
        eprintln!("Running {test} with {cpus} vCPU(s)");
        bluevm_core::log_to(std::io::stderr);
        run_case(root, cpus)?;
        // A test binary also exits successfully if the filter matched nothing.
        std::fs::write(root.join("passed"), [])?;
        return Ok(());
    }
    for cpus in counts {
        let root = tempfile::tempdir()?;
        let mut child = Command::new(std::env::current_exe()?)
            .args(["--exact", test, "--ignored", "--nocapture"])
            .env("BLUEVM_BOOT_TMP", root.path())
            .env("BLUEVM_BOOT_CPUS", cpus.to_string())
            .spawn()?;
        let start = Instant::now();
        loop {
            if let Some(status) = child.try_wait()? {
                ensure!(
                    status.success() && root.path().join("passed").is_file(),
                    "{test} failed with {cpus} vCPU(s)"
                );
                break;
            }
            if start.elapsed() > Duration::from_secs(seconds) {
                child.kill()?;
                child.wait()?;
                anyhow::bail!("{test} timed out with {cpus} vCPU(s)");
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }
    Ok(())
}

/// Dracut also runs systemd as `/init`, before it loads the display and network
/// drivers. Wait for the copy that starts from the real root.
fn system_started(log: &str) -> bool {
    log.matches("running in system mode").count()
        > log.matches("systemd[1]: Running in initrd").count()
}

fn kernel_problem(log: &str) -> bool {
    [
        "Kernel panic",
        "soft lockup",
        "hard LOCKUP",
        "self-detected stall",
        "detected stalls",
        "blocked for more than",
        "I/O error",
        "as unstable",
        "Clocksource",
    ]
    .iter()
    .any(|bad| log.contains(bad))
}

#[allow(clippy::too_many_arguments)]
fn check_boot(
    installer: InstallerId,
    config: bluevm_core::Network,
    display_mode: bluevm_core::DisplayMode,
    audio_mode: bluevm_core::AudioMode,
    clipboard_mode: bluevm_core::ClipboardMode,
    lib: bluevm_core::Library,
    cpus: u32,
    suspend: bool,
) -> Result<()> {
    let expect_nic = config.mode == bluevm_core::NetworkMode::Nat;
    let expect_gpu = display_mode == bluevm_core::DisplayMode::Gpu;
    let expect_audio = audio_mode == bluevm_core::AudioMode::On;
    let expect_shares = expect_nic;
    let share_dir = if expect_shares {
        let dir = tempfile::tempdir()?;
        std::fs::write(dir.path().join("marker.txt"), b"bluevm-v09")?;
        Some(dir)
    } else {
        None
    };
    let shares_cfg = share_dir
        .as_ref()
        .map(|d| {
            vec![bluevm_core::SharedFolder {
                name: "shared".into(),
                path: d.path().to_path_buf(),
                read_only: true,
            }]
        })
        .unwrap_or_default();
    let variable = match installer {
        InstallerId::Debian => "BLUEVM_TEST_ISO",
        InstallerId::Ubuntu => "BLUEVM_TEST_UBUNTU_ISO",
        InstallerId::Fedora => "BLUEVM_TEST_FEDORA_ISO",
        InstallerId::Other => "BLUEVM_TEST_CUSTOM_ISO",
    };
    let iso = std::env::var_os(variable).context(variable)?;
    if installer == InstallerId::Other {
        // Arch Linux hides the messages that this test looks for.
        ARGS.set("loglevel=7".into());
    }
    let uefi = firmware() == Firmware::Uefi;
    if uefi {
        STRINGS.set(kernel_log());
    }
    let resolution = bluevm_core::Resolution::ALL[(cpus as usize - 1) % 3];
    let (width, height) = resolution.dimensions();
    let vm = lib.create(
        "Live".into(),
        iso.into(),
        None,
        installer == InstallerId::Other,
        firmware(),
        security(),
        security(),
        bluevm_core::Resources {
            cpus,
            memory_mib: None,
            display: display_mode,
            resolution,
            audio: audio_mode,
            microphone: false,
            clipboard: clipboard_mode,
        },
        32,
        config,
        shares_cfg,
    )?;
    assert_eq!(vm.installer_id, installer);
    assert_eq!(vm.memory_mib, installer.default_memory_mib());
    let (tx, rx) = std::sync::mpsc::channel();
    let mut has_pixels = false;
    let mut was_started = false;
    let mut check = Instant::now();
    let log = lib.dir(vm.id).join(LOG);
    // Suspend early in the kernel, in the initramfs, and in the final system.
    // With UEFI firmware, the first is in the firmware or the boot menu.
    let mut moments: std::collections::VecDeque<fn(&str) -> bool> = if suspend {
        [
            if uefi {
                |log: &str| log.contains("BdsDxe: starting")
            } else {
                |log: &str| log.contains("smp: Brought up")
            },
            |log| log.contains("Run /init"),
            system_started,
        ]
        .into()
    } else {
        Default::default()
    };
    let suspends = moments.len();
    let mut resumed = 0;
    let mut resumed_at = Instant::now();
    if uefi {
        // Some boot menus wait for a choice, and draw nothing meanwhile.
        let (tx, log) = (tx.clone(), log.clone());
        std::thread::spawn(move || {
            let started = || {
                let output = std::fs::read_to_string(&log).unwrap_or_default();
                output.contains("Run /init")
            };
            while !started() {
                std::thread::sleep(Duration::from_secs(2));
                for key in [0x1c, 0x9c] {
                    if tx.send(Input::Key(key)).is_err() {
                        return;
                    }
                }
            }
        });
    }
    let result = loop {
        // Like a new runner process, start over with everything on the host.
        let lease = lib.acquire(vm.id)?;
        let network = NetworkSession::new(&lib, &lease.vm)?;
        let audio = AudioSession::new(&lease.vm, Arc::new(AtomicBool::new(false)), None);
        let shares = ShareSession::new(&lease.vm)?;
        let discs = DiscSession::new(false);
        let clipboard = ClipboardSession::new(
            &lease.vm,
            Arc::new(AtomicBool::new(false)),
            FileSession::new(lease.vm.clipboard, false),
            &GuestSession::new(false),
        );
        let mut suspending = false;
        // The first attempt cannot write its file, so the guest has to go on.
        let blocker = lib.dir(vm.id).join("saved.tmp");
        let mut blocked = suspend && resumed == 0;
        if blocked {
            std::fs::create_dir(&blocker)?;
        }
        let entries = std::cell::Cell::new(0);
        let lease = Mutex::new(lease);
        let exit = run(
            &lease,
            &network,
            &audio,
            &shares,
            &discs,
            &clipboard,
            &rx,
            &DisplayState::default(),
            |w, h, _, data| {
                if !expect_gpu && !uefi {
                    assert_eq!((w as usize, h as usize), (width, height));
                }
                assert_eq!(data.len(), w as usize * h as usize * 4);
                if check.elapsed() < Duration::from_millis(100) {
                    return;
                }
                check = Instant::now();
                if suspending {
                    if blocked && entries.get() == 2 {
                        let error = std::fs::read_to_string(lib.dir(vm.id).join(ERROR));
                        assert!(error.unwrap().contains("so it continues to run"));
                        std::fs::remove_dir(&blocker).unwrap();
                        blocked = false;
                        tx.send(Input::Suspend).unwrap();
                    }
                    return;
                }
                has_pixels |= data.as_chunks::<4>().0.iter().any(|p| p[..3] != [0; 3]);
                let output = std::fs::read_to_string(&log).unwrap_or_default();
                if output.contains("Kernel panic") {
                    tx.send(Input::Force).unwrap();
                    return;
                }

                if let Some(moment) = moments.front() {
                    if moment(&output) {
                        moments.pop_front();
                        suspending = true;
                        tx.send(Input::Suspend).unwrap();
                    }
                    return;
                }
                // The initramfs can announce itself just after this check, so
                // look twice. Give a resumed system time to show a problem.
                // Some systems load these drivers only from their real root.
                let drivers = [("virtio_gpu", expect_gpu), ("virtio_net", expect_nic)]
                    .iter()
                    .all(|&(driver, expected)| !expected || output.contains(driver));
                let started = system_started(&output)
                    && drivers
                    && (resumed == 0 || resumed_at.elapsed() > Duration::from_secs(30));
                if started && was_started {
                    tx.send(Input::Force).unwrap();
                }
                was_started = started;
            },
            |_| {},
            |_| entries.set(entries.get() + 1),
        )?;
        if exit != Exit::Suspended {
            break exit;
        }
        assert!(!blocked);
        let saved = lease.into_inner().unwrap().vm.suspended.unwrap();
        eprintln!("Suspended to {} MiB", saved.bytes >> 20);
        resumed += 1;
        resumed_at = Instant::now();
    };
    assert_eq!(resumed, suspends);
    assert_eq!(result, Exit::Off);
    let output = std::fs::read_to_string(log)?;
    let online = format!(
        "smp: Brought up 1 node, {cpus} CPU{}",
        if cpus == 1 { "" } else { "s" }
    );
    let topo = |name: &str, count: u32| {
        output.lines().any(|line| {
            line.split_once(name)
                .is_some_and(|(_, n)| n.trim().parse::<u32>() == Ok(count))
        })
    };
    ensure!(
        has_pixels
            && output.lines().any(|l| l.ends_with(&online))
            && (cpus == 1
                || (topo("Max. logical packages:", 1)
                    && topo("Max. threads per core:", 1)
                    && topo("Num. cores per package:", cpus)))
            && if expect_gpu {
                output.contains("[1af4:1050]")
                    && output.contains("virtio_gpu")
                    && (installer != InstallerId::Ubuntu
                        || (output.contains("fb0: virtio_gpudrmfb")
                            && !output.contains("simpledrm")))
            } else {
                !output.contains("[1af4:1050]")
                    && match installer {
                        _ if uefi => output.contains("[1234:1111]"),
                        InstallerId::Debian => {
                            output.contains(&format!("vesafb: mode is {width}x{height}x32"))
                        }
                        InstallerId::Ubuntu => {
                            output.contains("simpledrm") && output.contains("boot=casper")
                        }
                        InstallerId::Fedora => {
                            output.contains("simpledrm") && output.contains("rd.live.image")
                        }
                        InstallerId::Other => true,
                    }
            }
            && output.contains("IOAPIC[0]")
            && output.contains("[1af4:1042]")
            && output.contains("[1af4:1044]")
            && output.contains("[1af4:1052]")
            && output.contains("[1af4:1059]") == expect_audio
            && output.contains("[1af4:105a]")
            && output.contains("[1af4:1043]")
            && output.contains("Run /init")
            && output.contains("[vda]")
            && output.contains("[vdb]")
            && output.contains("virtio_net") == expect_nic
            && output.contains("[1af4:1041]") == expect_nic
            && output.contains(if uefi {
                "Detected virtualization kvm"
            } else {
                "Detected virtualization vm-other"
            })
            && system_started(&output)
            && !kernel_problem(&output),
        "{installer:?} live boot failed. Guest serial output follows\n{output}"
    );
    Ok(())
}
