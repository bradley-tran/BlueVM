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
        memory_mib: 4096,
        disk_gib: 32,
        iso: bluevm_core::ISO_NAME.into(),
        installed: false,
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
fn running_controls() {
    let mut app = library(true);
    let mut ui = Simulator::new(app.view());
    assert!(ui.find("Open console").is_ok());
    assert!(ui.find("Delete VM").is_err());
    drop(ui);
    click(&mut app, "Force off");
    assert_eq!(app.page, Page::Force);
}

#[test]
#[ignore = "writes local design review snapshots under target"]
fn render_views() {
    let mut app = library(false);
    for (page, name) in [(Page::Home, "library"), (Page::Create, "create")] {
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
