mod keys;
use super::*;
use iced::{
    Element, Event, Fill, Point, Size, Subscription, Task, Theme,
    keyboard::{
        self,
        key::{Code, Physical},
    },
    mouse,
    widget::{button, column, container, image, mouse_area, row, space, stack, text},
    window,
};
use std::{collections::HashSet, time::Instant};
use windows_sys::Win32::{
    Foundation::POINT,
    System::Threading::GetCurrentThreadId,
    UI::WindowsAndMessaging::{GetCursorPos, PostThreadMessageW, SetCursorPos, WM_NULL},
};

const TOOLBAR: f32 = 44.;
const INITIAL: Size = Size::new(1024., 576. + TOOLBAR);
pub fn run(name: String, shared: Arc<Shared>) -> iced::Result {
    iced::daemon(
        move || Console::new(shared.clone()),
        Console::update,
        Console::view,
    )
    .title(move |_: &Console, _| format!("{name}  —  BlueVM"))
    .theme(|_: &Console, _| Theme::Dark)
    .default_font(iced::Font::with_name("Segoe UI"))
    .subscription(Console::subscription)
    .run()
}

#[derive(Debug, Clone)]
enum Msg {
    Tick,
    Event(Event),
    Size(Size),
    Fullscreen,
    MouseMode,
    ToggleMute,
}

// Iced supplies both the client size and mouse position in logical pixels,
// including after a monitor DPI change. Match ContentFit::Contain exactly.
fn position(mode: Resolution, size: Size, fullscreen: bool, p: Point) -> Option<(u16, u16)> {
    let top = if fullscreen { 0. } else { TOOLBAR };
    let (w, h) = mode.dimensions();
    let scale = (size.width / w as f32).min((size.height - top) / h as f32);
    if scale <= 0. {
        return None;
    }
    let width = w as f32 * scale;
    let height = h as f32 * scale;
    let x = (p.x - (size.width - width) / 2.) / width;
    let y = (p.y - top - (size.height - top - height) / 2.) / height;
    if !(0.0..1.0).contains(&x) || !(0.0..1.0).contains(&y) {
        return None;
    }
    Some(((x * 32768.) as u16, (y * 32768.) as u16))
}

struct Console {
    shared: Arc<Shared>,
    id: Option<window::Id>,
    frame: Option<image::Handle>,
    shown: Option<Bytes>,
    size: Size,
    boot: u64,
    fullscreen: bool,
    reveal: bool,
    edge: Option<Instant>,
    manual: bool,
    seamless: bool,
    focused: bool,
    host_key: bool,
    keys: HashSet<u16>,
    buttons: u8,
    anchor: Option<POINT>,
    pointer: Option<(u16, u16)>,
    last: (u16, u16),
    motion: bool,
    scroll: f32,
}
impl Console {
    fn new(shared: Arc<Shared>) -> (Self, Task<Msg>) {
        let mut this = Self {
            shared,
            id: None,
            frame: None,
            shown: None,
            size: INITIAL,
            boot: 0,
            fullscreen: false,
            reveal: false,
            edge: None,
            manual: false,
            seamless: false,
            focused: false,
            host_key: false,
            keys: HashSet::new(),
            buttons: 0,
            anchor: None,
            pointer: None,
            last: (0, 0),
            motion: false,
            scroll: 0.,
        };
        let task = this.open();
        (this, task)
    }
    fn open(&mut self) -> Task<Msg> {
        if let Some(id) = self.id {
            return Task::batch([window::minimize(id, false), window::gain_focus(id)]);
        }
        let (id, task) = window::open(window::Settings {
            size: INITIAL,
            min_size: Some(Size::new(620., 360.)),
            position: window::Position::Centered,
            ..Default::default()
        });
        self.id = Some(id);
        self.shared.display.visible.store(true, Ordering::Release);
        task.discard()
    }
    fn subscription(&self) -> Subscription<Msg> {
        Subscription::batch([
            iced::time::every(Duration::from_millis(if self.id.is_some() {
                16
            } else {
                150
            }))
            .map(|_| Msg::Tick),
            iced::event::listen_with(|event, _, _| match event {
                Event::Keyboard(_) | Event::Mouse(_) | Event::Window(_) => Some(Msg::Event(event)),
                _ => None,
            }),
        ])
    }
    fn send(&self, input: Input) {
        if self.shared.ready.load(Ordering::Acquire)
            && self.boot == self.shared.boot.load(Ordering::Acquire)
        {
            let _ = self.shared.tx.send(input);
        }
    }
    fn key(&self, scan: u16, down: bool) {
        if scan > 255 {
            self.send(Input::Key(0xe0))
        }
        self.send(Input::Key(scan as u8 | if down { 0 } else { 128 }));
    }
    fn tablet(&mut self, wheel: i16) {
        self.motion = false;
        let (x, y) = self.last;
        self.send(Input::Tablet {
            x,
            y,
            buttons: self.buttons,
            wheel,
        });
    }
    fn release_buttons(&mut self) {
        if self.buttons != 0 {
            self.buttons = 0;
            if self.seamless {
                self.tablet(0)
            } else {
                self.send(Input::Mouse(0, 0, 0))
            }
        }
        self.scroll = 0.;
        self.motion = false;
    }
    fn release(&mut self) {
        for k in std::mem::take(&mut self.keys) {
            self.key(k, false)
        }
        self.release_buttons();
        self.focused = false;
        self.anchor = None;
    }
    fn cursor() -> Option<POINT> {
        let mut p = POINT::default();
        // SAFETY: the OS writes into a valid point on this UI thread.
        (unsafe { GetCursorPos(&mut p) } != 0).then_some(p)
    }
    fn sync_mode(&mut self) {
        let tablet = !self.manual && self.shared.display.tablet_ready.load(Ordering::Acquire);
        if self.seamless != tablet {
            self.release();
            tracing::debug!(seamless = tablet, "console pointer mode changed");
            self.seamless = tablet;
            self.motion = tablet && self.pointer.is_some();
        }
    }
    fn tick(&mut self) -> Task<Msg> {
        if self.shared.done.load(Ordering::Acquire) {
            // Wake winit's Win32 wait when the last window has already closed.
            // SAFETY: post a payload-free message to this UI thread.
            unsafe { PostThreadMessageW(GetCurrentThreadId(), WM_NULL, 0, 0) };
            return iced::exit();
        }
        if self.shared.show.swap(false, Ordering::AcqRel) {
            return self.open();
        }
        if self.id.is_none() {
            return Task::none();
        }
        let boot = self.shared.boot.load(Ordering::Acquire);
        if boot != self.boot || !self.shared.ready.load(Ordering::Acquire) {
            self.release();
            self.host_key = false;
            self.frame = None;
            self.shown = None;
            self.boot = boot;
        }
        self.sync_mode();
        let latest = self.shared.frame.lock().unwrap().clone();
        if let Some(f) = latest
            && self
                .shown
                .as_ref()
                .is_none_or(|prev| prev.as_ptr() != f.as_ptr())
        {
            let (w, h) = self.shared.resolution.dimensions();
            self.frame = Some(image::Handle::from_rgba(w as u32, h as u32, f.clone()));
            self.shown = Some(f);
        }
        if self
            .edge
            .is_some_and(|t| t.elapsed() >= Duration::from_millis(350))
        {
            self.edge = None;
            self.reveal = true;
            self.pointer = None;
            self.release_buttons();
        }
        if self.motion && self.seamless {
            self.tablet(0)
        }
        if let (Some(a), Some(p)) = (self.anchor, Self::cursor())
            && (a.x != p.x || a.y != p.y)
        {
            self.send(Input::Mouse(
                (p.x - a.x).clamp(-255, 255) as i16,
                (p.y - a.y).clamp(-255, 255) as i16,
                self.buttons,
            ));
            // SAFETY: coordinates from GetCursorPos while focused and captured.
            unsafe {
                SetCursorPos(a.x, a.y);
            }
        }
        Task::none()
    }
    fn moved(&mut self, p: Point) {
        if self.anchor.is_some() {
            return;
        }
        if self.fullscreen && p.y <= 2. && self.buttons == 0 && !self.reveal {
            self.edge.get_or_insert_with(Instant::now);
        } else {
            self.edge = None;
        }
        if p.y >= TOOLBAR {
            self.reveal = false
        }
        self.pointer = if self.reveal {
            None
        } else {
            position(self.shared.resolution, self.size, self.fullscreen, p)
        };
        if let Some(xy) = self.pointer {
            self.last = xy;
            self.motion = self.seamless;
        } else {
            self.release_buttons()
        }
    }
    fn click(&mut self, button: mouse::Button, down: bool) {
        let mask = match button {
            mouse::Button::Left => 1,
            mouse::Button::Right => 2,
            mouse::Button::Middle => 4,
            _ => return,
        };
        if self.anchor.is_none() && self.pointer.is_none() {
            if down {
                self.release()
            }
            return;
        }
        self.edge = None;
        if !self.seamless && self.anchor.is_none() {
            if down && mask == 1 {
                self.anchor = Self::cursor();
                self.focused = self.anchor.is_some();
            }
            return;
        }
        if down {
            self.focused = true;
            self.buttons |= mask;
        } else if self.buttons & mask != 0 {
            self.buttons &= !mask;
        } else {
            return;
        }
        if self.seamless {
            self.tablet(0)
        } else {
            self.send(Input::Mouse(0, 0, self.buttons))
        }
    }
    fn shortcut(&mut self, code: Code, down: bool, repeat: bool) -> Task<Msg> {
        if code == Code::ControlRight {
            self.host_key = down;
            if down {
                self.release()
            }
        } else if self.host_key {
            if code == Code::KeyF && down && !repeat {
                return self.update(Msg::Fullscreen);
            }
            if code == Code::KeyM && down && !repeat && self.shared.audio == AudioMode::On {
                return self.update(Msg::ToggleMute);
            }
        } else if self.focused
            && let Some(scan) = keys::scan(code)
        {
            if down {
                self.keys.insert(scan);
                self.key(scan, true);
            } else if self.keys.remove(&scan) {
                self.key(scan, false)
            }
        }
        Task::none()
    }
    fn update(&mut self, msg: Msg) -> Task<Msg> {
        match msg {
            Msg::Tick => return self.tick(),
            Msg::MouseMode => {
                self.release();
                self.manual = !self.manual;
                self.sync_mode();
            }
            Msg::ToggleMute => {
                if self.shared.audio == AudioMode::On {
                    let muted = !self.shared.muted.fetch_xor(true, Ordering::AcqRel);
                    tracing::debug!(muted, "console audio mute toggled");
                }
            }
            Msg::Fullscreen => {
                if let Some(id) = self.id {
                    self.release();
                    self.fullscreen = !self.fullscreen;
                    tracing::debug!(fullscreen = self.fullscreen, "changing console window mode");
                    self.pointer = None;
                    self.edge = None;
                    self.reveal = false;
                    return window::set_mode(
                        id,
                        if self.fullscreen {
                            window::Mode::Fullscreen
                        } else {
                            window::Mode::Windowed
                        },
                    );
                }
            }
            Msg::Event(Event::Window(window::Event::Closed)) => {
                self.release();
                self.host_key = false;
                self.pointer = None;
                self.edge = None;
                self.reveal = false;
                self.fullscreen = false;
                self.id = None;
                self.frame = None;
                self.shown = None;
                self.shared.display.visible.store(false, Ordering::Release);
            }
            Msg::Event(Event::Window(window::Event::Unfocused)) => {
                self.release();
                self.edge = None;
                self.host_key = false;
            }
            Msg::Event(Event::Window(
                window::Event::Opened { size, .. } | window::Event::Resized(size),
            ))
            | Msg::Size(size) => {
                tracing::debug!(?size, "console resized");
                self.size = size;
                self.pointer = None;
                self.release_buttons();
            }
            Msg::Event(Event::Window(window::Event::Rescaled(_))) => {
                if let Some(id) = self.id {
                    return window::size(id).map(Msg::Size);
                }
            }
            Msg::Event(Event::Mouse(e)) => match e {
                mouse::Event::CursorMoved { position } => self.moved(position),
                mouse::Event::CursorLeft => {
                    self.pointer = None;
                    self.edge = None;
                    if self.seamless {
                        self.release_buttons()
                    }
                }
                mouse::Event::ButtonPressed(b) => self.click(b, true),
                mouse::Event::ButtonReleased(b) => self.click(b, false),
                mouse::Event::WheelScrolled { delta }
                    if self.seamless && self.pointer.is_some() =>
                {
                    self.scroll += match delta {
                        mouse::ScrollDelta::Lines { y, .. } => y,
                        mouse::ScrollDelta::Pixels { y, .. } => y / 40.,
                    };
                    let steps = self.scroll.trunc() as i16;
                    self.scroll = self.scroll.fract();
                    if steps != 0 {
                        self.tablet(steps)
                    }
                }
                _ => (),
            },
            Msg::Event(Event::Keyboard(keyboard::Event::KeyPressed {
                physical_key: Physical::Code(c),
                repeat,
                ..
            })) => return self.shortcut(c, true, repeat),
            Msg::Event(Event::Keyboard(keyboard::Event::KeyReleased {
                physical_key: Physical::Code(c),
                ..
            })) => return self.shortcut(c, false, false),
            _ => (),
        }
        Task::none()
    }
    fn view(&self, _: window::Id) -> Element<'_, Msg> {
        let screen: Element<'_, Msg> = match &self.frame {
            Some(f) => image(f.clone())
                .width(Fill)
                .height(Fill)
                .content_fit(iced::ContentFit::Contain)
                .into(),
            None => container(text("Waiting for the guest display…"))
                .center(Fill)
                .into(),
        };
        let hide = self.anchor.is_some() || (self.seamless && self.pointer.is_some());
        let area = mouse_area(
            container(screen)
                .center(Fill)
                .style(|_| container::background(iced::Color::BLACK)),
        )
        .interaction(if hide {
            mouse::Interaction::Hidden
        } else {
            mouse::Interaction::Idle
        });
        let status = if self.focused {
            "Right Ctrl to release"
        } else if self.seamless {
            "Click to focus keyboard"
        } else {
            "Click to capture input"
        };
        let mode = if self.seamless {
            "Seamless"
        } else if self.manual {
            "Captured"
        } else {
            "Auto · PS/2"
        };
        let mut controls = row![
            text(self.shared.resolution.to_string()).size(14),
            button(text(mode).size(14))
                .style(button::secondary)
                .on_press(Msg::MouseMode),
            text(status).size(13),
            space().width(Fill),
        ]
        .spacing(12)
        .align_y(iced::Alignment::Center);
        if self.shared.audio == AudioMode::On {
            let label = if self.shared.muted.load(Ordering::Acquire) {
                "Unmute"
            } else {
                "Mute"
            };
            controls = controls.push(
                button(text(label).size(14))
                    .style(button::secondary)
                    .on_press(Msg::ToggleMute),
            );
        }
        controls = controls.push(
            button(
                text(if self.fullscreen {
                    "Exit fullscreen"
                } else {
                    "Fullscreen   RCtrl + F"
                })
                .size(14),
            )
            .style(button::secondary)
            .on_press(Msg::Fullscreen),
        );
        let toolbar = container(controls)
            .padding([0, 12])
            .center_y(TOOLBAR)
            .width(Fill)
            .style(|theme: &Theme| {
                container::background(theme.extended_palette().background.weak.color)
            });
        if !self.fullscreen {
            column![toolbar, area].into()
        } else if self.reveal {
            stack![area, toolbar].into()
        } else {
            area.into()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn console() -> (Console, mpsc::Receiver<Input>) {
        console_with_audio(AudioMode::On)
    }
    fn console_with_audio(audio: AudioMode) -> (Console, mpsc::Receiver<Input>) {
        let (tx, rx) = mpsc::channel();
        let state = Arc::new(Shared {
            resolution: Resolution::HdPlus,
            audio,
            muted: Arc::new(AtomicBool::new(false)),
            display: DisplayState::default(),
            boot: 0.into(),
            frame: Mutex::new(None),
            show: false.into(),
            ready: true.into(),
            done: false.into(),
            restart: false.into(),
            tx,
        });
        let (mut ui, _) = Console::new(state);
        ui.shared
            .display
            .tablet_ready
            .store(true, Ordering::Release);
        ui.sync_mode();
        (ui, rx)
    }
    #[test]
    fn toolbar_buttons_work_windowed_and_fullscreen() {
        fn click(ui: &mut Console, label: &str) {
            let mut simulator = iced_test::Simulator::with_size(
                iced::Settings {
                    default_font: iced::Font::with_name("Segoe UI"),
                    ..Default::default()
                },
                ui.size,
                ui.view(ui.id.unwrap()),
            );
            simulator.click(label).unwrap();
            let actions = simulator.into_messages().collect::<Vec<_>>();
            assert_eq!(actions.len(), 1);
            drop(ui.update(actions.into_iter().next().unwrap()));
        }
        let (mut ui, _) = console();
        ui.size = Size::new(620., 360.);
        click(&mut ui, "Seamless");
        assert!(ui.manual && !ui.seamless);
        click(&mut ui, "Captured");
        assert!(!ui.manual && ui.seamless);
        click(&mut ui, "Mute");
        assert!(ui.shared.muted.load(Ordering::Acquire));
        click(&mut ui, "Unmute");
        assert!(!ui.shared.muted.load(Ordering::Acquire));
        click(&mut ui, "Fullscreen   RCtrl + F");
        assert!(ui.fullscreen);
        ui.size = Size::new(1536., 864.);
        ui.moved(Point::new(10., 0.));
        ui.edge = Some(Instant::now() - Duration::from_secs(1));
        drop(ui.tick());
        click(&mut ui, "Mute");
        assert!(ui.shared.muted.load(Ordering::Acquire));
        click(&mut ui, "Exit fullscreen");
        assert!(!ui.fullscreen);
    }
    #[test]
    fn mute_shortcut_persists_and_hidden_when_audio_off() {
        let (mut ui, _) = console();
        drop(ui.shortcut(Code::ControlRight, true, false));
        drop(ui.shortcut(Code::KeyM, true, false));
        assert!(ui.shared.muted.load(Ordering::Acquire));
        drop(ui.shortcut(Code::KeyM, true, true));
        assert!(ui.shared.muted.load(Ordering::Acquire));
        drop(ui.shortcut(Code::ControlRight, false, false));
        drop(ui.update(Msg::Event(Event::Window(window::Event::Closed))));
        assert!(ui.shared.muted.load(Ordering::Acquire));
        drop(ui.open());
        assert!(ui.shared.muted.load(Ordering::Acquire));

        let (mut offline, _) = console_with_audio(AudioMode::Off);
        drop(offline.shortcut(Code::ControlRight, true, false));
        drop(offline.shortcut(Code::KeyM, true, false));
        assert!(!offline.shared.muted.load(Ordering::Acquire));
        let mut simulator = iced_test::Simulator::with_size(
            iced::Settings {
                default_font: iced::Font::with_name("Segoe UI"),
                ..Default::default()
            },
            offline.size,
            offline.view(offline.id.unwrap()),
        );
        assert!(simulator.find("Mute").is_err());
        assert!(simulator.find("Unmute").is_err());
    }

    #[test]
    fn mapping_respects_toolbar_dpi_and_black_bars() {
        for mode in Resolution::ALL {
            for factor in [1., 1.25, 1.5, 2.] {
                let size = Size::new(1600. / factor, 1000. / factor);
                assert_eq!(
                    position(mode, size, true, Point::new(800. / factor, 500. / factor)),
                    Some((16384, 16384))
                );
                assert_eq!(position(mode, size, true, Point::new(10., 10.)), None);
            }
            assert_eq!(
                position(mode, INITIAL, false, Point::new(0., TOOLBAR)),
                Some((0, 0))
            );
            assert_eq!(
                position(mode, INITIAL, false, Point::new(14., TOOLBAR - 1.)),
                None
            );
            assert_eq!(
                position(mode, INITIAL, false, Point::new(1024., 200.)),
                None
            );
            assert_eq!(
                position(mode, Size::new(1600., 720.), true, Point::new(5., 200.)),
                None
            );
            assert_eq!(
                position(mode, Size::new(1600., 720.), true, Point::new(160., 0.)),
                Some((0, 0))
            );
        }
    }
    #[test]
    fn seamless_click_keyboard_and_release() {
        let (mut ui, rx) = console();
        ui.moved(Point::new(512., 288. + TOOLBAR));
        drop(ui.shortcut(Code::KeyA, true, false));
        assert!(rx.try_recv().is_err());
        ui.click(mouse::Button::Left, true);
        assert!(matches!(
            rx.try_recv(),
            Ok(Input::Tablet {
                x: 16384,
                y: 16384,
                buttons: 1,
                wheel: 0
            })
        ));
        drop(ui.shortcut(Code::KeyA, true, false));
        drop(ui.update(Msg::Event(Event::Window(window::Event::Unfocused))));
        assert!(matches!(rx.try_recv(), Ok(Input::Key(30))));
        assert!(matches!(rx.try_recv(), Ok(Input::Key(158))));
        assert!(matches!(
            rx.try_recv(),
            Ok(Input::Tablet { buttons: 0, .. })
        ));
        assert!(!ui.focused);
        ui.moved(Point::new(0., 1.));
        ui.click(mouse::Button::Left, true);
        assert!(!ui.focused);
        assert!(rx.try_recv().is_err());
    }
    #[test]
    fn scroll_mode_toggle_reboot_and_fullscreen() {
        let (mut ui, rx) = console();
        ui.moved(Point::new(50., 100.));
        for _ in 0..2 {
            drop(
                ui.update(Msg::Event(Event::Mouse(mouse::Event::WheelScrolled {
                    delta: mouse::ScrollDelta::Pixels { x: 0., y: 20. },
                }))),
            );
        }
        assert!(matches!(rx.try_recv(), Ok(Input::Tablet { wheel: 1, .. })));
        ui.click(mouse::Button::Right, true);
        drop(ui.update(Msg::MouseMode));
        assert!(!ui.seamless && !ui.focused);
        assert!(matches!(
            rx.try_recv(),
            Ok(Input::Tablet { buttons: 2, .. })
        ));
        assert!(matches!(
            rx.try_recv(),
            Ok(Input::Tablet { buttons: 0, .. })
        ));
        drop(ui.update(Msg::MouseMode));
        assert!(ui.seamless);
        ui.click(mouse::Button::Left, true);
        drop(ui.shortcut(Code::ControlRight, true, false));
        assert!(!ui.focused && ui.buttons == 0);
        drop(ui.shortcut(Code::KeyF, true, false));
        drop(ui.shortcut(Code::KeyF, true, true));
        assert!(ui.fullscreen);
        drop(ui.shortcut(Code::ControlRight, false, false));
        ui.moved(Point::new(100., 0.));
        ui.edge = Some(Instant::now() - Duration::from_secs(1));
        drop(ui.tick());
        assert!(ui.reveal);
        ui.moved(Point::new(100., 100.));
        assert!(!ui.reveal);
        ui.click(mouse::Button::Left, true);
        ui.shared.boot.store(1, Ordering::Release);
        drop(ui.tick());
        assert!(!ui.focused && ui.buttons == 0);
        drop(ui.update(Msg::Event(Event::Window(window::Event::Closed))));
        assert!(!ui.shared.display.visible.load(Ordering::Acquire));
        drop(ui.open());
        assert!(ui.shared.display.visible.load(Ordering::Acquire));
        assert!(!ui.fullscreen);
    }
}
