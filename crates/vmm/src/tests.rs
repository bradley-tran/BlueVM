use super::*;
use bluevm_core::InstallerId;
use std::{
    path::Path,
    process::Command,
    time::{Duration, Instant},
};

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
            let pci = pci::Pci::new(
                bluevm_core::Disk::raw(tempfile::tempfile()?)?,
                None,
                None,
                None,
                None,
                None,
                None,
            )?;
            let mut board = Board::new(pci, serial.try_clone()?);
            let (_tx, rx) = std::sync::mpsc::channel();
            let result = cpu::run(
                &m,
                &mut board,
                &rx,
                &DisplayState::default(),
                &mut |_, _, _| {},
                &mut |_| {},
                || {},
            );
            assert_eq!(serial.metadata()?.len(), 1);
            if fault {
                let error = format!("{:#}", result.unwrap_err());
                assert!(
                    error.contains("vCPU 1 failed") && error.contains("unsupported I/O"),
                    "{error}"
                );
            } else {
                assert_eq!(result?, Exit::Reboot);
            }
        }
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
    )
}

fn boot_matrix(
    test: &str,
    installer: InstallerId,
    config: bluevm_core::Network,
    display: bluevm_core::DisplayMode,
    audio: bluevm_core::AudioMode,
    clipboard: bluevm_core::ClipboardMode,
) -> Result<()> {
    supervised(
        test,
        1..=bluevm_core::MAX_CPUS,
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

fn check_boot(
    installer: InstallerId,
    config: bluevm_core::Network,
    display_mode: bluevm_core::DisplayMode,
    audio_mode: bluevm_core::AudioMode,
    clipboard_mode: bluevm_core::ClipboardMode,
    lib: bluevm_core::Library,
    cpus: u32,
) -> Result<()> {
    let expect_nic = config.mode == bluevm_core::NetworkMode::Nat;
    let expect_gpu = display_mode == bluevm_core::DisplayMode::Gpu;
    let expect_audio = audio_mode == bluevm_core::AudioMode::On;
    let expect_clipboard = clipboard_mode.is_enabled();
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
    };
    let iso = std::env::var_os(variable).context(variable)?;
    let resolution = bluevm_core::Resolution::ALL[(cpus as usize - 1) % 3];
    let (width, height) = resolution.dimensions();
    let vm = lib.create(
        "Live".into(),
        iso.into(),
        bluevm_core::Resources {
            cpus,
            memory_mib: None,
            display: display_mode,
            resolution,
            audio: audio_mode,
            clipboard: clipboard_mode,
        },
        32,
        config,
        shares_cfg,
    )?;
    assert_eq!(vm.installer_id, installer);
    assert_eq!(vm.memory_mib, installer.image().default_memory_mib);
    let mut lease = lib.acquire(vm.id)?;
    let (tx, rx) = std::sync::mpsc::channel();
    let mut has_pixels = false;
    let mut check = Instant::now();
    let log = lease.dir.join(LOG);
    let network = NetworkSession::new(&lease.vm)?;
    let audio = AudioSession::new(&lease.vm, Arc::new(AtomicBool::new(false)));
    let shares = ShareSession::new(&lease.vm)?;
    let clipboard = ClipboardSession::new(&lease.vm, Arc::new(AtomicBool::new(false)));
    let result = run(
        &mut lease,
        &network,
        &audio,
        &shares,
        &clipboard,
        &rx,
        &DisplayState::default(),
        |w, h, data| {
            if !expect_gpu {
                assert_eq!((w as usize, h as usize), (width, height));
            }
            assert_eq!(data.len(), w as usize * h as usize * 4);
            if check.elapsed() < Duration::from_millis(500) {
                return;
            }
            check = Instant::now();
            has_pixels |= data.as_chunks::<4>().0.iter().any(|p| p[..3] != [0; 3]);
            let output = std::fs::read_to_string(&log).unwrap_or_default();
            if output.contains("systemd[1]:") || output.contains("Kernel panic") {
                tx.send(Input::Force).unwrap();
            }
        },
        |_| {},
        || {},
    )?;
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
                        InstallerId::Debian => {
                            output.contains(&format!("vesafb: mode is {width}x{height}x32"))
                        }
                        InstallerId::Ubuntu => {
                            output.contains("simpledrm") && output.contains("boot=casper")
                        }
                    }
            }
            && output.contains("[1af4:1052]")
            && output.contains("[1af4:1059]") == expect_audio
            && output.contains("[1af4:105a]") == expect_shares
            && output.contains("[1af4:1043]") == expect_clipboard
            && output.contains("Run /init")
            && output.contains("[vda]")
            && output.contains("[vdb]")
            && output.contains("virtio_net") == expect_nic
            && output.contains("[1af4:1000]") == expect_nic
            && output.contains("systemd[1]:")
            && !output.contains("Kernel panic"),
        "{installer:?} live boot failed. Guest serial output follows\n{output}"
    );
    Ok(())
}
