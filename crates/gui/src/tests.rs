use super::*;
use iced_test::Simulator;

fn click(app: &mut App, button: &str) {
    let mut ui = Simulator::new(app.view());
    let scrolled = matches!(button, "Add port forward" | "Add shared folder" | "Remove");
    if scrolled && matches!(app.page, Page::Edit | Page::EditRunning) {
        ui.point_at(iced::Point::new(480., 340.));
        ui.simulate([iced::Event::Mouse(iced::mouse::Event::WheelScrolled {
            delta: iced::mouse::ScrollDelta::Lines { x: 0., y: -60. },
        })]);
    }
    ui.click(button).unwrap();
    let messages: Vec<_> = ui.into_messages().collect();
    assert!(!messages.is_empty(), "button did not fire: {button}");
    for message in messages {
        drop(app.update(message));
    }
}

/// An image outside the catalog, which BlueVM can start directly or not.
fn custom(label: &str, direct: bool) -> Detected {
    Detected {
        image: Candidate::Custom(label.into()),
        direct,
        uefi: true,
        bios: true,
        ide: false,
        bsd: false,
        default_memory_mib: None,
        windows: None,
    }
}

fn windows_iso(tested: bool) -> Detected {
    let name = if tested { "Windows 11" } else { "Windows 10" };
    Detected {
        windows: Some(windows::Media {
            name,
            tested,
            supports_uefi: true,
            win11: tested,
        }),
        ..custom(name, false)
    }
}

fn windows7_iso() -> Detected {
    Detected {
        uefi: false,
        bios: true,
        windows: Some(windows::Media {
            name: "Windows 7",
            tested: false,
            supports_uefi: false,
            win11: false,
        }),
        ..custom("Windows 7", false)
    }
}

fn library(running: bool) -> App {
    let (mut app, _) = App::new();
    let vm = Vm {
        version: 1,
        id: Uuid::new_v4(),
        name: "Debian".into(),
        cpus: 1,
        memory_mib: 4096,
        display: DisplayMode::Framebuffer,
        resolution: Resolution::Hd,
        audio: AudioMode::Off,
        microphone: false,
        clipboard: ClipboardMode::Off,
        disk_gib: 32,
        installer_id: Default::default(),
        custom_iso: None,
        iso: bluevm_core::INSTALLERS[0].filename.into(),
        installed: false,
        uefi: None,
        bios: false,
        ide: false,
        bsd: false,
        windows: None,
        storage: None,
        network: Network::offline(),
        shares: Vec::new(),
        disc: None,
        suspended: None,
        expand: false,
        resume_after_sign_in: false,
    };
    let item = Item {
        vm,
        state: if running {
            State::Running
        } else {
            State::Stopped
        },
        error: None,
        used: Some(13_636_403_200),
        memory: running.then_some(1_992_294_400),
        unencrypted: Vec::new(),
    };
    drop(app.update(Msg::Loaded(Ok(Inventory {
        items: vec![item],
        unreadable: Vec::new(),
    }))));
    app
}

#[test]
fn creation_and_confirmation_can_be_canceled() {
    let (mut app, _) = App::new();
    click(&mut app, "Create a VM");
    assert_eq!(app.form.display, DisplayMode::Gpu);
    assert_eq!(app.form.resolution, Resolution::Hd);
    assert_eq!(app.form.audio, AudioMode::On);
    assert_eq!(app.form.clipboard, ClipboardMode::Bidirectional);
    assert_eq!(app.page, Page::Create);
    assert_eq!(app.form.ram, "4096");
    assert_eq!(app.form.cpus, 2);
    assert!(Simulator::new(app.view()).find("Virtual CPUs").is_ok());
    assert_eq!(app.form.network().unwrap(), Network::default());
    click(&mut app, "Cancel");
    assert_eq!(app.page, Page::Home);
    let mut app = library(false);
    click(&mut app, "Delete VM");
    assert_eq!(app.page, Page::Delete);
    click(&mut app, "Cancel");
    assert!(app.selected().is_some());
    assert_eq!(app.page, Page::Home);
}

#[test]
fn vms_join_networks() {
    let mut app = library(false);
    let joined = |address: [u8; 4]| {
        Some(Joined {
            name: "lab".into(),
            address: Some(address.into()),
        })
    };
    let network = Network {
        joined: joined([10, 0, 2, 10]),
        ..Default::default()
    };
    app.items[0].vm.network = network.clone();
    let mut ui = Simulator::new(app.view());
    ui.find("10.0.2.10    ·    debian.internal").unwrap();
    ui.find("No other VM is in this network yet.").unwrap();
    drop(ui);
    let mut other = app.items[0].clone();
    (other.vm.id, other.vm.name) = (Uuid::new_v4(), "Data base".into());
    other.vm.network.joined = joined([10, 0, 2, 11]);
    app.items.push(other);
    let reaches = "10.0.2.11    ·    data-base.internal    ·    Data base";
    assert!(Simulator::new(app.view()).find(reaches).is_ok());

    // The library knows the address.
    drop(app.update(Msg::Navigate(Page::Edit)));
    let mut expected = network;
    expected.joined = Some(Joined::new("lab"));
    assert_eq!(app.form.network().unwrap(), expected);
    let mut ui = Simulator::new(app.view());
    assert!(ui.find("VM network").is_ok() && ui.find("Resume after sign-in").is_ok());
    drop(ui);
    drop(app.update(Msg::Network(NetworkMode::Private)));
    assert!(app.form.network().is_ok());
    drop(app.update(Msg::Joined("  ".into())));
    assert!(app.form.network().is_err());
    drop(app.update(Msg::Network(NetworkMode::Nat)));
    assert_eq!(app.form.network().unwrap(), Network::default());

    let vm = app.items[0].vm.clone();
    assert!(app.form.sign_in_edit(&vm).is_none());
    drop(app.update(Msg::ResumeAfterSignIn(true)));
    let edit = app.form.sign_in_edit(&vm);
    assert!(matches!(edit, Some(Edit::ResumeAfterSignIn(true))));
}

#[test]
fn edit_and_preserve_disabled_forwards() {
    let mut app = library(false);
    drop(app.update(Msg::Navigate(Page::Edit)));
    assert_eq!(app.form.cpus, 1);
    assert_eq!(app.form.display, DisplayMode::Framebuffer);
    assert_eq!(app.form.audio, AudioMode::Off);
    assert_eq!(app.form.clipboard, ClipboardMode::Off);
    drop(app.update(Msg::Cpus(8)));
    drop(app.update(Msg::Display(DisplayMode::Gpu)));
    drop(app.update(Msg::Audio(AudioMode::On)));
    drop(app.update(Msg::Clipboard(ClipboardMode::HostToGuest)));
    // The microphone is a part of the sound device.
    assert!(!app.form.resources().unwrap().microphone);
    drop(app.update(Msg::Microphone(true)));
    assert!(app.form.resources().unwrap().microphone);
    drop(app.update(Msg::Audio(AudioMode::Off)));
    assert!(!app.form.resources().unwrap().microphone);
    drop(app.update(Msg::Microphone(true)));
    drop(app.update(Msg::Audio(AudioMode::On)));
    assert!(app.form.resources().unwrap().microphone);
    assert_eq!(app.form.resources().unwrap().display, DisplayMode::Gpu);
    assert_eq!(app.form.resources().unwrap().audio, AudioMode::On);
    assert_eq!(
        app.form.resources().unwrap().clipboard,
        ClipboardMode::HostToGuest
    );
    assert_eq!(app.form.mode, NetworkMode::Off);
    drop(app.update(Msg::Network(NetworkMode::Nat)));
    click(&mut app, "Add port forward");
    assert!(app.form.network().is_err());
    drop(app.update(Msg::HostPort(0, "2222".into())));
    drop(app.update(Msg::GuestPort(0, "22".into())));
    drop(app.update(Msg::Network(NetworkMode::Off)));
    assert_eq!(
        app.form.network().unwrap().forwards,
        vec!["2222:22".parse::<Forward>().unwrap()]
    );
    click(&mut app, "Remove");
    assert_eq!(app.form.network().unwrap(), Network::offline());
    assert_eq!(app.form.cpus, 8);
    assert_eq!(app.form.audio, AudioMode::On);
    assert_eq!(app.form.clipboard, ClipboardMode::HostToGuest);
}

#[test]
fn shared_folders_default_read_only_and_validate() {
    let mut app = library(false);
    drop(app.update(Msg::Navigate(Page::Edit)));
    assert!(app.form.shares.is_empty());
    click(&mut app, "Add shared folder");
    assert_eq!(app.form.shares.len(), 1);
    assert!(app.form.shares[0].read_only);
    assert!(app.form.shares().is_err());

    drop(app.update(Msg::ShareName(0, "Docs".into())));
    drop(app.update(Msg::SharePath(0, r"C:\Users\me\Docs".into())));
    assert_eq!(app.form.shares().unwrap().len(), 1);
    assert!(app.form.shares().unwrap()[0].read_only);

    // Duplicate name (case-insensitive) shows inline validation error.
    click(&mut app, "Add shared folder");
    drop(app.update(Msg::ShareName(1, "docs".into())));
    drop(app.update(Msg::SharePath(1, r"C:\Users\me\Other".into())));
    assert!(app.form.shares().is_err());
    assert!(
        Simulator::new(app.view())
            .find("duplicate shared folder name 'docs'")
            .is_ok()
    );

    // Toggling read-write shows advisory warning.
    drop(app.update(Msg::ShareName(1, "work".into())));
    drop(app.update(Msg::ShareAccess(1, ShareAccess::ReadWrite)));
    assert!(!app.form.shares().unwrap()[1].read_only);
    assert!(
        Simulator::new(app.view())
            .find("Read-write folders allow the guest to modify and delete Windows files directly.")
            .is_ok()
    );

    // Picked folder auto-suggests share name when empty.
    drop(app.update(Msg::ShareName(0, String::new())));
    drop(app.update(Msg::PickedShare(
        0,
        Some(PathBuf::from(r"C:\Projects\Demo")),
    )));
    assert_eq!(app.form.shares[0].name, "Demo");
    assert_eq!(app.form.shares[0].path, r"C:\Projects\Demo");

    drop(app.update(Msg::RemoveShare(1)));
    drop(app.update(Msg::RemoveShare(0)));
    assert!(app.form.shares.is_empty());
}

#[test]
fn running_controls() {
    let mut app = library(true);
    let mut ui = Simulator::new(app.view());
    assert!(ui.find("Open console").is_ok());
    assert!(ui.find("Suspend").is_ok());
    assert!(ui.find("Delete VM").is_err());
    assert!(
        ui.find("32 GiB    ·    Sparse RAW    ·    12.7 GiB used")
            .is_ok()
    );
    // A live session has nothing on the disk to clean up.
    assert!(ui.find("Reclaim space").is_err());
    assert!(ui.find("4096 MiB    ·    1.9 GiB used on Windows").is_ok());
    drop(ui);
    // Drop the Task before it can reach a runner.
    click(&mut app, "Reclaim memory");
    assert_eq!(app.notice.as_deref(), Some("Returning unused memory…"));
    assert!(Simulator::new(app.view()).find("Reclaim memory").is_err());
    let mut app = library(true);
    // A runner of an older version does not say how much it uses.
    app.items[0].memory = None;
    let mut ui = Simulator::new(app.view());
    assert!(ui.find("4096 MiB").is_ok() && ui.find("Reclaim memory").is_err());
    drop(ui);
    click(&mut app, "Force off");
    assert_eq!(app.page, Page::Force);
    app.page = Page::Home;
    app.items[0].vm.installed = true;
    // Drop the Task before it can reach a runner.
    click(&mut app, "Reclaim space");
    assert_eq!(app.notice.as_deref(), Some("Freeing unused disk space…"));
    assert!(Simulator::new(app.view()).find("Reclaim space").is_err());
}

#[test]
fn running_vm_changes_only_forwards_and_folders() {
    let mut app = library(true);
    app.items[0].vm.network = Network {
        mode: NetworkMode::Nat,
        forwards: vec!["2222:22".parse().unwrap(), "5353:53/udp".parse().unwrap()],
        joined: None,
    };
    click(&mut app, "Settings");
    assert_eq!(app.page, Page::EditRunning);
    assert_eq!(app.form.network().unwrap(), app.items[0].vm.network);
    let mut ui = Simulator::new(app.view());
    for label in ["Name", "Port forwards", "Shared folders", "Save settings"] {
        assert!(ui.find(label).is_ok(), "{label}");
    }
    for label in ["Hardware", "Display", "Adapter", "Installation ISO"] {
        assert!(ui.find(label).is_err(), "{label}");
    }
    drop(ui);

    // The same ports can be used once for each protocol.
    click(&mut app, "Add port forward");
    drop(app.update(Msg::HostPort(2, "2222".into())));
    drop(app.update(Msg::GuestPort(2, "22".into())));
    assert!(app.form.network().is_err());
    drop(app.update(Msg::ForwardProtocol(2, Protocol::Udp)));
    assert_eq!(
        app.form.network().unwrap().forwards[2],
        "2222:22/udp".parse().unwrap()
    );
    click(&mut app, "Add shared folder");
    assert!(app.form.shares().is_err());
    drop(app.update(Msg::ShareName(0, "docs".into())));
    drop(app.update(Msg::SharePath(0, r"C:\Docs".into())));

    // Drop the Task before it can reach a runner.
    click(&mut app, "Save settings");
    assert!(app.pending);
    assert_eq!(app.notice.as_deref(), Some("Applying the changes…"));
    let id = app.selection.unwrap();
    drop(app.update(Msg::Completed(Ok((id, "Settings saved.".into())))));
    assert_eq!(app.page, Page::Home);
}

#[test]
fn disks_can_only_grow() {
    let mut app = library(false);
    let can_save = |app: &App| {
        let mut ui = Simulator::new(app.view());
        ui.click("Save settings").unwrap();
        ui.into_messages().any(|m| matches!(m, Msg::Submit))
    };
    click(&mut app, "Settings");
    assert_eq!(app.form.disk_size().unwrap(), 32);
    assert!(can_save(&app));
    drop(app.update(Msg::Disk("31".into())));
    assert!(!can_save(&app));
    let mut ui = Simulator::new(app.view());
    assert!(ui.find("Choose 32–1024 GiB.").is_ok());
    drop(ui);
    drop(app.update(Msg::Disk("64".into())));
    assert_eq!(app.form.disk_size().unwrap(), 64);
    assert!(can_save(&app));
    // A clone starts with the size of its source.
    drop(app.update(Msg::Navigate(Page::Clone(None))));
    assert!(Simulator::new(app.view()).find("Disk (GiB)").is_err());
}

fn suspend(app: &mut App) {
    let item = &mut app.items[0];
    item.state = State::Suspended;
    item.vm.suspended = serde_json::from_value(serde_json::json!({
        "created_utc": "2026-12-24T17:05:12Z",
        "bytes": 1_161_822_208_u64,
        "disk": {"len": 34_359_738_368_u64, "modified": 1}
    }))
    .unwrap();
}

#[test]
fn suspended_vm_resumes_and_takes_snapshots() {
    let mut app = library(false);
    with_snapshots(&mut app);
    suspend(&mut app);
    let mut ui = Simulator::new(app.view());
    for label in ["Suspended", "Resume", "Discard saved state", "Snapshots"] {
        assert!(ui.find(label).is_ok(), "{label}");
    }
    for label in ["Start VM", "Settings", "Clone VM", "Open console"] {
        assert!(ui.find(label).is_err(), "{label}");
    }
    drop(ui);
    click(&mut app, "Snapshots");
    let mut ui = Simulator::new(app.view());
    for label in ["Restore", "Consolidate", "Create snapshot"] {
        assert!(ui.find(label).is_ok(), "{label}");
    }
    assert!(ui.find("Clone").is_err());
    drop(ui);
    click(&mut app, "Restore");
    let mut ui = Simulator::new(app.view());
    assert!(
        ui.find("Keep current disk and memory as a snapshot")
            .is_ok()
    );
    drop(ui);
    click(&mut app, "Cancel");
    click(&mut app, "Back to VM");
    click(&mut app, "Discard saved state");
    assert_eq!(app.page, Page::Discard);
    click(&mut app, "Cancel");
    assert_eq!(app.page, Page::Home);
    // Drop the Task before it can start a runner.
    drop(app.update(Msg::Start));
    assert_eq!(app.notice.as_deref(), Some("Resuming the VM…"));
}

#[test]
fn search_resolution_and_invalid_fields() {
    let mut app = library(false);
    app.items[0].vm.resolution = Resolution::FullHd;
    drop(app.update(Msg::Search("BIA".into())));
    assert_eq!(app.matching().0.len(), 1);
    drop(app.update(Msg::Search("missing".into())));
    assert_eq!(app.matching().0.len(), 0);
    assert!(Simulator::new(app.view()).find("No matching VMs").is_ok());
    drop(app.update(Msg::Search(String::new())));
    click(&mut app, "Settings");
    assert_eq!(app.form.resolution, Resolution::FullHd);
    drop(app.update(Msg::Resolution(Resolution::HdPlus)));
    assert_eq!(app.form.resources().unwrap().resolution, Resolution::HdPlus);
    drop(app.update(Msg::Ram("999".into())));
    assert!(app.form.resources().is_err());
    assert!(
        Simulator::new(app.view())
            .find("Choose 2048–16384 MiB.")
            .is_ok()
    );
    click(&mut app, "Cancel");
    assert_eq!(app.selected().unwrap().vm.resolution, Resolution::FullHd);
    drop(app.update(Msg::Navigate(Page::Create)));
    drop(app.update(Msg::Name("debian".into())));
    assert!(app.name_error().is_some());
    // Settings can keep the name of the VM, but not take another one.
    let mut other = app.items[0].clone();
    other.vm.id = Uuid::new_v4();
    other.vm.name = "Other".into();
    app.items.push(other);
    for page in [Page::Edit, Page::EditRunning] {
        drop(app.update(Msg::Navigate(page)));
        for (name, valid) in [
            ("debian", true),
            ("New", true),
            ("OTHER", false),
            ("", false),
        ] {
            drop(app.update(Msg::Name(name.into())));
            assert_eq!(app.name_error().is_none(), valid, "{name}");
            let mut ui = Simulator::new(app.view());
            ui.click("Save settings").unwrap();
            let saves = ui.into_messages().any(|m| matches!(m, Msg::Submit));
            assert_eq!(saves, valid, "{name}");
        }
    }
    drop(app.update(Msg::Navigate(Page::Create)));
    drop(app.update(Msg::Disk("2048".into())));
    assert!(app.form.disk_size().is_err());
}

fn with_snapshots(app: &mut App) -> Uuid {
    let vm = &mut app.items[0].vm;
    vm.installed = true;
    vm.version = 2;
    let id = Uuid::new_v4();
    let layer = Uuid::new_v4();
    vm.storage = Some(serde_json::from_value(serde_json::json!({
        "active": [layer, Uuid::new_v4()],
        "snapshots": [
            {"name":"Before update","created_utc":"2026-12-20T10:30:44Z","id":id,"chain":[layer],
             "memory": {"id":Uuid::new_v4(),"bytes":1_503_238_553_u64,"network":"nat","resources":{
                 "cpus":2,"memory_mib":4096,"display":"framebuffer","resolution":"1920x1080",
                 "audio":"on","clipboard":"off"}}},
            {"name":"Clean install","created_utc":"2026-12-19T08:00:00Z","id":Uuid::new_v4(),"chain":[]}
        ]
    })).unwrap());
    id
}

#[test]
fn clone_form_and_progress() {
    let mut app = library(false);
    assert!(Simulator::new(app.view()).find("Clone VM").is_err());
    let snapshot = with_snapshots(&mut app);
    app.items[0].vm.network.forwards = vec!["2222:22".parse().unwrap()];
    app.items[0].vm.shares.push(SharedFolder {
        name: "work".into(),
        path: "C:\\work".into(),
        read_only: false,
    });
    click(&mut app, "Clone VM");
    assert_eq!(app.page, Page::Clone(None));
    assert_eq!(app.form.name, "Debian copy");
    assert_eq!(app.form.cpus, 1);
    assert!(app.form.forwards.is_empty() && app.form.shares.is_empty());
    assert!(Simulator::new(app.view()).find("Installation ISO").is_err());
    click(&mut app, "Cancel");
    click(&mut app, "Snapshots");
    click(&mut app, "Clone");
    assert_eq!(app.page, Page::Clone(Some(snapshot)));
    drop(app.update(Msg::Name("debian".into())));
    assert!(app.name_error().is_some());
    drop(app.update(Msg::Name("Copy".into())));
    drop(app.update(Msg::Cpus(4)));
    drop(app.update(Msg::Ram("6144".into())));
    drop(app.update(Msg::Network(NetworkMode::Nat)));
    assert_eq!(app.form.resources().unwrap().cpus, 4);
    assert_eq!(app.form.resources().unwrap().memory_mib, 6144);
    assert_eq!(app.form.mode, NetworkMode::Nat);
    // Drop the Task before it can access the real library.
    drop(app.update(Msg::Submit));
    let job = app.job.clone().unwrap();
    job.processed.store(16 << 30, Ordering::Relaxed);
    assert!(
        Simulator::new(app.view())
            .find("50%   ·   16384 of 32768 MiB processed")
            .is_ok()
    );
    drop(app.update(Msg::Close(window::Id::unique())));
    click(&mut app, "Keep cloning");
    assert!(app.close_request.is_none());
    click(&mut app, "Cancel");
    assert!(job.cancel.load(Ordering::Relaxed));
    assert!(app.pending);
    drop(app.update(Msg::Ended(Err("disk full".into()))));
    assert!(!app.pending && app.job.is_none());
    assert_eq!(app.form.name, "Copy");
    click(&mut app, "Cancel");
    assert_eq!(app.page, Page::Snapshots);
    for state in [State::Running, State::Busy] {
        app.items[0].state = state;
        assert!(Simulator::new(app.view()).find("Clone").is_err());
    }
}

#[test]
fn an_export_needs_a_file_and_a_password() {
    let mut app = library(false);
    assert!(Simulator::new(app.view()).find("Export").is_err());
    with_snapshots(&mut app);
    click(&mut app, "Export");
    assert_eq!(app.page, Page::Export);
    let transfer = |app: &mut App, edit| drop(app.update(Msg::Transfer(edit)));
    transfer(&mut app, transfer::Edit::Path(r"D:\Debian.bluevm".into()));
    assert!(!app.export_ready());
    transfer(&mut app, transfer::password("secret".into()));
    assert!(!app.export_ready());
    // Without a TPM, the user can decide against a password.
    click(&mut app, "Export without a password");
    assert!(app.export_ready());
    with_uefi(&mut app, Security::suggested(true));
    assert!(!app.export_ready());
    assert!(
        Simulator::new(app.view())
            .find("Export without a password")
            .is_err()
    );
    app.items[0].vm.uefi = None;

    // Drop the Task before it can access the real library.
    click(&mut app, "Export VM");
    // A file on the window does not change the page now.
    drop(app.update(Msg::Picked(Some(r"D:\Other.bluevm".into()))));
    assert_eq!(app.page, Page::Export);
    assert!(Simulator::new(app.view()).find("Preparing…").is_ok());
    drop(app.update(Msg::Close(window::Id::unique())));
    click(&mut app, "Keep exporting");
    click(&mut app, "Cancel");
    drop(app.update(Msg::Ended(Ok(End::Canceled("Export canceled.")))));
    // Nothing that the user has entered is lost.
    assert_eq!((app.page, app.job.is_some()), (Page::Export, false));
    assert!(app.export_ready());
    click(&mut app, "Cancel");
    assert!(!app.export_ready());
    app.items[0].state = State::Running;
    assert!(Simulator::new(app.view()).find("Export").is_err());
}

#[test]
fn files_come_out_of_a_running_guest() {
    let mut app = library(false);
    with_snapshots(&mut app);
    assert!(Simulator::new(app.view()).find("Copy from guest").is_err());
    app.items[0].state = State::Running;
    app.folder = r"D:\Files".into();
    click(&mut app, "Copy from guest");
    assert_eq!(app.page, Page::CopyOut);
    let transfer = |app: &mut App, edit| drop(app.update(Msg::Transfer(edit)));
    assert!(!app.copy_out_ready());
    transfer(&mut app, transfer::Edit::Path("\"/home/me/a\"".into()));
    assert!(app.copy_out_ready());
    transfer(&mut app, transfer::Edit::Folder(" ".into()));
    assert!(!app.copy_out_ready());
    transfer(
        &mut app,
        transfer::Edit::PickedFolder(Some(r"D:\Other".into())),
    );
    // Drop the Task before it can access the real library.
    click(&mut app, "Copy");
    assert!(Simulator::new(app.view()).find("Preparing…").is_ok());
    drop(app.update(Msg::Close(window::Id::unique())));
    click(&mut app, "Keep copying");
    // Everything is still there after an error, and the folder also later.
    drop(app.update(Msg::Ended(Err("no such file".into()))));
    assert_eq!((app.page, app.job.is_some()), (Page::CopyOut, false));
    assert!(app.copy_out_ready());
    click(&mut app, "Cancel");
    click(&mut app, "Copy from guest");
    assert_eq!(
        (&*app.draft.folder, &*app.draft.path),
        (r"D:\Other", ""),
        "the last folder"
    );
    app.items[0].state = State::Stopped;
    transfer(&mut app, transfer::Edit::Path("/a".into()));
    assert!(!app.copy_out_ready());
}

#[test]
fn an_import_suggests_another_name() {
    let mut app = library(false);
    app.items.clear();
    drop(app.update(Msg::Picked(Some(r"D:\Debian.BLUEVM".into()))));
    assert_eq!(app.page, Page::Import);
    // The page stays open although there is no VM.
    drop(app.update(Msg::Loaded(Ok(Inventory::default()))));
    assert_eq!(app.page, Page::Import);
    let opened = |path: &str, file| Msg::Transfer(transfer::Edit::Opened(path.into(), file));
    drop(app.update(opened(r"D:\other.bluevm", Some(Ok(false)))));
    assert!(!app.import_ready());
    drop(app.update(opened(r"D:\Debian.BLUEVM", Some(Ok(true)))));
    assert!(!app.import_ready());
    let password = transfer::password("secret".into());
    assert!(!format!("{password:?}").contains("secret"));
    drop(app.update(Msg::Transfer(password)));

    click(&mut app, "Check file");
    let checked = End::Checked("The file is complete.".into());
    drop(app.update(Msg::Ended(Ok(checked))));
    assert_eq!(app.notice.as_deref(), Some("The file is complete."));
    app.items = library(false).items;
    click(&mut app, "Import VM");
    drop(app.update(Msg::Ended(Ok(End::Taken("Debian".into())))));
    assert_eq!(app.draft.name, "Debian copy");
    assert!(app.import_ready() && app.import_name_error().is_none());
    drop(app.update(Msg::Transfer(transfer::Edit::Name("DEBIAN".into()))));
    assert!(app.import_name_error().is_some());
    let done = End::Done(app.items[0].vm.id, "Imported.".into());
    drop(app.update(Msg::Ended(Ok(done))));
    assert_eq!(app.page, Page::Home);
}

#[test]
fn discs_change_in_stopped_and_running_vms() {
    for running in [false, true] {
        let mut app = library(running);
        app.items[0].vm.installed = true;
        assert!(Simulator::new(app.view()).find("Eject").is_err());
        app.items[0].vm.disc = Some(r"D:\rescue.iso".into());
        let can_start = Simulator::new(app.view()).find("Start from disc").is_ok();
        assert_eq!(can_start, !running);
        click(&mut app, "Settings");
        let vm = app.items[0].vm.clone();
        assert!(app.form.disc_edit(&vm).is_none());
        let force = "Take the present disc out even if the guest uses it";
        assert!(Simulator::new(app.view()).find(force).is_err());
        // An ISO on the window goes into the drive.
        drop(app.update(Msg::Picked(Some(r"D:\drivers.iso".into()))));
        assert_eq!(app.form.disc, r"D:\drivers.iso");
        assert_eq!(Simulator::new(app.view()).find(force).is_ok(), running);
        assert!(matches!(
            app.form.disc_edit(&vm),
            Some(Edit::Disc { path: Some(path), force: false }) if path.ends_with("drivers.iso")
        ));
        drop(app.update(Msg::Disc(String::new())));
        assert!(matches!(
            app.form.disc_edit(&vm),
            Some(Edit::Disc { path: None, .. })
        ));
    }
}

#[test]
fn clone_names_and_selection() {
    let mut app = library(false);
    with_snapshots(&mut app);
    let name = "候".repeat(21);
    let mut taken = app.items[0].clone();
    taken.vm.name = app.clone_name(&name).to_uppercase();
    app.items.push(taken);
    let suggested = app.clone_name(&name);
    assert!(suggested.ends_with(" copy (2)"));
    assert!(bluevm_core::validate_name(&suggested).is_ok());
    app.search = "Debian".into();
    drop(app.update(Msg::Navigate(Page::Clone(None))));
    let new_id = Uuid::new_v4();
    drop(app.update(Msg::Completed(Ok((new_id, "Cloned".into())))));
    assert_eq!(app.selection, Some(new_id));
    assert_eq!(app.page, Page::Home);
    assert!(app.search.is_empty());
}

#[test]
fn restore_defaults_to_preserving_current_disk() {
    let mut app = library(false);
    let id = with_snapshots(&mut app);
    click(&mut app, "Snapshots");
    drop(app.update(Msg::SnapshotName("clean INSTALL".into())));
    assert!(
        Simulator::new(app.view())
            .find("A snapshot with this name already exists.")
            .is_ok()
    );
    drop(app.update(Msg::Navigate(Page::Restore(id))));
    assert!(app.keep_current);
    click(&mut app, "Keep current disk as a snapshot");
    assert!(!app.keep_current);
    click(&mut app, "Cancel");
    assert_eq!(app.page, Page::Snapshots);
    drop(app.update(Msg::Navigate(Page::Restore(id))));
    assert!(app.keep_current);
    click(&mut app, "Cancel");
    assert!(!app.pending);
    app.items[0].state = State::Busy;
    let mut ui = Simulator::new(app.view());
    assert!(ui.find("Clean install").is_ok());
    assert!(ui.find("Restore").is_err());
    assert!(ui.find("Create snapshot").is_err());
    drop(ui);
    click(&mut app, "Back to VM");
    let mut ui = Simulator::new(app.view());
    assert!(ui.find("Open console").is_err());
    assert!(ui.find("Start VM").is_err());
}

#[test]
fn running_vm_takes_and_restores_snapshots() {
    let mut app = library(true);
    let id = with_snapshots(&mut app);
    click(&mut app, "Snapshots");
    let mut ui = Simulator::new(app.view());
    for label in [
        "2026-12-20T10:30:44Z    ·    With memory    ·    1.4 GiB",
        "2026-12-19T08:00:00Z    ·    Disk only",
        "Delete",
    ] {
        assert!(ui.find(label).is_ok(), "{label}");
    }
    for label in ["Clone", "Consolidate"] {
        assert!(ui.find(label).is_err(), "{label}");
    }
    drop(ui);
    drop(app.update(Msg::SnapshotName("Now".into())));
    // Drop the Task before it can reach a runner.
    click(&mut app, "Create snapshot");
    app.saving.as_ref().unwrap().store(43, Ordering::Relaxed);
    drop(app.update(Msg::Tick));
    assert_eq!(app.notice.as_deref(), Some("Saving the snapshot…  43%"));
    let vm = app.selection.unwrap();
    drop(app.update(Msg::Completed(Ok((vm, "Created".into())))));
    assert!(app.saving.is_none());
    assert_eq!(app.page, Page::Snapshots);

    click(&mut app, "Restore");
    assert_eq!(app.page, Page::Restore(id));
    let mut ui = Simulator::new(app.view());
    for label in [
        "vCPUs: 1 → 2",
        "Audio: Off → On",
        "Keep current disk and memory as a snapshot",
    ] {
        assert!(ui.find(label).is_ok(), "{label}");
    }
    drop(ui);
    click(&mut app, "Restore snapshot");
    assert_eq!(app.notice.as_deref(), Some("Restoring the snapshot…"));
    drop(app.update(Msg::Completed(Err("disk full".into()))));
    assert_eq!(app.page, Page::Restore(id));

    // Without a free layer, the current state cannot be kept.
    let active = vec![Uuid::new_v4(); bluevm_core::MAX_DEPTH];
    let mut storage = serde_json::to_value(app.items[0].vm.storage.take()).unwrap();
    storage["active"] = serde_json::json!(active);
    app.items[0].vm.storage = serde_json::from_value(storage).unwrap();
    let restores = |app: &App| {
        let mut ui = Simulator::new(app.view());
        ui.click("Restore snapshot").unwrap();
        ui.into_messages().any(|m| matches!(m, Msg::Submit))
    };
    assert!(!restores(&app));
    drop(app.update(Msg::KeepCurrent(false)));
    assert!(restores(&app));
}

#[test]
#[ignore = "writes local design review snapshots under target"]
fn render_views() {
    let names = [
        "empty",
        "ubuntu",
        "library",
        "running",
        "create",
        "settings",
        "settings-running",
        "snapshots",
        "snapshots-running",
        "restore",
        "restore-running",
        "installed",
        "installed-running",
        "copy-out",
        "clone",
        "progress",
        "fedora",
        "custom",
        "unverified",
        "uefi",
        "refused",
        "suspended",
        "discard",
        "windows",
        "windows-installed",
        "windows-create",
        "windows-settings",
        "unreadable",
        "export",
        "export-tpm",
        "import",
        "import-taken",
        "import-progress",
        "network",
        "network-settings",
    ];
    // Drawing in software is slow, and the views do not depend on each other.
    // Drawing on the GPU from several threads can abort the process.
    let software = std::env::var("ICED_TEST_BACKEND").is_ok_and(|name| name == "tiny-skia");
    let next = std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for _ in 0..if software { 6 } else { 1 } {
            scope.spawn(|| {
                while let Some(name) = names.get(next.fetch_add(1, Ordering::Relaxed)) {
                    render_view(name);
                }
            });
        }
    });
}

fn render_view(name: &str) {
    let running = name.ends_with("running");
    let mut app = library(running);
    app.items[0].vm.network = Network {
        mode: NetworkMode::Nat,
        forwards: vec!["2222:22".parse().unwrap(), "lan:8080:80".parse().unwrap()],
        joined: None,
    };
    app.items[0].vm.shares = vec![SharedFolder {
        name: "docs".into(),
        path: std::env::temp_dir(),
        read_only: true,
    }];
    app.items[0].vm.resolution = Resolution::FullHd;
    if name == "empty" {
        app.items.clear();
        app.selection = None;
    } else {
        let mut second = app.items[0].clone();
        second.vm.name = "Development".into();
        second.vm.id = Uuid::new_v4();
        second.state = if !running {
            State::Running
        } else {
            State::Stopped
        };
        app.items.push(second);
    }
    if name == "ubuntu" {
        let vm = &mut app.items[0].vm;
        vm.name = "Workstation".into();
        vm.installer_id = InstallerId::Ubuntu;
        vm.iso = vm.installer_id.image().unwrap().filename.into();
        vm.memory_mib = 6144;
        vm.cpus = 2;
    }
    if name == "fedora" {
        let vm = &mut app.items[0].vm;
        vm.name = "Fedora".into();
        vm.installer_id = InstallerId::Fedora;
        vm.iso = vm.installer_id.image().unwrap().filename.into();
    }
    if name == "custom" {
        let item = &mut app.items[0];
        item.vm.name = "Mint".into();
        item.vm.installer_id = InstallerId::Other;
        item.vm.iso = "linuxmint-27-cinnamon-64bit.iso".into();
        item.vm.custom_iso = Some(bluevm_core::CustomIso {
            label: "Linux Mint 27 Cinnamon 64-bit".into(),
            size_bytes: 3_322_363_904,
            sha256: "0123456789abcdef".repeat(4),
        });
        item.error = Some("The virtual disk has no Linux system that BlueVM can start. It contains a Btrfs volume without a boot menu. BlueVM started the installer again. Complete the installation. If you encrypt the disk, /boot has to stay unencrypted.".into());
    }
    if matches!(name, "windows" | "windows-installed" | "windows-settings") {
        let vm = &mut app.items[0].vm;
        vm.name = "Windows".into();
        vm.installer_id = InstallerId::Other;
        vm.iso = "Win11_26H2_English_x64.iso".into();
        vm.custom_iso = Some(bluevm_core::CustomIso {
            label: "Windows 11".into(),
            size_bytes: 9_047_330_816,
            sha256: "0123456789abcdef".repeat(4),
        });
        vm.windows = Some(windows::Windows::new(windows::DRIVERS.filename.into()));
        (vm.cpus, vm.memory_mib, vm.disk_gib) = (4, 6144, 64);
        vm.installed = name != "windows";
        with_uefi(&mut app, Security::suggested(true));
    }
    if name == "unreadable" {
        app.unreadable = vec![unreadable()];
        app.selection = Some(app.unreadable[0].id);
    }
    if running {
        app.items[0].vm.installed = true
    }
    if matches!(name, "suspended" | "discard") {
        with_snapshots(&mut app);
        suspend(&mut app);
    }
    let page = match name {
        "discard" => Page::Discard,
        "create" | "unverified" | "uefi" | "refused" | "windows-create" => Page::Create,
        "settings" | "windows-settings" => Page::Edit,
        "settings-running" => Page::EditRunning,
        "snapshots" | "snapshots-running" => {
            with_snapshots(&mut app);
            Page::Snapshots
        }
        "installed-running" | "copy-out" => {
            with_snapshots(&mut app);
            app.items[0].state = State::Running;
            app.folder = r"C:\Users\me\Downloads".into();
            match name {
                "copy-out" => Page::CopyOut,
                _ => Page::Home,
            }
        }
        "installed" => {
            with_snapshots(&mut app);
            app.items[0].vm.disc = Some(r"D:\ISO\systemrescue-13.00-amd64.iso".into());
            Page::Home
        }
        "restore" | "restore-running" => Page::Restore(with_snapshots(&mut app)),
        "clone" | "progress" => Page::Clone(Some(with_snapshots(&mut app))),
        _ => Page::Home,
    };
    drop(app.update(Msg::Navigate(page)));
    let transfer = |app: &mut App, edit| drop(app.update(Msg::Transfer(edit)));
    if name.starts_with("export") {
        with_snapshots(&mut app);
        drop(app.update(Msg::Navigate(Page::Export)));
        transfer(
            &mut app,
            transfer::Edit::Path(r"D:\Backup\Debian.bluevm".into()),
        );
        transfer(&mut app, transfer::password("secret".into()));
        if name == "export-tpm" {
            with_uefi(&mut app, Security::suggested(true));
        }
    }
    if name.starts_with("import") {
        drop(app.update(Msg::Navigate(Page::Import)));
        if name != "import" {
            let path = r"D:\Backup\Debian.bluevm".to_owned();
            transfer(&mut app, transfer::Edit::Path(path.clone()));
            transfer(&mut app, transfer::Edit::Opened(path, Some(Ok(true))));
            transfer(&mut app, transfer::password("secret".into()));
            transfer(&mut app, transfer::Edit::Submit);
        }
        if name == "import-taken" {
            drop(app.update(Msg::Ended(Ok(End::Taken("Debian".into())))));
        }
        if let Some(job) = &app.job {
            let progress = |processed, total| bluevm_core::Progress { processed, total };
            let _ = job.report(progress(3 << 30, 11 << 30));
        }
    }
    if matches!(name, "unverified" | "uefi" | "refused") {
        let iso = r"D:\ISO\linuxmint-27-cinnamon-64bit.iso";
        let image = if name == "refused" {
            Err(
                "This ISO is incomplete (1321029632 of 3322363904 bytes). Download it again."
                    .into(),
            )
        } else {
            Ok(custom("Linux Mint 27 Cinnamon 64-bit", name != "uefi"))
        };
        drop(app.update(Msg::Name("Mint".into())));
        drop(app.update(Msg::Iso(iso.into())));
        drop(app.update(Msg::Detected(iso.into(), Some(image))));
    }
    if name == "windows-create" {
        let iso = r"D:\ISO\Win11_26H2_English_x64.iso";
        drop(app.update(Msg::Name("Windows".into())));
        drop(app.update(Msg::Iso(iso.into())));
        drop(app.update(Msg::Detected(iso.into(), Some(Ok(windows_iso(true))))));
        let drivers = PathBuf::from(r"D:\ISO").join(windows::DRIVERS.filename);
        drop(app.update(Msg::PickedDrivers(Some(drivers))));
    }
    if name.starts_with("network") {
        let names = ["Web", "Data base"];
        for ((item, name), last) in app.items.iter_mut().zip(names).zip(10..) {
            item.vm.name = name.into();
            item.vm.network.joined = Some(Joined {
                name: "lab".into(),
                address: Some([10, 0, 2, last].into()),
            });
        }
        app.selection = Some(app.items[0].vm.id);
        if name == "network-settings" {
            drop(app.update(Msg::Navigate(Page::Edit)));
            drop(app.update(Msg::Network(NetworkMode::Private)));
            drop(app.update(Msg::Joined("test".into())));
        }
    }
    if name == "windows-settings" {
        drop(app.update(Msg::Security(Security::default())));
    }
    if name == "progress" {
        drop(app.update(Msg::Submit));
        app.job
            .as_ref()
            .unwrap()
            .processed
            .store(14 << 30, Ordering::Relaxed);
    }
    for (theme, mode) in [(Theme::Light, "light"), (Theme::Dark, "dark")] {
        for (size, label) in [
            (iced::Size::new(1050., 708.), "default"),
            (iced::Size::new(890., 590.), "min"),
        ] {
            // What these pictures are for is far down.
            let size = match name {
                "network-settings" | "installed-running" | "settings-running" => {
                    iced::Size::new(size.width, 1700.)
                }
                _ => size,
            };
            let mut ui = Simulator::with_size(
                iced::Settings {
                    default_font: iced::Font::with_name("Segoe UI"),
                    ..Default::default()
                },
                size,
                app.view(),
            );
            let path = format!("../../target/ui/v0280-{name}-{mode}-{label}");
            assert!(
                ui.snapshot(&theme).unwrap().matches_image(&path).unwrap(),
                "Remove stale snapshot to review changes to {path}"
            );
        }
    }
}

fn with_uefi(app: &mut App, security: Security) {
    let vm = &mut app.items[0].vm;
    let mut uefi = serde_json::json!({ "vars": Uuid::new_v4() });
    uefi["secure_boot"] = security.secure_boot.into();
    if security.tpm {
        uefi["tpm"] = serde_json::json!(Uuid::new_v4());
    }
    vm.uefi = Some(serde_json::from_value(uefi).unwrap());
    assert_eq!(vm.security(), security);
}

#[test]
fn a_tpm_is_not_removed_without_a_warning() {
    let mut app = library(false);
    let shows = |app: &App, text: &str| Simulator::new(app.view()).find(text).is_ok();
    drop(app.update(Msg::Navigate(Page::Edit)));
    assert!(!shows(&app, "TPM"));
    with_uefi(&mut app, Security::suggested(false));
    drop(app.update(Msg::Navigate(Page::Edit)));
    click(&mut app, "TPM");
    click(&mut app, "Secure Boot");
    assert!(app.form.security.is_complete());
    assert!(!shows(&app, bluevm_core::TPM_OFF_WARNING));

    with_uefi(&mut app, Security::suggested(true));
    drop(app.update(Msg::Navigate(Page::Edit)));
    assert!(!shows(&app, bluevm_core::TPM_OFF_WARNING));
    click(&mut app, "TPM");
    assert!(shows(&app, bluevm_core::TPM_OFF_WARNING));
    click(&mut app, "TPM");
    assert!(!shows(&app, bluevm_core::TPM_OFF_WARNING));
}

fn unreadable() -> Unreadable {
    Unreadable {
        id: Uuid::new_v4(),
        name: Some("Future".into()),
        reason: "A newer version of BlueVM has changed this VM. Use that version for it.".into(),
    }
}

#[test]
fn unreadable_vms_are_listed_but_cannot_be_used() {
    let mut app = library(false);
    let vm = unreadable();
    let found = |items: &[Item]| Inventory {
        items: items.to_vec(),
        unreadable: vec![vm.clone()],
    };
    let items = app.items.clone();
    drop(app.update(Msg::Loaded(Ok(found(&items)))));
    assert_eq!(app.selected().unwrap().vm.name, "Debian");
    click(&mut app, "Future");
    assert!(app.selected().is_none());
    let shows = |app: &App, text: &str| Simulator::new(app.view()).find(text).is_ok();
    assert!(shows(&app, &vm.reason) && !shows(&app, "Start VM") && !shows(&app, "Delete VM"));
    // It stays selected, and nothing can happen to it.
    drop(app.update(Msg::Loaded(Ok(found(&items)))));
    assert!(shows(&app, &vm.reason));
    // Its name stays taken.
    drop(app.update(Msg::Navigate(Page::Create)));
    drop(app.update(Msg::Name("future".into())));
    assert!(app.name_error().unwrap().contains("already exists"));
    assert_eq!(app.clone_name("Future"), "Future copy");
    // Without other VMs, it is still there.
    let (mut app, _) = App::new();
    drop(app.update(Msg::Loaded(Ok(found(&[])))));
    assert!(shows(&app, &vm.reason));
    drop(app.update(Msg::Search("deb".into())));
    assert!(shows(&app, "No matching VMs"));
}

#[test]
fn auto_memory_follows_current_image_until_edited() {
    let (mut app, _) = App::new();
    drop(app.update(Msg::Picked(Some("first.iso".into()))));
    drop(app.update(Msg::Iso("second.iso".into())));
    drop(app.update(Msg::Detected(
        "first.iso".into(),
        Some(Ok(Detected::catalog(InstallerId::Ubuntu))),
    )));
    assert_eq!(app.form.image, None);
    drop(app.update(Msg::Detected(
        "second.iso".into(),
        Some(Ok(Detected::catalog(InstallerId::Ubuntu))),
    )));
    assert_eq!(app.form.ram, "6144");
    assert!(
        Simulator::new(app.view())
            .find("Supported installers")
            .is_ok()
    );
    drop(app.update(Msg::Ram("4096".into())));
    drop(app.update(Msg::Iso("again.iso".into())));
    drop(app.update(Msg::Detected(
        "again.iso".into(),
        Some(Ok(Detected::catalog(InstallerId::Ubuntu))),
    )));
    assert_eq!(app.form.ram, "4096");
    assert!(
        Simulator::new(app.view())
            .find(InstallerId::Ubuntu.warning(2, 4096, 32).unwrap())
            .is_ok()
    );
}

#[test]
fn unverified_images_need_consent_each_time() {
    let (mut app, _) = App::new();
    click(&mut app, "Create a VM");
    drop(app.update(Msg::Name("Mint".into())));
    let can_submit = |app: &App| {
        let mut ui = Simulator::new(app.view());
        ui.click("Create VM").unwrap();
        ui.into_messages().any(|m| matches!(m, Msg::Submit))
    };
    let custom = || Some(Ok(self::custom("Linux Mint 27", true)));
    drop(app.update(Msg::Iso("mint.iso".into())));
    drop(app.update(Msg::Detected("mint.iso".into(), custom())));
    assert_eq!(app.form.ram, "4096");
    assert!(
        Simulator::new(app.view())
            .find(bluevm_core::UNVERIFIED_WARNING)
            .is_ok()
    );
    assert!(!can_submit(&app));
    click(&mut app, "Use this unverified image");
    assert!(app.form.allow_unverified && can_submit(&app));

    // Consent covers one file. A different path starts again.
    drop(app.update(Msg::Iso("other.iso".into())));
    assert!(!app.form.allow_unverified);
    drop(app.update(Msg::Detected("other.iso".into(), custom())));
    assert!(!can_submit(&app));
    drop(app.update(Msg::Detected(
        "other.iso".into(),
        Some(Err("This ISO is incomplete".into())),
    )));
    assert!(!can_submit(&app));
    assert!(
        Simulator::new(app.view())
            .find("This ISO is incomplete")
            .is_ok()
    );
    // Catalog images need no consent.
    drop(app.update(Msg::Iso("fedora.iso".into())));
    drop(app.update(Msg::Detected(
        "fedora.iso".into(),
        Some(Ok(Detected::catalog(InstallerId::Fedora))),
    )));
    assert!(can_submit(&app));
}

#[test]
fn firmware_follows_the_image_until_chosen() {
    let (mut app, _) = App::new();
    click(&mut app, "Create a VM");
    drop(app.update(Msg::Name("Test".into())));
    let choose = |app: &mut App, path: &str, detected: Detected| {
        drop(app.update(Msg::Iso(path.into())));
        drop(app.update(Msg::Detected(path.into(), Some(Ok(detected)))));
        drop(app.update(Msg::AllowUnverified(true)));
    };
    let shows = |app: &App, text: &str| Simulator::new(app.view()).find(text).is_ok();
    let can_submit = |app: &App| {
        let mut ui = Simulator::new(app.view());
        ui.click("Create VM").unwrap();
        ui.into_messages().any(|m| matches!(m, Msg::Submit))
    };
    choose(&mut app, "mint.iso", custom("Linux Mint", true));
    assert_eq!(app.form.firmware, Firmware::Direct);
    let notes = Firmware::Uefi.notes(Security::default(), None);
    assert!(can_submit(&app) && !shows(&app, notes[0]) && !shows(&app, "Secure Boot"));

    // The suggestion for one image does not stay for the next.
    choose(&mut app, "odd.iso", custom("Odd Linux", false));
    assert_eq!(app.form.firmware, Firmware::Uefi);
    assert!(can_submit(&app));
    assert!(shows(&app, bluevm_core::NEEDS_UEFI) && notes.iter().all(|note| shows(&app, note)));
    assert_eq!(app.form.security, Security::default());
    choose(&mut app, "mint.iso", custom("Linux Mint", true));
    assert_eq!(app.form.firmware, Firmware::Direct);

    // BIOS-only ISO auto-selects BIOS and hides security checkboxes.
    let bios_only = Detected {
        uefi: false,
        bios: true,
        ..custom("Legacy Linux", false)
    };
    choose(&mut app, "legacy.iso", bios_only);
    assert_eq!(app.form.firmware, Firmware::Bios);
    assert!(can_submit(&app));
    assert!(shows(&app, bluevm_core::NEEDS_BIOS) && !shows(&app, "Secure Boot"));
    for note in Firmware::Bios.notes(Security::default(), None) {
        assert!(shows(&app, note), "{note}");
    }

    // BlueVM never changes what somebody chose.
    drop(app.update(Msg::Firmware(Firmware::Direct)));
    choose(&mut app, "odd.iso", custom("Odd Linux", false));
    assert_eq!(app.form.firmware, Firmware::Direct);
    assert!(!can_submit(&app) && shows(&app, bluevm_core::NEEDS_UEFI));
    drop(app.update(Msg::Firmware(Firmware::Uefi)));
    assert!(can_submit(&app));
    let old = Detected {
        uefi: false,
        bios: false,
        ..custom("Old Linux", true)
    };
    choose(&mut app, "old.iso", old);
    assert!(!can_submit(&app) && shows(&app, bluevm_core::NEEDS_DIRECT));

    // ReactOS auto-selects BIOS, legacy IDE drives, and Bochs VBE framebuffer.
    let (mut ros, _) = App::new();
    drop(ros.update(Msg::Navigate(Page::Create)));
    let reactos = Detected {
        uefi: false,
        bios: true,
        ide: true,
        ..custom("ReactOS", false)
    };
    choose(&mut ros, "reactos.iso", reactos);
    assert_eq!(ros.form.firmware, Firmware::Bios);
    assert!(ros.form.ide);
    assert_eq!(ros.form.display, DisplayMode::Framebuffer);
    assert!(shows(
        &ros,
        "Legacy IDE drives (for ReactOS and older systems)"
    ));

    // GhostBSD/FreeBSD auto-selects UEFI, Bochs framebuffer, and 6144 MiB RAM.
    let (mut bsd, _) = App::new();
    drop(bsd.update(Msg::Navigate(Page::Create)));
    let ghostbsd = Detected {
        bsd: true,
        default_memory_mib: Some(6144),
        ..custom("GHOSTBSD", false)
    };
    choose(&mut bsd, "GhostBSD.iso", ghostbsd);
    assert_eq!(bsd.form.firmware, Firmware::Uefi);
    assert_eq!(bsd.form.display, DisplayMode::Framebuffer);
    assert_eq!(bsd.form.ram, "6144");
    assert!(shows(
        &bsd,
        "BSD guests use the software framebuffer, HD Audio, and PS/2 mouse. Use Paste or Set up clipboard in the console toolbar for clipboard sharing."
    ));

    // BIOS-only OpenBSD auto-selects BIOS and Bochs framebuffer.
    let (mut obsd, _) = App::new();
    drop(obsd.update(Msg::Navigate(Page::Create)));
    let openbsd = Detected {
        uefi: false,
        bios: true,
        bsd: true,
        ..custom("OpenBSD", false)
    };
    choose(&mut obsd, "install76.iso", openbsd);
    assert_eq!(obsd.form.firmware, Firmware::Bios);
    assert_eq!(obsd.form.display, DisplayMode::Framebuffer);
    assert_eq!(obsd.form.ram, "4096");
}

#[test]
fn windows_needs_drivers_and_gets_its_own_defaults() {
    let (mut app, _) = App::new();
    drop(app.update(Msg::Navigate(Page::Create)));
    let values = |app: &App| {
        let f = &app.form;
        (f.firmware, f.cpus, f.ram.clone(), f.disk.clone())
    };
    let dir = std::env::temp_dir().join(format!("bluevm-{}", Uuid::new_v4()));
    std::fs::create_dir(&dir).unwrap();
    let iso = dir.join("Windows.iso").display().to_string();
    let detected = |app: &mut App, image| {
        drop(app.update(Msg::Iso(iso.clone())));
        drop(app.update(Msg::Detected(iso.clone(), Some(Ok(image)))));
    };
    let linux = values(&app);
    drop(app.update(Msg::Name("Windows".into())));
    detected(&mut app, windows_iso(true));
    let expected = (Firmware::Uefi, 4, "6144".to_string(), "64".to_string());
    assert_eq!(values(&app), expected);
    assert_eq!(app.form.resource_warning(), None);
    assert!(app.form.security.is_complete());
    // The choice stays with another image.
    click(&mut app, "Secure Boot");
    let off = Security {
        tpm: true,
        secure_boot: false,
    };
    detected(&mut app, windows_iso(true));
    assert_eq!(app.form.security, off);
    let win11 = windows_iso(true);
    for note in Firmware::Uefi.notes(off, win11.windows.as_ref()) {
        assert!(Simulator::new(app.view()).find(note).is_ok(), "{note}");
    }
    drop(app.update(Msg::AllowUnverified(true)));
    let creates = |app: &App| {
        let mut ui = Simulator::new(app.view());
        ui.click("Create VM").unwrap();
        ui.into_messages().any(|m| matches!(m, Msg::Submit))
    };
    assert!(app.form.drivers.is_empty() && !creates(&app));
    drop(app.update(Msg::Drivers("drivers.iso".into())));
    assert!(creates(&app));
    assert!(Simulator::new(app.view()).find(windows::UNTESTED).is_err());
    drop(app.update(Msg::Firmware(Firmware::Direct)));
    assert!(!creates(&app));
    assert!(
        Simulator::new(app.view())
            .find(windows::NEEDS_FIRMWARE)
            .is_ok()
    );
    drop(app.update(Msg::Firmware(Firmware::Uefi)));

    // Windows 7 auto-selects BIOS and disallows UEFI.
    let (mut win7, _) = App::new();
    drop(win7.update(Msg::Navigate(Page::Create)));
    drop(win7.update(Msg::Name("Win7".into())));
    drop(win7.update(Msg::Iso(iso.clone())));
    drop(win7.update(Msg::Detected(iso.clone(), Some(Ok(windows7_iso())))));
    assert_eq!(win7.form.firmware, Firmware::Bios);
    assert_eq!(win7.form.display, DisplayMode::Framebuffer);
    assert_eq!(win7.form.security, Security::default());
    drop(win7.update(Msg::Firmware(Firmware::Uefi)));
    assert!(
        Simulator::new(win7.view())
            .find(windows::WIN7_NEEDS_BIOS)
            .is_ok()
    );

    // A dropped file with the drivers does not replace the ISO.
    let drivers = dir.join(windows::DRIVERS.filename);
    drop(app.update(Msg::Picked(Some(drivers.clone()))));
    assert_eq!(app.form.drivers, drivers.display().to_string());
    assert_eq!(app.form.iso, iso);

    // Another system has other defaults, but choices stay.
    drop(app.update(Msg::Navigate(Page::Create)));
    detected(&mut app, windows_iso(false));
    assert!(Simulator::new(app.view()).find(windows::UNTESTED).is_ok());
    drop(app.update(Msg::Cpus(6)));
    detected(&mut app, custom("Linux", true));
    assert_eq!(values(&app), (linux.0, 6, linux.2, linux.3));

    // The drivers are often in the same folder as the ISO.
    std::fs::write(&drivers, b"").unwrap();
    detected(&mut app, windows_iso(true));
    assert_eq!(app.form.drivers, drivers.display().to_string());
    drop(app.update(Msg::Disk("40".into())));
    assert!(app.form.resource_warning().unwrap().contains("64 GiB"));
    std::fs::remove_dir_all(dir).unwrap();
}
