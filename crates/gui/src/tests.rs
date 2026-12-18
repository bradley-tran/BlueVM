use super::*;
use iced_test::Simulator;

fn click(app: &mut App, button: &str) {
    let mut ui = Simulator::new(app.view());
    ui.click(button).unwrap();
    let messages: Vec<_> = ui.into_messages().collect();
    assert!(!messages.is_empty(), "button did not fire: {button}");
    for message in messages {
        drop(app.update(message));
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
        disk_gib: 32,
        iso: bluevm_core::ISO_NAME.into(),
        installed: false,
        network: Network::offline(),
    };
    drop(app.update(Msg::Loaded(Ok(vec![Item {
        vm,
        running,
        error: None,
    }]))));
    app
}

#[test]
fn creation_and_confirmation_can_be_canceled() {
    let (mut app, _) = App::new();
    click(&mut app, "Create a VM");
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
fn edit_and_preserve_disabled_forwards() {
    let mut app = library(false);
    drop(app.update(Msg::Navigate(Page::Edit)));
    assert_eq!(app.form.cpus, 1);
    drop(app.update(Msg::Cpus(8)));
    assert_eq!(app.form.mode, NetworkMode::Off);
    drop(app.update(Msg::Network(NetworkMode::Nat)));
    click(&mut app, "Add TCP forward");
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
}

#[test]
fn running_controls() {
    let mut app = library(true);
    let mut ui = Simulator::new(app.view());
    assert!(ui.find("Open console").is_ok());
    assert!(ui.find("Delete VM").is_err());
    assert!(ui.find("Settings").is_err());
    drop(ui);
    click(&mut app, "Force off");
    assert_eq!(app.page, Page::Force);
}

#[test]
#[ignore = "writes local design review snapshots under target"]
fn render_views() {
    let mut app = library(false);
    app.items[0].vm.network = Network {
        mode: NetworkMode::Nat,
        forwards: vec!["2222:22".parse().unwrap()],
    };
    for (page, name) in [
        (Page::Home, "library-v03"),
        (Page::Create, "create-v03"),
        (Page::Edit, "settings-v03"),
    ] {
        drop(app.update(Msg::Navigate(page)));
        let mut ui = Simulator::with_size(
            iced::Settings {
                default_font: iced::Font::with_name("Segoe UI"),
                ..Default::default()
            },
            iced::Size::new(1050., 708.),
            app.view(),
        );
        let snapshot = ui
            .snapshot(if page == Page::Home {
                &Theme::Light
            } else {
                &Theme::Dark
            })
            .unwrap();
        snapshot
            .matches_image(format!("../../target/ui/{name}"))
            .unwrap();
    }
}
