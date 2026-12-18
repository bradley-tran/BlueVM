use super::*;
use iced::{
    Alignment::Center,
    Color, Element, Fill, Font, Theme, border, font,
    widget::{
        Column, button, column, container, image, pick_list, row, rule, scrollable, space, text,
        text_input,
    },
};
type Ui<'a> = Element<'a, Msg>;
const BLUE: Color = Color::from_rgb(0.13, 0.37, 0.88);
const GREEN: Color = Color::from_rgb(0.09, 0.65, 0.45);
fn primary(_: &Theme, status: button::Status) -> button::Style {
    let color = match status {
        button::Status::Hovered => Color::from_rgb8(29, 79, 193),
        button::Status::Pressed => Color::from_rgb8(23, 63, 150),
        _ => BLUE,
    };
    button::Style {
        background: Some(color.into()),
        text_color: Color::WHITE,
        border: border::rounded(8),
        ..Default::default()
    }
}
fn outline(t: &Theme, status: button::Status) -> button::Style {
    let p = t.extended_palette();
    let mut style = button::subtle(t, status);
    if status == button::Status::Active {
        style.background = Some(p.background.base.color.into())
    }
    style.border = border::rounded(8)
        .width(1)
        .color(p.background.base.text.scale_alpha(0.19));
    style
}
fn selected(t: &Theme, status: button::Status) -> button::Style {
    let dark = t.extended_palette().is_dark;
    button::Style {
        background: Some(BLUE.scale_alpha(if dark { 0.26 } else { 0.11 }).into()),
        text_color: if dark {
            Color::from_rgb8(182, 211, 255)
        } else {
            Color::from_rgb8(19, 64, 152)
        },
        border: border::rounded(9).width(1).color(BLUE.scale_alpha(0.24)),
        ..button::subtle(t, status)
    }
}
fn monitor<'a>() -> Ui<'a> {
    let edge = Color::from_rgb8(141, 186, 255);
    let screen = container(space().width(56).height(35)).style(move |_| container::Style {
        border: border::rounded(6).width(2).color(edge),
        background: Some(BLUE.scale_alpha(0.28).into()),
        ..Default::default()
    });
    let bar = move |w, h| {
        container(space().width(w).height(h)).style(move |_| container::background(edge))
    };
    column![screen, bar(2, 6), bar(22, 2)]
        .align_x(Center)
        .into()
}
fn strong() -> Font {
    Font {
        weight: font::Weight::Semibold,
        ..Font::with_name("Segoe UI")
    }
}
fn panel(theme: &Theme) -> container::Style {
    let p = theme.extended_palette();
    container::Style {
        background: Some(p.background.weakest.color.into()),
        border: border::rounded(12)
            .width(1)
            .color(p.background.base.text.scale_alpha(0.1)),
        ..Default::default()
    }
}
fn quiet(t: &Theme) -> text::Style {
    text::Style {
        color: Some(if t.extended_palette().is_dark {
            Color::from_rgb8(184, 196, 215)
        } else {
            Color::from_rgb8(83, 99, 121)
        }),
    }
}
fn heading<'a>(s: &'a str) -> Ui<'a> {
    text(s).font(strong()).size(26).into()
}
fn label<'a>(s: &'a str) -> Ui<'a> {
    text(s).font(strong()).size(14).into()
}
fn metric(title: &str, value: String) -> Ui<'_> {
    container(
        column![
            text(title).size(13).style(quiet),
            text(value).font(strong()).size(19)
        ]
        .spacing(5),
    )
    .style(panel)
    .width(Fill)
    .padding([13, 17])
    .into()
}
fn action(s: &str, msg: Msg) -> iced::widget::Button<'_, Msg> {
    button(text(s).font(strong()).size(15))
        .style(primary)
        .padding([10, 16])
        .on_press(msg)
}
impl App {
    pub(super) fn view(&self) -> Ui<'_> {
        let mut list = Column::new().spacing(6);
        for item in &self.items {
            let active = self.selection == Some(item.vm.id);
            let indicator = if item.running {
                GREEN
            } else {
                Color::from_rgb8(137, 148, 163)
            };
            let content = row![
                container(space().width(9).height(9)).style(move |_| container::Style {
                    background: Some(indicator.into()),
                    border: border::rounded(5),
                    ..Default::default()
                }),
                column![
                    text(&item.vm.name).size(16).font(strong()),
                    text(if item.running { "Running" } else { "Stopped" }).size(13)
                ]
                .spacing(3)
            ]
            .spacing(12)
            .align_y(Center);
            list = list.push(
                button(content)
                    .padding(12)
                    .width(Fill)
                    .style(if active { selected } else { button::subtle })
                    .on_press(Msg::Select(item.vm.id)),
            );
        }
        let logo = container(text("B").size(23).font(strong()).color(Color::WHITE))
            .center(37)
            .style(|_| container::Style {
                background: Some(BLUE.into()),
                border: border::rounded(10),
                ..Default::default()
            });
        let sidebar = container(
            column![
                row![logo, text("BlueVM").font(strong()).size(26)]
                    .spacing(11)
                    .align_y(Center),
                action("+   New VM", Msg::Navigate(Page::Create)).width(Fill),
                rule::horizontal(1),
                text(format!("VIRTUAL MACHINES    {}", self.items.len()))
                    .size(12)
                    .font(strong())
                    .style(quiet),
                scrollable(list).height(Fill),
                rule::horizontal(1),
                row![
                    label("Theme"),
                    space().width(Fill),
                    pick_list(
                        [Appearance::System, Appearance::Light, Appearance::Dark],
                        Some(self.appearance),
                        Msg::Theme
                    )
                    .text_size(14)
                ]
                .align_y(Center),
                text(concat!("BlueVM  ", env!("CARGO_PKG_VERSION")))
                    .size(12)
                    .style(quiet)
            ]
            .spacing(17),
        )
        .padding(20)
        .width(246)
        .height(Fill)
        .style(|t: &Theme| container::background(t.extended_palette().background.weakest.color));
        let mut body = Column::new().spacing(18).width(Fill);
        if let Some(message) = &self.host {
            body = body.push(text(message).style(text::danger))
        }
        if let Some(message) = self.error.as_ref().or(self.notice.as_ref()) {
            let msg = text(message).size(14).width(Fill);
            let msg = if self.error.is_some() {
                msg.style(text::danger)
            } else {
                msg
            };
            let mut line = row![msg].align_y(Center);
            if !self.pending {
                line = line.push(button("Dismiss").on_press(Msg::Dismiss).style(button::text))
            }
            body = body.push(container(line).padding([10, 14]).style(panel));
        }
        let content=match self.page{
            Page::Create|Page::Edit=>self.form_view(),
            Page::Delete|Page::Force=>self.confirm(),
            Page::Home=>match self.selected(){
                Some(item)=>self.details(item),
                None=>container(column![
                    text("Your first virtual machine").font(strong()).size(30),
                    text("Install Debian Xfce from a local ISO. Your VM and its files stay on this PC.").size(16),
                    container(column![label("Debian Live Xfce   /   amd64"),text(bluevm_core::ISO_NAME).size(15),
                        text(format!("{DEFAULT_CPUS} vCPUs    ·    4 GiB memory    ·    32 GiB sparse disk")).size(14).style(quiet)].spacing(9)).style(panel).padding(20).width(Fill),
                    row![action("Create a VM",Msg::Navigate(Page::Create)),action("Choose ISO",Msg::Pick).style(outline)].spacing(10),
                    text("You can also drop an ISO onto this window.").size(14).style(quiet)
                ].spacing(19).max_width(540)).center_x(Fill).padding([80,0]).into()
            }
        };
        body = body.push(content);
        row![
            sidebar,
            rule::vertical(1),
            scrollable(container(body).padding(30).width(Fill))
                .height(Fill)
                .width(Fill)
        ]
        .height(Fill)
        .into()
    }

    fn details<'a>(&'a self, item: &'a Item) -> Ui<'a> {
        let vm = &item.vm;
        let mut head = row![heading(&vm.name), space().width(Fill)]
            .align_y(Center)
            .spacing(10);
        if item.running {
            head = head
                .push(text("Running").color(GREEN).size(15).font(strong()))
                .push(action("Open console", Msg::Control(Action::Show)));
        } else {
            head = head
                .push(text("Stopped").style(quiet).size(15))
                .push(action("Settings", Msg::Navigate(Page::Edit)).style(outline))
                .push(action("Start VM", Msg::Start));
        }
        let display: Ui<'_> = if let Some(handle) = &self.preview {
            image(handle.clone())
                .height(Fill)
                .width(Fill)
                .content_fit(iced::ContentFit::Contain)
                .into()
        } else {
            column![
                monitor(),
                text(if item.running {
                    "Starting Debian…"
                } else {
                    "Debian Xfce"
                })
                .color(Color::WHITE)
                .font(strong())
                .size(24),
                text(if item.running {
                    "Waiting for a frame"
                } else if vm.installed {
                    "Ready to boot from disk"
                } else {
                    "Ready to install from ISO"
                })
                .size(15)
                .color(Color::from_rgb8(173, 195, 229))
            ]
            .spacing(7)
            .align_x(Center)
            .into()
        };
        let screen = container(display)
            .center_x(Fill)
            .center_y(255)
            .style(|_| container::Style {
                background: Some(
                    iced::gradient::Linear::new(iced::Radians(2.1))
                        .add_stop(0., Color::from_rgb8(16, 32, 57))
                        .add_stop(1., Color::from_rgb8(28, 60, 104))
                        .into(),
                ),
                border: border::rounded(14),
                ..Default::default()
            });
        let mut body = column![
            head,
            screen,
            row![
                metric(
                    "Processor",
                    format!("{} vCPU{}", vm.cpus, if vm.cpus == 1 { "" } else { "s" })
                ),
                metric("Memory", format!("{} MiB", vm.memory_mib)),
                metric("Virtual disk", format!("{} GiB", vm.disk_gib)),
                metric("Network", vm.network.mode.to_string())
            ]
            .spacing(12)
        ]
        .spacing(16);
        if let Some(warning) = bluevm_core::cpu_warning(vm.cpus) {
            body = body.push(text(warning).style(text::warning).size(15))
        }
        if let Some(e) = &item.error {
            body = body.push(text(e).style(text::danger).size(15))
        }
        if !vm.network.forwards.is_empty() {
            let title = match vm.network.mode {
                NetworkMode::Nat => "Local TCP forwards",
                NetworkMode::Off => "Local TCP forwards · disabled",
            };
            let mut rules = column![label(title)].spacing(6);
            for rule in &vm.network.forwards {
                rules = rules.push(text(rule.to_string()).size(14));
            }
            body = body.push(container(rules).padding(14).width(Fill).style(panel));
        }
        if !vm.installed {
            let instructions = format!(
                "Open Install Debian and choose Erase disk on the {} GiB virtual disk (/dev/vda). Leave encryption off and use the default ext4 layout. Restart when installation finishes.",
                vm.disk_gib
            );
            let source = vm.iso.file_name().unwrap_or_default().to_string_lossy();
            let guide = column![
                label("Install Debian from the live desktop"),
                text(instructions).size(14),
                text(source).size(13).style(quiet)
            ]
            .spacing(7);
            body = body.push(container(guide).padding(16).width(Fill).style(panel));
        }
        let controls = if item.running {
            row![
                action("Shut down", Msg::Control(Action::Shutdown)).style(outline),
                action("Restart", Msg::Control(Action::Restart)).style(outline),
                space().width(Fill),
                action("Force off", Msg::Navigate(Page::Force)).style(button::text)
            ]
        } else {
            row![
                text("Windows Hypervisor Platform").size(14).style(quiet),
                space().width(Fill),
                action("Delete VM", Msg::Navigate(Page::Delete)).style(button::text)
            ]
        };
        body.push(controls.spacing(10).align_y(Center)).into()
    }
    fn form_view(&self) -> Ui<'_> {
        let creating = self.page == Page::Create;
        let form = &self.form;
        let mut body = column![
            heading(if creating {
                "New virtual machine"
            } else {
                "Machine settings"
            }),
            text("Debian Live Xfce    ·    x86-64").style(quiet)
        ]
        .spacing(15);
        if creating {
            body = body.push(
                column![
                    label("Name"),
                    text_input("Debian", &form.name)
                        .on_input(Msg::Name)
                        .padding(11)
                ]
                .spacing(7),
            );
        }
        if creating || !self.selected().is_some_and(|i| i.vm.installed) {
            body = body.push(
                column![
                    label("Installation ISO"),
                    row![
                        text_input("Path to ISO", &form.iso)
                            .on_input(Msg::Iso)
                            .padding(11),
                        action("Browse…", Msg::Pick).style(outline)
                    ]
                    .spacing(8)
                    .align_y(Center),
                    text(format!("Required image  {}", bluevm_core::ISO_NAME))
                        .size(13)
                        .style(quiet)
                ]
                .spacing(7),
            )
        }
        let mut fields = row![
            column![
                label("Virtual CPUs"),
                pick_list(
                    (1..=bluevm_core::MAX_CPUS).collect::<Vec<_>>(),
                    Some(form.cpus),
                    Msg::Cpus
                )
                .width(Fill)
                .padding(11),
                text(format!("1 to {} vCPUs", bluevm_core::MAX_CPUS))
                    .size(13)
                    .style(quiet)
            ]
            .width(125)
            .spacing(7),
            column![
                label("Memory (MiB)"),
                text_input("4096", &form.ram).on_input(Msg::Ram).padding(11),
                text("2048 to 16384 MiB").size(13).style(quiet)
            ]
            .spacing(7)
        ]
        .spacing(14);
        if creating {
            fields = fields.push(
                column![
                    label("Disk (GiB)"),
                    text_input("32", &form.disk).on_input(Msg::Disk).padding(11),
                    text("16 to 1024 GiB").size(13).style(quiet)
                ]
                .spacing(7),
            )
        }
        body = body.push(fields);
        if let Some(warning) = bluevm_core::cpu_warning(form.cpus) {
            body = body.push(text(warning).style(text::warning).size(15));
        }
        if creating {
            body = body.push(text("The sparse disk grows as Debian writes data.").size(15));
        }
        let hint = match form.mode {
            NetworkMode::Nat => {
                "Shares the host’s IPv4 connection, including reachable LAN services."
            }
            NetworkMode::Off => {
                "No network adapter. Saved forwards stay disabled until you select NAT."
            }
        };
        let mut network = column![
            row![
                label("Network"),
                pick_list(
                    [NetworkMode::Nat, NetworkMode::Off],
                    Some(form.mode),
                    Msg::Network
                )
                .width(100),
                space().width(Fill),
                action("Add TCP forward", Msg::AddForward).style(outline),
            ]
            .spacing(12)
            .align_y(Center),
            text(hint).size(14).style(quiet),
        ]
        .spacing(9);
        if !form.forwards.is_empty() {
            network = network.push(
                row![
                    container(label("Host port · 127.0.0.1")).width(Fill),
                    container(label("Guest port")).width(Fill),
                    space().width(100)
                ]
                .spacing(10),
            );
        }
        for (i, (host, guest)) in form.forwards.iter().enumerate() {
            network = network.push(
                row![
                    text_input("2222", host)
                        .on_input(move |v| Msg::HostPort(i, v))
                        .padding(9),
                    text_input("22", guest)
                        .on_input(move |v| Msg::GuestPort(i, v))
                        .padding(9),
                    action("Remove", Msg::RemoveForward(i))
                        .style(button::text)
                        .width(100)
                ]
                .spacing(10)
                .align_y(Center),
            );
        }
        body.push(container(network).padding(14).width(Fill).style(panel))
            .push(
                row![
                    action(
                        if creating {
                            "Create VM"
                        } else {
                            "Save settings"
                        },
                        Msg::Submit
                    ),
                    action("Cancel", Msg::Navigate(Page::Home)).style(outline)
                ]
                .spacing(10),
            )
            .into()
    }
    fn confirm(&self) -> Ui<'_> {
        let delete = self.page == Page::Delete;
        let name = self.selected().map(|v| v.vm.name.as_str()).unwrap_or("");
        column![heading(if delete{"Delete virtual machine?"}else{"Force power off?"}),
            text(if delete{format!("This permanently deletes {name} and all files on its virtual disk. The source ISO stays on this PC.")}
                else{format!("Forcing {name} off may cause data loss. Shut down from Debian when possible.")}),
            row![action("Cancel",Msg::Navigate(Page::Home)).style(outline),
                action(if delete{"Delete permanently"}else{"Force off"},Msg::Submit).style(button::danger)].spacing(10)
        ].spacing(20).into()
    }
}
