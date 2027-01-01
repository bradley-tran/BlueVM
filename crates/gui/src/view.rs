use super::*;
use bluevm_core::{members, networks};
use iced::{
    Alignment::Center,
    Color, Element, Fill, Font, Theme, border, font,
    widget::{
        Column, button, checkbox, column, container, image, pick_list, row, rule, scrollable,
        space, text, text_input,
    },
};

pub(super) type Ui<'a> = Element<'a, Msg>;
const BLUE: Color = Color::from_rgb(0.05, 0.36, 0.77);

pub(super) fn primary(_: &Theme, status: button::Status) -> button::Style {
    let color = match status {
        button::Status::Hovered => Color::from_rgb8(9, 78, 172),
        button::Status::Pressed => Color::from_rgb8(12, 68, 147),
        button::Status::Disabled => BLUE.scale_alpha(0.45),
        _ => BLUE,
    };
    button::Style {
        background: Some(color.into()),
        text_color: Color::WHITE,
        border: border::rounded(5),
        ..Default::default()
    }
}
pub(super) fn outline(t: &Theme, status: button::Status) -> button::Style {
    let p = t.extended_palette();
    let mut style = button::subtle(t, status);
    if status == button::Status::Active {
        style.background = Some(p.background.base.color.into())
    }
    style.border = border::rounded(5)
        .width(1)
        .color(p.background.base.text.scale_alpha(0.2));
    style
}
fn selected(t: &Theme, status: button::Status) -> button::Style {
    let dark = t.extended_palette().is_dark;
    button::Style {
        background: Some(BLUE.scale_alpha(if dark { 0.34 } else { 0.12 }).into()),
        border: border::rounded(6),
        ..button::subtle(t, status)
    }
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
        background: Some(p.background.base.color.into()),
        border: border::rounded(8)
            .width(1)
            .color(p.background.base.text.scale_alpha(0.15)),
        ..Default::default()
    }
}
fn quiet(t: &Theme) -> text::Style {
    text::Style {
        color: Some(if t.extended_palette().is_dark {
            Color::from_rgb8(189, 197, 208)
        } else {
            Color::from_rgb8(82, 95, 115)
        }),
    }
}
fn accent(t: &Theme) -> text::Style {
    text::Style {
        color: Some(if t.extended_palette().is_dark {
            Color::from_rgb8(143, 195, 255)
        } else {
            BLUE
        }),
    }
}
fn icon<'a>(glyph: char) -> iced::widget::Text<'a> {
    text(glyph.to_string())
        .size(16)
        .font(Font::with_name("Segoe MDL2 Assets"))
}
pub(super) fn heading(s: &str) -> Ui<'_> {
    text(s).font(strong()).size(25).into()
}
pub(super) fn label(s: &str) -> Ui<'_> {
    text(s).font(strong()).size(14).into()
}
pub(super) fn hint<'a>(s: impl Into<String>) -> Ui<'a> {
    text(s.into()).size(13).style(quiet).into()
}
pub(super) fn action(s: &str, msg: Msg) -> iced::widget::Button<'_, Msg> {
    button(text(s).font(strong()).size(14))
        .style(primary)
        .padding([8, 15])
        .on_press(msg)
}
fn tool(s: &str, glyph: char, msg: Msg) -> iced::widget::Button<'_, Msg> {
    button(
        row![icon(glyph).size(14), text(s).font(strong()).size(14)]
            .spacing(9)
            .align_y(Center),
    )
    .padding([9, 14])
    .style(primary)
    .on_press(msg)
}
fn status<'a>(state: State) -> Ui<'a> {
    let color = match state {
        State::Running => Color::from_rgb8(24, 164, 99),
        State::Suspended => Color::from_rgb8(217, 144, 24),
        State::Stopped | State::Busy => Color::from_rgb8(137, 148, 163),
    };
    row![
        container(space().width(8).height(8)).style(move |_| container::Style {
            background: Some(color.into()),
            border: border::rounded(4),
            ..Default::default()
        }),
        hint(match state {
            State::Running => "Running",
            State::Stopped => "Stopped",
            State::Busy => "Busy",
            State::Suspended => "Suspended",
        })
    ]
    .spacing(7)
    .align_y(Center)
    .into()
}
/// "UEFI" and what the VM has besides it.
fn firmware_label(firmware: Firmware, security: Security, ide: bool) -> String {
    let mut label = firmware.to_string();
    if ide {
        label += " (IDE)";
    }
    for (on, name) in [(security.tpm, "TPM"), (security.secure_boot, "Secure Boot")] {
        if on {
            label += "    ·    ";
            label += name;
        }
    }
    label
}
pub(super) fn section<'a>(glyph: char, title: &'a str, body: impl Into<Ui<'a>>) -> Ui<'a> {
    container(
        column![
            row![
                icon(glyph).style(accent),
                text(title).font(strong()).size(16)
            ]
            .align_y(Center)
            .spacing(10),
            body.into()
        ]
        .spacing(12),
    )
    .padding([15, 18])
    .width(Fill)
    .style(panel)
    .into()
}
pub(super) fn value<'a>(title: &'a str, content: impl Into<String>) -> Ui<'a> {
    row![
        container(hint(title)).width(128),
        text(content.into()).size(15).width(Fill)
    ]
    .align_y(Center)
    .into()
}

fn download_link<'a>(url: &'static str, title: &'a str) -> Ui<'a> {
    button(
        row![
            text(title).size(14).style(accent),
            icon('\u{e8a7}').size(12).style(accent)
        ]
        .spacing(7)
        .align_y(Center),
    )
    .on_press(Msg::Download(url))
    .style(button::text)
    .into()
}

fn downloads<'a>() -> Ui<'a> {
    let mut images = Column::new().spacing(10);
    for image in &INSTALLERS {
        let info = column![
            text(image.name).size(15).font(strong()),
            hint(format!(
                "{} GiB RAM    ·    {:.1} GB ISO",
                image.default_memory_mib / 1024,
                image.size_bytes as f64 / 1e9
            ))
        ]
        .spacing(2)
        .width(Fill);
        images = images
            .push(row![info, download_link(image.download_url, "Download ISO")].align_y(Center));
    }
    let info = column![
        text("Windows 11").size(15).font(strong()),
        hint(format!(
            "{} GiB RAM    ·    x64 ISO and license from Microsoft",
            windows::DEFAULT_MEMORY_MIB / 1024
        ))
    ]
    .spacing(2)
    .width(Fill);
    images
        .push(row![info, download_link(windows::DOWNLOAD_PAGE, "Open website")].align_y(Center))
        .into()
}

pub(super) fn welcome<'a>() -> Ui<'a> {
    let actions = row![
        action("Create a VM", Msg::Navigate(Page::Create)),
        action("Choose ISO", Msg::Pick).style(outline)
    ]
    .spacing(10);
    let body = column![
        icon('\u{e968}').size(42).style(accent),
        heading("Create your first virtual machine"),
        text("Choose a local ISO or download one from the publisher.").size(16),
        section('\u{e7f4}', "Supported installers", downloads()),
        actions,
        hint("You can also drop an ISO or an exported VM onto this window.")
    ]
    .spacing(18)
    .max_width(500);
    container(body).center(Fill).into()
}

/// A VM that this version cannot use. It stays as it is.
fn unreadable<'a>(vm: &Unreadable) -> Ui<'a> {
    let about = column![
        text(vm.reason.clone()).size(14),
        hint("BlueVM does not change or delete this VM. Your other VMs are not affected."),
        hint(format!("ID  {}", vm.id)),
    ]
    .spacing(7);
    column![
        text(vm.label()).font(strong()).size(25).width(Fill),
        section('\u{e7ba}', "This VM cannot be used", about)
    ]
    .spacing(20)
    .into()
}

impl App {
    fn sidebar(&self) -> Ui<'_> {
        let mut list = Column::new().spacing(4);
        let (items, unreadable) = self.matching();
        let count = items.len() + unreadable.len();
        let entry = |id, glyph, about: Column<'static, Msg>| {
            let active = self.selection == Some(id);
            let left =
                container(space().width(3).height(29)).style(move |t: &Theme| container::Style {
                    background: active.then_some(
                        if t.extended_palette().is_dark {
                            Color::from_rgb8(135, 192, 255)
                        } else {
                            BLUE
                        }
                        .into(),
                    ),
                    border: border::rounded(2),
                    ..Default::default()
                });
            let about = about.spacing(3).width(Fill);
            button(
                row![left, icon(glyph).size(19).style(quiet), about]
                    .align_y(Center)
                    .spacing(11),
            )
            .width(Fill)
            .padding([9, 6])
            .style(if active { selected } else { button::subtle })
            .on_press_maybe((!self.pending).then_some(Msg::Select(id)))
        };
        let name = |name: String| text(name).font(strong()).size(15).width(Fill);
        for item in items {
            let working = self.selection == Some(item.vm.id)
                && self.job.as_ref().is_some_and(|job| {
                    matches!(
                        job.kind,
                        JobKind::Clone | JobKind::Export | JobKind::CopyOut
                    )
                });
            let image = item.vm.installer_id.image();
            let about = column![
                name(item.vm.name.clone()),
                hint(image.map_or(item.vm.guest_name(), |i| i.short_name)),
                status(if working { State::Busy } else { item.state })
            ];
            list = list.push(entry(item.vm.id, '\u{e7f4}', about));
        }
        for vm in unreadable {
            let about = column![name(vm.label()), hint("Cannot be used")];
            list = list.push(entry(vm.id, '\u{e7ba}', about));
        }
        if count == 0 {
            let empty = self.items.is_empty() && self.unreadable.is_empty();
            list = list.push(
                container(hint(if empty {
                    "No virtual machines yet"
                } else {
                    "No matching VMs"
                }))
                .padding(8),
            )
        }
        let mark = container(icon('\u{e7f4}').size(20).color(Color::WHITE))
            .center(35)
            .style(|_| container::Style {
                background: Some(BLUE.into()),
                border: border::rounded(8),
                ..Default::default()
            });
        let mut search = row![
            text_input("Search virtual machines", &self.search)
                .on_input_maybe((!self.pending).then_some(Msg::Search))
                .size(14)
                .padding(9)
        ]
        .spacing(4)
        .align_y(Center);
        if !self.search.is_empty() {
            search = search.push(
                button(icon('\u{e711}').size(12))
                    .style(button::subtle)
                    .on_press(Msg::Search(String::new())),
            )
        }
        let sidebar = column![
            row![mark, text("BlueVM").font(strong()).size(23)]
                .spacing(11)
                .align_y(Center),
            row![
                tool("New VM", '\u{e710}', Msg::Navigate(Page::Create))
                    .on_press_maybe((!self.pending).then_some(Msg::Navigate(Page::Create)))
                    .width(Fill),
                action("Import", Msg::Navigate(Page::Import))
                    .style(outline)
                    .padding([9, 12])
                    .on_press_maybe((!self.pending).then_some(Msg::Navigate(Page::Import)))
            ]
            .spacing(8),
            search,
            row![
                label("Virtual machines"),
                space().width(Fill),
                hint(count.to_string())
            ]
            .align_y(Center),
            scrollable(list).height(Fill).width(Fill),
            rule::horizontal(1),
            row![
                icon('\u{e790}').style(quiet),
                label("Theme"),
                space().width(Fill),
                pick_list(
                    [Appearance::System, Appearance::Light, Appearance::Dark],
                    Some(self.appearance),
                    Msg::Theme
                )
                .text_size(14)
                .padding(7)
            ]
            .align_y(Center)
            .spacing(8),
            hint(concat!("BlueVM  ", env!("CARGO_PKG_VERSION")))
        ]
        .spacing(15)
        .height(Fill);
        container(sidebar)
            .width(244)
            .height(Fill)
            .padding([21, 16])
            .style(|t: &Theme| container::background(t.extended_palette().background.weakest.color))
            .into()
    }
    pub(super) fn view(&self) -> Ui<'_> {
        let mut body = Column::new().spacing(12).width(Fill);
        if let Some(message) = &self.host {
            body = body.push(text(message).size(14).style(text::danger))
        }
        if let Some(message) = self.error.as_ref().or(self.notice.as_ref()) {
            let mut line =
                row![
                    text(message)
                        .size(14)
                        .width(Fill)
                        .style(if self.error.is_some() {
                            text::danger
                        } else {
                            quiet
                        })
                ]
                .align_y(Center)
                .spacing(8);
            if !self.pending {
                line = line.push(
                    button(text("Dismiss").size(13))
                        .on_press(Msg::Dismiss)
                        .style(button::text),
                )
            }
            body = body.push(container(line).padding([8, 12]).style(panel));
        }
        let content = match self.page {
            _ if let Some(job) = &self.job => self.progress(job),
            Page::Export => self.export_view(),
            Page::Import => self.import_view(),
            Page::CopyOut => self.copy_out_view(),
            Page::Create | Page::Edit | Page::EditRunning | Page::Clone(_) => self.form_view(),
            Page::Delete | Page::Force | Page::Discard => self.confirm(),
            Page::Snapshots | Page::Restore(_) | Page::DeleteSnapshot(_) | Page::Compact => {
                self.snapshots_view()
            }
            Page::Home => match self.selected() {
                Some(item) => self.details(item),
                None => match self.selected_unreadable() {
                    Some(vm) => unreadable(vm),
                    None => welcome(),
                },
            },
        };
        body = body.push(content);
        row![
            self.sidebar(),
            rule::vertical(1),
            container(body).padding([22, 26]).width(Fill).height(Fill)
        ]
        .height(Fill)
        .into()
    }
    fn details<'a>(&'a self, item: &'a Item) -> Ui<'a> {
        let vm = &item.vm;
        let mut head = row![
            column![
                text(&vm.name).font(strong()).size(25).width(Fill),
                row![status(item.state), hint(vm.guest_name())]
                    .spacing(12)
                    .align_y(Center)
            ]
            .spacing(5)
            .width(Fill)
        ]
        .spacing(10)
        .align_y(Center);
        if item.state == State::Running {
            head = head
                .push(tool("Settings", '\u{e713}', Msg::Navigate(Page::EditRunning)).style(outline))
                .push(tool("Open console", '\u{e8a7}', Msg::Control(Action::Show)));
        } else if item.state == State::Stopped {
            head = head
                .push(tool("Settings", '\u{e713}', Msg::Navigate(Page::Edit)).style(outline))
                .push(tool("Start VM", '\u{e768}', Msg::Start));
        } else if item.state == State::Suspended {
            head = head.push(tool("Resume", '\u{e768}', Msg::Start));
        }
        let mut body = Column::new().spacing(12).width(Fill);
        if let Some(e) = &item.error {
            body = body.push(text(e).style(text::danger).size(14))
        }
        if let Some(warning) = bluevm_core::cpu_warning(vm.cpus) {
            body = body.push(text(warning).style(text::warning).size(14))
        }
        if let Some(warning) = vm.installer_id.warning(vm.cpus, vm.memory_mib, vm.disk_gib) {
            body = body.push(text(warning).style(text::warning).size(14));
        }
        if item.state == State::Running {
            let display: Ui<'_> = if let Some(handle) = &self.preview {
                image(handle.clone())
                    .height(Fill)
                    .width(Fill)
                    .content_fit(iced::ContentFit::Contain)
                    .into()
            } else {
                container(
                    text("Waiting for the guest display…")
                        .size(15)
                        .color(Color::WHITE),
                )
                .center(Fill)
                .into()
            };
            body = body.push(
                button(
                    container(display)
                        .center_x(Fill)
                        .center_y(258)
                        .style(|_| container::background(Color::BLACK)),
                )
                .padding(0)
                .width(Fill)
                .style(button::subtle)
                .on_press(Msg::Control(Action::Show)),
            );
            body = body.push(
                row![
                    tool("Suspend", '\u{e769}', Msg::Control(Action::Suspend)).style(outline),
                    tool("Shut down", '\u{e7e8}', Msg::Control(Action::Shutdown)).style(outline),
                    tool("Restart", '\u{e777}', Msg::Control(Action::Restart)).style(outline),
                    space().width(Fill),
                    action("Force off", Msg::Navigate(Page::Force)).style(button::text)
                ]
                .spacing(10)
                .align_y(Center),
            );
        }
        if item.state == State::Suspended
            && let Some(saved) = &vm.suspended
        {
            let details = column![
                text("Resume to continue where you left off. To change settings, resume and shut down the VM first.").size(14),
                hint(format!(
                    "Saved {}    ·    {} MiB on disk",
                    saved.created_utc,
                    saved.bytes >> 20
                )),
            ]
            .spacing(7)
            .width(Fill);
            body = body.push(section(
                '\u{e769}',
                "Suspended",
                row![
                    details,
                    action("Discard saved state", Msg::Navigate(Page::Discard)).style(outline)
                ]
                .spacing(16)
                .align_y(Center),
            ));
        }
        if let Some(windows) = vm.windows.as_ref().filter(|_| !vm.installed) {
            let disk = vm.disk_gib;
            let mut guide = column![
                text(format!(
                    "Choose the edition that you have a license for, and the {disk} GiB disk. Windows restarts several times. BlueVM installs the drivers before the first sign-in and the guest tools right after it."
                ))
                .size(14),
                text(windows::IMAGE_WARNING).size(14).style(text::warning),
            ]
            .spacing(7);
            if let Some(custom) = &vm.custom_iso {
                guide = guide.push(hint(format!("SHA-256  {}", custom.sha256)));
            }
            for path in [&vm.iso, &windows.drivers] {
                let name = path.file_name().unwrap_or_default().to_string_lossy();
                guide = guide.push(hint(name.into_owned()));
            }
            body = body.push(section('\u{e946}', "Install Windows", guide));
        } else if !vm.installed {
            let disk = format!("the {} GiB virtual disk (/dev/vda)", vm.disk_gib);
            let direct = vm.firmware() == Firmware::Direct;
            let (title, instructions) = match vm.installer_id {
                InstallerId::Debian => (
                    "Install Debian Xfce",
                    format!(
                        "Open Install Debian on the live desktop. Choose Erase disk on {disk}.{} Then restart.",
                        // It encrypts `/boot` as well.
                        if direct {
                            " Leave encryption off, because this installer only supports it with UEFI firmware."
                        } else {
                            ""
                        }
                    ),
                ),
                InstallerId::Ubuntu => (
                    "Install Ubuntu Desktop",
                    format!(
                        "Choose Install Ubuntu and Interactive installation. Choose Erase disk and install Ubuntu on {disk}, then restart."
                    ),
                ),
                InstallerId::Fedora => (
                    "Install Fedora Workstation",
                    format!(
                        "Choose Install Fedora. Let it use all of {disk} with the default partitions, then restart."
                    ),
                ),
                InstallerId::Other => (
                    "Install Linux",
                    format!(
                        "Install to {disk}. The default partitions work for most distributions.{} Then restart.",
                        if direct {
                            " If you encrypt the disk, /boot has to stay unencrypted."
                        } else {
                            ""
                        }
                    ),
                ),
            };
            let source = vm.iso.file_name().unwrap_or_default().to_string_lossy();
            let mut guide = column![text(instructions).size(14), hint(source)].spacing(7);
            if let Some(custom) = &vm.custom_iso {
                guide = guide
                    .push(
                        text(bluevm_core::UNVERIFIED_WARNING)
                            .size(14)
                            .style(text::warning),
                    )
                    .push(hint(format!("SHA-256  {}", custom.sha256)));
            }
            body = body.push(section('\u{e946}', title, guide));
        }
        let (w, h) = vm.resolution.dimensions();
        body = body.push(section(
            '\u{e7f4}',
            "Hardware",
            column![
                value(
                    "Processor",
                    format!("{} vCPU{}", vm.cpus, if vm.cpus == 1 { "" } else { "s" })
                ),
                row![
                    value(
                        "Memory",
                        format!(
                            "{} MiB{}",
                            vm.memory_mib,
                            item.memory.map_or_else(String::new, |used| {
                                let used = bluevm_core::size_label(used);
                                format!("    ·    {used} used on Windows")
                            })
                        )
                    ),
                    (item.memory.is_some() && !self.pending).then(|| {
                        action("Reclaim memory", Msg::Control(Action::ReclaimMemory)).style(outline)
                    })
                ]
                .align_y(Center),
                value(
                    "Firmware",
                    firmware_label(vm.firmware(), vm.security(), vm.ide)
                ),
                rule::horizontal(1),
                value("Display", format!("{w} × {h}    ·    {}", vm.display)),
                value(
                    "Audio",
                    match (vm.audio, vm.uses_hda(), vm.has_microphone()) {
                        (AudioMode::On, true, false) => "On    ·    HD Audio",
                        (AudioMode::On, true, true) => "On, with microphone    ·    HD Audio",
                        (AudioMode::On, false, false) => "On    ·    Virtio sound",
                        (AudioMode::On, false, true) => "On, with microphone    ·    Virtio sound",
                        (AudioMode::Off, ..) => "Off",
                    }
                ),
                value(
                    "Clipboard",
                    match vm.clipboard {
                        ClipboardMode::Bidirectional => "Bidirectional    ·    Virtio serial",
                        ClipboardMode::HostToGuest => "Host to guest    ·    Virtio serial",
                        ClipboardMode::GuestToHost => "Guest to host    ·    Virtio serial",
                        ClipboardMode::Off => "Off",
                    }
                ),
                value(
                    "Storage",
                    format!(
                        "{} GiB    ·    {}{}",
                        vm.disk_gib,
                        if vm.depth() == 0 {
                            "Sparse RAW"
                        } else {
                            "Copy-on-write"
                        },
                        item.used.map_or_else(String::new, |used| {
                            format!("    ·    {} used", bluevm_core::size_label(used))
                        })
                    )
                )
            ]
            .spacing(10),
        ));
        if vm.installed {
            body = body.push(
                container(
                    row![
                        column![
                            label("Disk and snapshots"),
                            hint(format!(
                                "{} saved   ·   {} active layers",
                                vm.snapshots().len(),
                                vm.depth()
                            ))
                        ]
                        .spacing(4)
                        .width(Fill),
                        (item.state == State::Stopped && !self.pending).then(|| {
                            action("Clone VM", Msg::Navigate(Page::Clone(None))).style(outline)
                        }),
                        (item.state == State::Stopped && !self.pending).then(|| {
                            action("Export", Msg::Navigate(Page::Export)).style(outline)
                        }),
                        (item.state == State::Running && !self.pending).then(|| {
                            action("Copy from guest", Msg::Navigate(Page::CopyOut)).style(outline)
                        }),
                        (item.state == State::Running && !self.pending).then(|| {
                            action("Reclaim space", Msg::Control(Action::Reclaim)).style(outline)
                        }),
                        action("Snapshots", Msg::Navigate(Page::Snapshots)).style(outline)
                    ]
                    .spacing(10)
                    .align_y(Center),
                )
                .padding(16)
                .style(panel),
            );
        }
        if let Some(disc) = &vm.disc {
            let changes = item.state != State::Busy && !self.pending;
            body = body.push(
                container(
                    row![
                        column![label("DVD drive"), hint(disc.display().to_string())]
                            .spacing(4)
                            .width(Fill),
                        (item.state == State::Stopped && !self.pending).then(|| action(
                            "Start from disc",
                            Msg::StartFromDisc
                        )
                        .style(outline)),
                        changes.then(|| action("Eject", Msg::Eject).style(outline))
                    ]
                    .spacing(10)
                    .align_y(Center),
                )
                .padding(16)
                .style(panel),
            );
        }
        let mut net = column![value(
            "Adapter",
            match vm.network.mode {
                NetworkMode::Nat => "IPv4 NAT",
                NetworkMode::Private => "Private, without other connections",
                NetworkMode::Off => "Off",
            }
        )]
        .spacing(10);
        if let Some(joined) = &vm.network.joined {
            net = net.push(value("VM network", joined.name.as_str()));
        }
        if let Some(joined) = vm.network.active() {
            let members = members(self.items.iter().map(|item| &item.vm), &joined.name);
            let (own, others): (Vec<_>, Vec<_>) = members.into_iter().partition(|m| m.id == vm.id);
            for own in own {
                let copy = action("Copy name", Msg::Copy(own.hostname())).style(button::text);
                let address = format!("{}    ·    {}", own.address, own.hostname());
                net = net.push(row![value("In this network", address), copy].align_y(Center));
            }
            for (i, other) in others.iter().enumerate() {
                net = net.push(value(
                    if i == 0 { "Reaches" } else { "" },
                    format!(
                        "{}    ·    {}    ·    {}",
                        other.address,
                        other.hostname(),
                        other.name
                    ),
                ));
            }
            if others.is_empty() {
                net = net.push(hint("No other VM is in this network yet."));
            }
        }
        for (i, rule) in vm.network.forwards.iter().enumerate() {
            net = net.push(value(
                if i == 0 { "Port forwards" } else { "" },
                format!(
                    "{}{}",
                    rule,
                    if vm.network.mode == NetworkMode::Off {
                        "    (disabled)"
                    } else {
                        ""
                    }
                ),
            ))
        }
        body = body.push(section('\u{e774}', "Network", net));
        let mut shared = Column::new().spacing(10);
        if vm.shares.is_empty() {
            shared = shared
                .push(value("Folders", "None"))
                .push(hint(match vm.windows {
                    Some(_) => "Add host folders in Settings to share files with the guest.",
                    None => "Add host folders in Settings to share files at /mnt/shared.",
                }));
        } else {
            shared = shared.push(match vm.windows {
                Some(_) => hint(windows::SHARES_NOTE),
                None => value("Guest path", GUEST_SHARE_ROOT),
            });
            for (i, share) in vm.shares.iter().enumerate() {
                let mode = if share.read_only {
                    "Read-only"
                } else {
                    "Read-write"
                };
                shared = shared.push(value(
                    if i == 0 { "Folders" } else { "" },
                    format!(
                        "{}    ·    {mode}    ·    {}",
                        share.name,
                        share.path.display()
                    ),
                ));
                if !share.path.is_dir() {
                    shared = shared.push(
                        text(format!(
                            "Folder “{}” was not found at {}. {}",
                            share.name,
                            share.path.display(),
                            match item.state {
                                State::Suspended => "Put it back before resuming.",
                                State::Running => "Fix or remove it in Settings.",
                                _ => "Fix or remove it before starting.",
                            }
                        ))
                        .size(13)
                        .style(text::warning),
                    );
                }
            }
        }
        body = body.push(section('\u{e8b7}', "Shared folders", shared));
        if matches!(item.state, State::Stopped | State::Suspended) {
            body = body.push(
                row![
                    hint("Windows Hypervisor Platform"),
                    space().width(Fill),
                    action("Delete VM", Msg::Navigate(Page::Delete)).style(button::text)
                ]
                .align_y(Center),
            )
        }
        column![
            head,
            scrollable(container(body).padding(iced::Padding::default().right(16)))
                .width(Fill)
                .height(Fill)
        ]
        .spacing(20)
        .into()
    }

    fn snapshots_view(&self) -> Ui<'_> {
        let Some(item) = self.selected() else {
            return welcome();
        };
        let vm = &item.vm;
        let state = item.state;
        let full = vm.depth() >= bluevm_core::MAX_DEPTH;
        let back = action("Cancel", Msg::Navigate(Page::Snapshots)).style(outline);
        let mut dialog = Column::new().spacing(16).max_width(510);
        let mut enabled = state != State::Busy && !self.pending;
        let commit = match self.page {
            Page::Restore(id) | Page::DeleteSnapshot(id) => {
                let Some(s) = vm.snapshots().iter().find(|s| s.id == id) else {
                    return column![text("This snapshot is no longer available."), back]
                        .spacing(12)
                        .into();
                };
                if matches!(self.page, Page::Restore(_)) {
                    let after = match (s.memory.is_some(), state == State::Running) {
                        (true, true) => "It continues running from that moment.",
                        (true, false) => "It will be suspended at that moment, ready to resume.",
                        (false, true) => {
                            "This snapshot has no memory, so the VM starts again from its disk."
                        }
                        (false, false) => "This snapshot has no memory, so the VM will be stopped.",
                    };
                    dialog = dialog.push(heading("Restore snapshot?")).push(text(format!(
                        "Restore {} to “{}” ({})? {after}",
                        vm.name, s.name, s.created_utc
                    )));
                    let changes = vm.restored_settings(s);
                    if !changes.is_empty() {
                        let mut list = column![label("Settings that also go back")].spacing(4);
                        for change in changes {
                            list = list.push(text(change).size(14));
                        }
                        dialog = dialog.push(list);
                    }
                    dialog = dialog
                        .push(hint(
                            "Port forwards, the DVD drive, shared folders and the files in them stay as they are now.",
                        ))
                        .push(
                            checkbox(self.keep_current)
                                .label(if state == State::Stopped {
                                    "Keep current disk as a snapshot"
                                } else {
                                    "Keep current disk and memory as a snapshot"
                                })
                                .on_toggle(Msg::KeepCurrent),
                        );
                    if !self.keep_current {
                        dialog = dialog.push(
                            text(match state {
                                State::Running => "The VM loses its power. Its memory and changes unique to the current disk will be permanently lost.",
                                State::Suspended => "The saved memory and changes unique to the current disk will be permanently lost.",
                                _ => "Changes unique to the current disk will be permanently lost.",
                            })
                            .style(text::danger),
                        );
                    } else if full {
                        enabled = false;
                        dialog = dialog.push(
                            text(if state == State::Running {
                                "To keep the current state, suspend or shut down the VM and consolidate its disk first."
                            } else {
                                "Consolidate first to keep the current disk."
                            })
                            .style(text::warning),
                        );
                    } else {
                        dialog = dialog.push(hint(
                            "You can undo this restore using the new “Before restore” snapshot.",
                        ));
                    }
                    "Restore snapshot"
                } else {
                    dialog = dialog.push(heading("Delete snapshot?"))
                        .push(text(format!("Permanently remove “{}” from {}? Shared layers remain on disk while another snapshot or the VM needs them.",s.name,vm.name)));
                    "Delete snapshot"
                }
            }
            Page::Compact => {
                dialog = dialog.push(heading("Consolidate disk layers?"))
                    .push(text(format!("Combine {} active layers into one for {}. All snapshots will be kept. This may require another {} GiB plus metadata and can take several minutes.",vm.depth(),vm.name,vm.disk_gib)));
                if state == State::Running {
                    enabled = false;
                    dialog = dialog.push(hint("Suspend or shut down the VM first."));
                }
                "Consolidate disk"
            }
            _ => return self.snapshot_list(item),
        };
        if state == State::Busy && !self.pending {
            dialog = dialog.push(hint("Wait for the current operation to finish."));
        }
        let mut confirm = button(text(commit).font(strong()).size(14))
            .padding([8, 15])
            .on_press_maybe(enabled.then_some(Msg::Submit))
            .style(primary);
        if matches!(self.page, Page::DeleteSnapshot(_))
            || matches!(self.page, Page::Restore(_)) && !self.keep_current
        {
            confirm = confirm.style(button::danger);
        }
        container(dialog.push(row![back, confirm].spacing(10)))
            .center(Fill)
            .into()
    }

    fn snapshot_list<'a>(&'a self, item: &'a Item) -> Ui<'a> {
        let vm = &item.vm;
        let state = item.state;
        let ready = state != State::Busy && !self.pending;
        let full = vm.depth() >= bluevm_core::MAX_DEPTH;
        let head = row![
            column![heading("Snapshots"), hint(&vm.name)]
                .spacing(5)
                .width(Fill),
            action("Back to VM", Msg::Navigate(Page::Home)).style(outline)
        ]
        .align_y(Center);
        let mut body = Column::new().spacing(14).width(Fill);
        let mut controls = column![
            label("System disk"),
            hint(format!(
                "{} GiB   ·   {} of {} layers in use",
                vm.disk_gib,
                vm.depth(),
                bluevm_core::MAX_DEPTH
            ))
        ]
        .spacing(5)
        .width(Fill);
        if full {
            controls = controls.push(
                text(if state == State::Running {
                    "Suspend or shut down the VM and consolidate to make room for more snapshots."
                } else {
                    "Consolidate to make room for more snapshots."
                })
                .size(14)
                .style(text::warning),
            );
        }
        let mut disk = row![controls].spacing(12).align_y(Center);
        if ready && state != State::Running && vm.depth() > 1 {
            disk = disk.push(action("Consolidate", Msg::Navigate(Page::Compact)).style(outline));
        }
        body = body.push(container(disk).padding(16).style(panel));
        if !ready {
            body = body.push(hint("Wait for the current operation to finish."));
        } else if !full {
            if vm.storage.is_none() {
                body = body.push(hint(bluevm_core::SNAPSHOT_WARNING));
            }
            let name = &self.snapshot_name;
            let error = if vm
                .snapshots()
                .iter()
                .any(|s| s.name.to_lowercase() == name.to_lowercase())
            {
                Some("A snapshot with this name already exists.".to_owned())
            } else {
                bluevm_core::validate_snapshot_name(name)
                    .err()
                    .map(|e| e.to_string())
            };
            body = body.push(
                row![
                    text_input("Snapshot name", name)
                        .on_input(Msg::SnapshotName)
                        .padding(9)
                        .on_submit_maybe(error.is_none().then_some(Msg::Submit)),
                    button(text("Create snapshot").size(14).font(strong()))
                        .padding([10, 14])
                        .on_press_maybe(error.is_none().then_some(Msg::Submit))
                        .style(primary)
                ]
                .align_y(Center)
                .spacing(10),
            );
            if !name.is_empty()
                && let Some(message) = error
            {
                body = body.push(text(message).size(14).style(text::danger));
            }
            body = body.push(hint(match state {
                State::Running => {
                    "Saves the disk and the memory. The guest pauses for some seconds."
                }
                State::Suspended => "Saves the disk and the memory of the suspended VM.",
                _ => "Saves the disk. Take the snapshot while the VM runs to include its memory.",
            }));
        }
        if vm.snapshots().is_empty() {
            body = body.push(hint("No snapshots yet. Take one before installing updates or trying a new configuration."));
        }
        for s in vm.snapshots() {
            let contents = match &s.memory {
                Some(memory) => {
                    let size = bluevm_core::size_label(memory.bytes);
                    let old = item.unencrypted.contains(&s.id);
                    let note = if old { "    ·    Not encrypted" } else { "" };
                    format!("With memory    ·    {size}{note}")
                }
                None => "Disk only".into(),
            };
            let about = hint(format!("{}    ·    {contents}", s.created_utc));
            let mut line = row![column![label(&s.name), about].spacing(4).width(Fill)]
                .align_y(Center)
                .spacing(8);
            if ready && state == State::Stopped {
                let clone = Msg::Navigate(Page::Clone(Some(s.id)));
                line = line.push(action("Clone", clone).style(outline));
            }
            if ready {
                line = line
                    .push(action("Restore", Msg::Navigate(Page::Restore(s.id))).style(outline))
                    .push(
                        action("Delete", Msg::Navigate(Page::DeleteSnapshot(s.id)))
                            .style(button::text),
                    );
            }
            body = body.push(container(line).padding(14).style(panel));
        }
        column![
            head,
            scrollable(container(body).padding(iced::Padding::default().right(16))).height(Fill)
        ]
        .spacing(18)
        .into()
    }
    fn progress<'a>(&self, job: &'a Job) -> Ui<'a> {
        let done = job.processed.load(Ordering::Relaxed);
        let total = job.total.load(Ordering::Relaxed);
        let percent = (done * 100).checked_div(total).unwrap_or(0).min(100);
        let mut content = column![
            heading(job.kind.title()),
            text(&job.name).size(17),
            iced::widget::progress_bar(0.0..=1.0, percent as f32 / 100.).girth(10),
            hint(if total == 0 {
                "Preparing…".into()
            } else {
                format!(
                    "{percent}%   ·   {} of {} MiB processed",
                    done >> 20,
                    total >> 20
                )
            }),
        ]
        .spacing(16)
        .max_width(495);
        let (question, keep) = job.kind.close();
        if job.cancel.load(Ordering::Relaxed) {
            content = content.push(text("Canceling and cleaning up…").size(15));
        } else if self.close_request.is_some() {
            content = content.push(text(question).size(16)).push(
                row![
                    action(keep, Msg::KeepWorking),
                    action("Cancel and close", Msg::CancelJob).style(button::danger),
                ]
                .spacing(10),
            );
        } else {
            content = content.push(action("Cancel", Msg::CancelJob).style(outline));
        }
        container(content).center(Fill).into()
    }
    /// The DVD drive of an installed VM.
    fn drive(&self) -> Ui<'_> {
        let f = &self.form;
        let before = self.selected().and_then(|item| item.vm.disc.as_ref());
        let mut drive = column![
            row![
                text_input("Empty", &f.disc)
                    .on_input(Msg::Disc)
                    .size(15)
                    .padding(8),
                action("Browse…", Msg::PickDisc).style(outline),
                (!f.disc.is_empty())
                    .then(|| action("Eject", Msg::Disc(String::new())).style(outline))
            ]
            .spacing(10),
            hint("An ISO with drivers, programs or a rescue system. The guest can read it, but not change it.")
        ]
        .spacing(8);
        if self.page == Page::EditRunning && before.is_some_and(|d| *d != *f.disc.trim()) {
            drive = drive.push(
                checkbox(f.force_disc)
                    .label("Take the present disc out even if the guest uses it")
                    .on_toggle(Msg::ForceDisc),
            );
        }
        drive.into()
    }
    /// How a new VM starts, and whether its image can start that way.
    fn firmware(&self) -> (Ui<'_>, bool) {
        let f = &self.form;
        let detected = f.detected();
        let usable = detected.is_none_or(|d| d.supports(f.firmware));
        let about = match f.firmware {
            Firmware::Direct => {
                "BlueVM starts the Linux kernel itself, without a boot menu. This is right for most systems."
            }
            Firmware::Uefi => "Starts the system like a PC, with its own boot menu.",
            Firmware::Bios => {
                "Starts the system with a legacy PC BIOS, for older Linux or Windows."
            }
        };
        let mut content = column![
            row![
                column![label("Firmware"), hint(about)]
                    .spacing(5)
                    .width(Fill),
                pick_list(Firmware::ALL, Some(f.firmware), Msg::Firmware)
                    .width(145)
                    .padding(8)
                    .text_size(15)
            ]
            .align_y(Center)
            .spacing(12)
        ]
        .spacing(8);
        let windows_media = detected.and_then(|d| d.windows.as_ref());
        if !usable {
            if let Some(detected) = detected {
                content = content.push(
                    text(detected.unsupported_reason(f.firmware))
                        .size(13)
                        .style(text::danger),
                );
            }
        } else if f.firmware == Firmware::Uefi {
            if detected.is_some_and(|d| !d.direct && d.windows.is_none()) {
                content = content.push(hint(bluevm_core::NEEDS_UEFI));
            }
            content = content.push(self.security());
            for note in f.firmware.notes(f.security, windows_media) {
                content = content.push(text(note).size(13).style(text::warning));
            }
        } else if f.firmware == Firmware::Bios {
            if let Some(detected) = detected.filter(|d| !d.direct && !d.uefi) {
                let reason = if detected.windows.is_some() {
                    windows::WIN7_NEEDS_BIOS
                } else {
                    bluevm_core::NEEDS_BIOS
                };
                content = content.push(hint(reason));
            }
            if !f.is_windows() {
                content = content.push(
                    checkbox(f.ide)
                        .label("Legacy IDE drives (for ReactOS and older systems)")
                        .on_toggle(Msg::Ide)
                        .size(16)
                        .text_size(14),
                );
            }
            for note in f.firmware.notes(Security::default(), windows_media) {
                content = content.push(text(note).size(13).style(text::warning));
            }
        }
        if usable && detected.is_some_and(|d| d.bsd) {
            content = content.push(hint(
                "BSD guests use the software framebuffer, HD Audio, and PS/2 mouse. Use Paste or Set up clipboard in the console toolbar for clipboard sharing.",
            ));
        }
        (content.into(), usable)
    }
    /// What a VM with UEFI firmware can have besides it.
    fn security(&self) -> Ui<'_> {
        let now = self.form.security;
        column![
            checkbox(now.tpm)
                .label("TPM")
                .on_toggle(move |tpm| Msg::Security(Security { tpm, ..now })),
            hint("Keeps keys for the guest, for example the one of an encrypted disk. Only your Windows account on this PC can open it. To move the VM, export it."),
            checkbox(now.secure_boot)
                .label("Secure Boot")
                .on_toggle(move |secure_boot| Msg::Security(Security { secure_boot, ..now })),
            hint("Only starts systems that Microsoft has signed. Some Linux distributions are not signed, for example Arch."),
        ]
        .spacing(8)
        .into()
    }
    /// Where the drivers for a new Windows guest are.
    fn drivers(&self) -> Ui<'_> {
        let image = &windows::DRIVERS;
        column![
            label("Windows drivers"),
            row![
                text_input("Path to ISO", &self.form.drivers)
                    .on_input(Msg::Drivers)
                    .size(15)
                    .padding(8),
                action("Browse…", Msg::PickDrivers).style(outline)
            ]
            .spacing(10),
            row![
                hint(format!(
                    "{}    ·    {:.1} GB    ·    SHA-256 checked",
                    image.filename,
                    image.size_bytes as f64 / 1e9
                )),
                space().width(Fill),
                download_link(image.download_url, "Download ISO")
            ]
            .align_y(Center),
        ]
        .spacing(8)
        .into()
    }
    fn form_view(&self) -> Ui<'_> {
        let f = &self.form;
        let creating = self.page == Page::Create;
        let cloning = matches!(self.page, Page::Clone(_));
        let running = self.page == Page::EditRunning;
        let back = if matches!(self.page, Page::Clone(Some(_))) {
            Page::Snapshots
        } else {
            Page::Home
        };
        let needs_iso = creating || !self.selected().is_some_and(|i| i.vm.installed);
        let mut general = Column::new().spacing(8);
        let mut valid = true;
        if let Page::Clone(snapshot) = self.page {
            let Some(item) = self.selected() else {
                return welcome();
            };
            let disk = match snapshot {
                None => "Current disk".to_string(),
                Some(id) => {
                    let Some(s) = item.vm.snapshots().iter().find(|s| s.id == id) else {
                        return column![
                            text("This snapshot is no longer available."),
                            action("Back to snapshots", Msg::Navigate(back))
                        ]
                        .spacing(12)
                        .into();
                    };
                    format!("Snapshot “{}”", s.name)
                }
            };
            general = general
                .push(value("Source", format!("{}   ·   {disk}", item.vm.name)))
                .push(hint(format!(
                    "Independent disk with no snapshot history. Allow up to {} GiB of free space.",
                    f.disk
                )))
                .push(text(item.vm.clone_warning()).size(14).style(text::warning));
            if item.state != State::Stopped {
                valid = false;
                general = general.push(
                    text("Wait for the source VM to stop.")
                        .size(14)
                        .style(text::danger),
                );
            }
        }
        general = general.push(label("Name")).push(
            text_input("VM name", &f.name)
                .on_input(Msg::Name)
                .padding(8)
                .size(15),
        );
        if let Some(e) = self.name_error() {
            valid = false;
            if !f.name.is_empty() {
                general = general.push(text(e).size(13).style(text::danger));
            }
        }
        if running {
            // The other settings of this section need a stopped VM.
        } else if needs_iso {
            valid &= !f.iso.trim().is_empty();
            general = general.push(label("Installation ISO")).push(
                row![
                    text_input("Path to ISO", &f.iso)
                        .on_input(Msg::Iso)
                        .size(15)
                        .padding(8),
                    action("Browse…", Msg::Pick).style(outline)
                ]
                .spacing(10),
            );
            let image = f
                .image
                .as_ref()
                .map(|image| image.as_ref().map(|d| &d.image));
            match image {
                Some(Err(e)) => {
                    valid = false;
                    general = general.push(text(e).size(13).style(text::danger));
                }
                Some(Ok(Candidate::Custom(label))) if creating => {
                    valid &= f.allow_unverified;
                    let media = f.detected().and_then(|image| image.windows.as_ref());
                    let warning = match media {
                        Some(_) => windows::IMAGE_WARNING,
                        None => bluevm_core::UNVERIFIED_WARNING,
                    };
                    general = general.push(hint(format!("{label}    ·    Not a verified image")));
                    if media.is_some_and(|media| !media.tested) {
                        general =
                            general.push(text(windows::UNTESTED).size(13).style(text::warning));
                    }
                    general = general
                        .push(text(warning).size(13).style(text::warning))
                        .push(
                            checkbox(f.allow_unverified)
                                .label("Use this unverified image")
                                .on_toggle(Msg::AllowUnverified),
                        );
                }
                Some(Ok(_)) if creating => {
                    general = general.push(hint(format!(
                        "{}    ·    SHA-256 checked on creation",
                        f.guest_name()
                    )));
                }
                _ => {
                    general = general.push(hint(if creating {
                        "Choose a supported image, or an ISO of Windows 11 or another Linux.".into()
                    } else {
                        format!(
                            "Required image    {}",
                            f.installer()
                                .and_then(InstallerId::image)
                                .map_or(f.guest_name(), |i| i.filename)
                        )
                    }));
                }
            }
            if f.is_windows() {
                valid &= !f.drivers.trim().is_empty();
                general = general.push(rule::horizontal(1)).push(self.drivers());
            }
            if creating {
                let (firmware, usable) = self.firmware();
                valid &= usable;
                general = general
                    .push(rule::horizontal(1))
                    .push(firmware)
                    .push(rule::horizontal(1))
                    .push(label("Supported installers"))
                    .push(
                        iced::widget::Row::with_children(
                            INSTALLERS
                                .iter()
                                .map(|image| (image.download_url, image.name))
                                .chain([(windows::DOWNLOAD_PAGE, "Windows 11")])
                                .map(|(url, name)| download_link(url, name)),
                        )
                        .spacing(8)
                        .wrap(),
                    );
            }
        } else {
            general = general.push(value(
                "Boot source",
                format!("Installed {}", f.guest_name()),
            ))
        }
        if self.page == Page::Edit && f.firmware == Firmware::Uefi {
            let before = self.selected().map(|item| item.vm.security());
            general = general
                .push(value("Firmware", f.firmware.to_string()))
                .push(self.security());
            for note in f.security.notes(before.unwrap_or_default(), f.is_windows()) {
                general = general.push(text(note).size(13).style(text::warning));
            }
        } else if !creating && !running {
            general = general.push(value(
                "Firmware",
                firmware_label(f.firmware, f.security, f.ide),
            ));
        }
        if !creating && !cloning {
            general = general.push(
                checkbox(f.resume_after_sign_in)
                    .label("Resume after sign-in")
                    .on_toggle(Msg::ResumeAfterSignIn),
            );
            general = general.push(hint(
                "Only if BlueVM suspended the VM because you signed out or Windows restarted. The console stays closed.",
            ));
        }
        let mut fields = row![
            column![
                label("Virtual CPUs"),
                pick_list(
                    (1..=bluevm_core::MAX_CPUS).collect::<Vec<_>>(),
                    Some(f.cpus),
                    Msg::Cpus
                )
                .width(Fill)
                .text_size(15)
                .padding(8),
                hint("1 to 8 vCPUs")
            ]
            .width(122)
            .spacing(7),
            column![
                label("Memory (MiB)"),
                text_input("4096", &f.ram)
                    .on_input(Msg::Ram)
                    .size(15)
                    .padding(8),
                hint("2048 to 16384 MiB")
            ]
            .width(Fill)
            .spacing(7)
        ]
        .spacing(14);
        let sized = !matches!(self.page, Page::Clone(_));
        if sized {
            fields = fields.push(
                column![
                    label("Disk (GiB)"),
                    text_input("32", &f.disk)
                        .on_input(Msg::Disk)
                        .size(15)
                        .padding(8),
                    hint(format!("{} to 1024 GiB", f.min_disk))
                ]
                .width(Fill)
                .spacing(7),
            )
        }
        let mut hardware = column![fields].spacing(9);
        if let Some(w) = bluevm_core::cpu_warning(f.cpus) {
            hardware = hardware.push(text(w).size(14).style(text::warning))
        }
        if let Some(warning) = f.resource_warning() {
            hardware = hardware.push(text(warning).size(13).style(text::warning));
        }
        if let Err(e) = f.resources() {
            valid = false;
            hardware = hardware.push(text(e.to_string()).size(13).style(text::danger))
        }
        if sized {
            if let Err(e) = f.disk_size() {
                valid = false;
                hardware = hardware.push(text(e.to_string()).size(13).style(text::danger))
            }
            hardware = hardware.push(hint(if creating {
                "The sparse disk grows as the guest writes data."
            } else {
                match f.is_windows() {
                    true => "Extend the partition in Windows' Disk Management after the next start. The disk cannot shrink again.",
                    false => "A larger disk is ready to use after the next start. It cannot shrink again.",
                }
            }))
        } else {
            hardware = hardware.push(value("Virtual disk", format!("{} GiB", f.disk)))
        }
        let display = column![
            row![
                column![
                    label("Display adapter"),
                    hint(match f.display {
                        DisplayMode::Gpu =>
                            "Modern virtio-gpu 2D with dynamic window resize and hardware cursor.",
                        DisplayMode::Framebuffer =>
                            "Fixed-resolution software framebuffer for compatibility.",
                    })
                ]
                .spacing(5)
                .width(Fill),
                pick_list(DisplayMode::ALL, Some(f.display), Msg::Display)
                    .width(195)
                    .padding(8)
                    .text_size(15)
            ]
            .align_y(Center)
            .spacing(12),
            row![
                column![
                    label(match f.display {
                        DisplayMode::Gpu => "Initial resolution",
                        DisplayMode::Framebuffer => "Guest resolution",
                    }),
                    hint(match f.display {
                        DisplayMode::Gpu => "Used at boot before resizing the console window.",
                        DisplayMode::Framebuffer =>
                            "Applies on the next start. The console scales to fit its window.",
                    })
                ]
                .spacing(5)
                .width(Fill),
                pick_list(Resolution::ALL, Some(f.resolution), Msg::Resolution)
                    .width(145)
                    .padding(8)
                    .text_size(15)
            ]
            .align_y(Center)
            .spacing(12)
        ]
        .spacing(12);
        let audio = row![
            column![
                label("Audio output"),
                hint("Plays guest audio through the Windows default playback device.")
            ]
            .spacing(5)
            .width(Fill),
            pick_list(AudioMode::ALL, Some(f.audio), Msg::Audio)
                .width(100)
                .padding(8)
                .text_size(15)
        ]
        .align_y(Center)
        .spacing(12);
        let microphone = column![
            checkbox(f.has_microphone())
                .label("Microphone")
                .on_toggle_maybe((f.audio == AudioMode::On).then_some(Msg::Microphone)),
            hint("Lets programs in the guest record from the default microphone of Windows. The console can mute it.")
        ]
        .spacing(5);
        let audio = column![audio, microphone].spacing(12);
        let clipboard = row![
            column![
                label("Clipboard sharing"),
                hint(match f.clipboard {
                    ClipboardMode::Bidirectional if f.is_windows() =>
                        "Shares text and images both ways while the console is open.",
                    ClipboardMode::Bidirectional =>
                        "Shares text and images both ways while the console is open. Ubuntu includes spice-vdagent; Debian needs sudo apt install spice-vdagent.",
                    ClipboardMode::HostToGuest =>
                        "Copies from Windows into the guest while the console is open. Guest copies stay inside the VM.",
                    ClipboardMode::GuestToHost =>
                        "Copies from the guest into Windows while the console is open. Windows copies stay on the host.",
                    ClipboardMode::Off =>
                        "No virtio-serial clipboard device. Copy and paste between Windows and the guest is disabled.",
                })
            ]
            .spacing(5)
            .width(Fill),
            pick_list(ClipboardMode::ALL, Some(f.clipboard), Msg::Clipboard)
                .width(155)
                .padding(8)
                .text_size(15)
        ]
        .align_y(Center)
        .spacing(12);
        let add_forward = || action("Add port forward", Msg::AddForward).style(outline);
        let known = networks(self.items.iter().map(|item| &item.vm));
        let known: Vec<_> = known.into_iter().filter(|n| *n != f.joined).collect();
        let adapter = column![
            row![
                label("Adapter"),
                pick_list(NetworkMode::ALL, Some(f.mode), Msg::Network)
                .width(110)
                .text_size(15)
                .padding(8),
                space().width(Fill),
                (!cloning).then(add_forward)
            ]
            .spacing(12)
            .align_y(Center),
            hint(match f.mode {
                NetworkMode::Nat =>
                    "Shares the host’s IPv4 connection, including reachable LAN services.",
                NetworkMode::Private =>
                    "Reaches only the other VMs of its network. No internet and no LAN. Forwards from this PC work.",
                NetworkMode::Off =>
                    "No network adapter. Saved forwards stay disabled until you select another one.",
            }),
            row![
                label("VM network"),
                text_input("None", &f.joined)
                    .on_input(Msg::Joined)
                    .width(220)
                    .size(15)
                    .padding(8),
                (!known.is_empty()).then(|| {
                    pick_list(known, None::<String>, Msg::Joined)
                        .placeholder("Existing networks")
                        .width(190)
                        .text_size(15)
                        .padding(8)
                })
            ]
            .spacing(12)
            .align_y(Center),
            hint("VMs with the same network name reach each other by name and address. Any new name works.")
        ]
        .spacing(10);
        let mut net = if running {
            let about = match f.mode {
                NetworkMode::Nat | NetworkMode::Private => {
                    "Programs on this PC reach the guest at 127.0.0.1, and other devices only if a port is open for the LAN. Open TCP connections continue without their forward."
                }
                NetworkMode::Off => "This VM has no network adapter, so forwards have no effect.",
            };
            column![
                row![container(hint(about)).width(Fill), add_forward()]
                    .spacing(12)
                    .align_y(Center)
            ]
            .spacing(10)
        } else {
            adapter
        };
        if !f.forwards.is_empty() {
            net = net.push(
                row![
                    container(label("Protocol")).width(90),
                    container(label("Host port")).width(Fill),
                    container(label("Guest port")).width(Fill),
                    container(label("Open for LAN")).width(110),
                    space().width(90)
                ]
                .spacing(10),
            )
        }
        for (i, draft) in f.forwards.iter().enumerate() {
            net = net.push(
                row![
                    pick_list(Protocol::ALL, Some(draft.protocol), move |p| {
                        Msg::ForwardProtocol(i, p)
                    })
                    .width(90)
                    .text_size(15)
                    .padding(8),
                    text_input("2222", &draft.host)
                        .on_input(move |v| Msg::HostPort(i, v))
                        .size(15)
                        .padding(8),
                    text_input("22", &draft.guest)
                        .on_input(move |v| Msg::GuestPort(i, v))
                        .size(15)
                        .padding(8),
                    container(checkbox(draft.lan).on_toggle(move |lan| Msg::ForwardLan(i, lan)))
                        .width(110),
                    action("Remove", Msg::RemoveForward(i))
                        .style(button::text)
                        .width(90)
                ]
                .spacing(10)
                .align_y(Center),
            )
        }
        if f.forwards.iter().any(|draft| draft.lan) {
            net = net.push(hint(bluevm_core::LAN_NOTE));
        }
        if let Err(e) = f.network() {
            valid = false;
            net = net.push(text(format!("{e:#}")).style(text::danger).size(13));
        }
        let add_share = button(text("Add shared folder").font(strong()).size(14))
            .style(outline)
            .padding([8, 15])
            .on_press_maybe((f.shares.len() < MAX_SHARES).then_some(Msg::AddShare));
        let mut shared = column![
            row![
                container(hint(match f.is_windows() {
                    true => windows::SHARES_NOTE,
                    false => "Exposed under /mnt/shared/<name> inside the guest. New folders start read-only.",
                }))
                .width(Fill),
                add_share
            ]
            .spacing(12)
            .align_y(Center)
        ]
        .spacing(10);
        if !f.shares.is_empty() {
            shared = shared.push(
                row![
                    container(label("Name")).width(135),
                    container(label("Host folder")).width(Fill),
                    space().width(90),
                    container(label("Access")).width(118),
                    space().width(76)
                ]
                .spacing(8),
            );
        }
        let mut has_rw = false;
        for (i, share) in f.shares.iter().enumerate() {
            has_rw |= !share.read_only;
            let access = if share.read_only {
                ShareAccess::ReadOnly
            } else {
                ShareAccess::ReadWrite
            };
            shared = shared.push(
                row![
                    text_input("docs", &share.name)
                        .on_input(move |v| Msg::ShareName(i, v))
                        .width(135)
                        .size(14)
                        .padding(8),
                    text_input(r"C:\Users\me\Docs", &share.path)
                        .on_input(move |v| Msg::SharePath(i, v))
                        .width(Fill)
                        .size(14)
                        .padding(8),
                    action("Browse…", Msg::PickShare(i))
                        .style(outline)
                        .width(90),
                    pick_list(ShareAccess::ALL, Some(access), move |a| {
                        Msg::ShareAccess(i, a)
                    })
                    .width(118)
                    .text_size(14)
                    .padding(8),
                    action("Remove", Msg::RemoveShare(i))
                        .style(button::text)
                        .width(76)
                ]
                .spacing(8)
                .align_y(Center),
            );
        }
        if has_rw {
            shared = shared.push(
                text(
                    "Read-write folders allow the guest to modify and delete Windows files directly.",
                )
                .size(13)
                .style(text::warning),
            );
        }
        if let Err(e) = f.shares() {
            valid = false;
            shared = shared.push(text(format!("{e:#}")).style(text::danger).size(13));
        }
        let body = if running {
            column![
                hint("These settings change while the VM runs. Shut it down to change the others."),
                section('\u{e946}', "General", general),
                section('\u{e958}', "DVD drive", self.drive()),
                section('\u{e774}', "Port forwards", net),
                section('\u{e8b7}', "Shared folders", shared),
            ]
        } else {
            column![
                section('\u{e946}', "General", general),
                section('\u{e950}', "Hardware", hardware),
                (!needs_iso && !cloning).then(|| section('\u{e958}', "DVD drive", self.drive())),
                section('\u{e7f4}', "Display", display),
                section('\u{e767}', "Audio", audio),
                section('\u{e77f}', "Clipboard", clipboard),
                section('\u{e774}', "Network", net),
                (!cloning).then(|| section('\u{e8b7}', "Shared folders", shared)),
            ]
        }
        .spacing(12);
        let save = button(
            text(if creating {
                "Create VM"
            } else if cloning {
                "Clone VM"
            } else {
                "Save settings"
            })
            .size(14)
            .font(strong()),
        )
        .padding([9, 18])
        .style(primary)
        .on_press_maybe((valid && !self.pending).then_some(Msg::Submit));
        column![
            heading(if creating {
                "New virtual machine"
            } else if cloning {
                "Clone virtual machine"
            } else {
                "Machine settings"
            }),
            scrollable(container(body).padding(iced::Padding::default().right(16)))
                .width(Fill)
                .height(Fill),
            rule::horizontal(1),
            row![
                hint(format!("{}    ·    x86-64", f.guest_name())),
                space().width(Fill),
                action("Cancel", Msg::Navigate(back)).style(outline),
                save
            ]
            .spacing(10)
            .align_y(Center)
        ]
        .spacing(14)
        .into()
    }
    fn confirm(&self) -> Ui<'_> {
        let name = self.selected().map(|v| v.vm.name.as_str()).unwrap_or("");
        let (title, message, commit) = match self.page {
            Page::Delete => (
                "Delete virtual machine?",
                format!(
                    "This permanently deletes {name}, its virtual disk and {} snapshots. \
                         The source ISO stays on this PC.",
                    self.selected().map_or(0, |v| v.vm.snapshots().len())
                ),
                "Delete permanently",
            ),
            Page::Discard => (
                "Discard saved state?",
                format!(
                    "This discards the saved memory of {name}. {}",
                    bluevm_core::DISCARD_WARNING
                ),
                "Discard saved state",
            ),
            _ => (
                "Force power off?",
                format!(
                    "Forcing {name} off may cause data loss. Shut down from the guest when possible."
                ),
                "Force off",
            ),
        };
        let actions = row![
            action("Cancel", Msg::Navigate(Page::Home)).style(outline),
            action(commit, Msg::Submit).style(button::danger)
        ]
        .spacing(10);
        container(
            column![heading(title), text(message), actions]
                .spacing(20)
                .max_width(505),
        )
        .center(Fill)
        .into()
    }
}
