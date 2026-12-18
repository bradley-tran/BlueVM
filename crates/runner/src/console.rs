mod keys;
use super::*;
use iced::{
    Element, Event, Fill, Subscription, Task, Theme,
    keyboard::{
        self,
        key::{Code, Physical},
    },
    mouse,
    widget::{column, container, image, mouse_area, text},
    window,
};
use std::collections::HashSet;
use windows_sys::Win32::{
    Foundation::POINT,
    System::Threading::GetCurrentThreadId,
    UI::WindowsAndMessaging::{GetCursorPos, PostThreadMessageW, SetCursorPos, WM_NULL},
};

pub fn run(name: String, shared: Arc<Shared>) -> iced::Result {
    iced::daemon(
        move || Console::new(shared.clone()),
        Console::update,
        Console::view,
    )
    .title(move |_: &Console, _| format!("{name}  —  BlueVM"))
    .theme(|_: &Console, _| Theme::Dark)
    .subscription(Console::subscription)
    .run()
}

#[derive(Debug, Clone)]
enum Msg {
    Tick,
    Event(Event),
}
struct Console {
    shared: Arc<Shared>,
    id: Option<window::Id>,
    frame: Option<image::Handle>,
    shown: std::sync::Weak<Vec<u8>>,
    keys: HashSet<u16>,
    buttons: u8,
    anchor: Option<POINT>,
}
impl Console {
    fn new(shared: Arc<Shared>) -> (Self, Task<Msg>) {
        let mut this = Self {
            shared,
            id: None,
            frame: None,
            shown: Default::default(),
            keys: HashSet::new(),
            buttons: 0,
            anchor: None,
        };
        let task = this.open();
        (this, task)
    }
    fn open(&mut self) -> Task<Msg> {
        if let Some(id) = self.id {
            return Task::batch([window::minimize(id, false), window::gain_focus(id)]);
        }
        let (id, task) = window::open(window::Settings {
            size: iced::Size::new(1024., 610.),
            position: window::Position::Centered,
            ..Default::default()
        });
        self.id = Some(id);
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
                Event::Keyboard(_)
                | Event::Mouse(_)
                | Event::Window(window::Event::Closed | window::Event::Unfocused) => {
                    Some(Msg::Event(event))
                }
                _ => None,
            }),
        ])
    }
    fn send(&self, input: Input) {
        let _ = self.shared.tx.send(input);
    }
    fn key(&self, scan: u16, down: bool) {
        if scan > 255 {
            self.send(Input::Key(0xe0))
        }
        self.send(Input::Key(scan as u8 | if down { 0 } else { 128 }));
    }
    fn release(&mut self) {
        for k in std::mem::take(&mut self.keys) {
            self.key(k, false)
        }
        self.buttons = 0;
        self.send(Input::Mouse(0, 0, 0));
        self.anchor = None;
    }
    fn cursor() -> Option<POINT> {
        let mut p = POINT::default();
        // SAFETY: the OS writes into a valid point on this UI thread.
        (unsafe { GetCursorPos(&mut p) } != 0).then_some(p)
    }
    fn update(&mut self, msg: Msg) -> Task<Msg> {
        match msg {
            Msg::Tick => {
                if self.shared.done.load(Ordering::Acquire) {
                    // Iced handles the tick during winit's AboutToWait. With
                    // no window left, nothing wakes the ensuing Win32 wait
                    // to observe the exit request.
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
                let latest = self.shared.frame.lock().unwrap().clone();
                if let Some(f) = latest
                    && !self.shown.ptr_eq(&Arc::downgrade(&f))
                {
                    self.shown = Arc::downgrade(&f);
                    self.frame = Some(image::Handle::from_rgba(
                        WIDTH as u32,
                        bluevm_vmm::HEIGHT as u32,
                        f.as_ref().clone(),
                    ));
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
            }
            Msg::Event(Event::Window(window::Event::Closed)) => {
                self.release();
                self.id = None;
                self.frame = None;
                self.shown = Default::default();
            }
            Msg::Event(Event::Window(window::Event::Unfocused)) => self.release(),
            Msg::Event(Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)))
                if self.anchor.is_none() =>
            {
                self.anchor = Self::cursor();
            }
            Msg::Event(Event::Mouse(event)) if self.anchor.is_some() => {
                let (button, down) = match event {
                    mouse::Event::ButtonPressed(b) => (b, true),
                    mouse::Event::ButtonReleased(b) => (b, false),
                    _ => return Task::none(),
                };
                let mask = match button {
                    mouse::Button::Left => 1,
                    mouse::Button::Right => 2,
                    mouse::Button::Middle => 4,
                    _ => 0,
                };
                if down {
                    self.buttons |= mask
                } else {
                    self.buttons &= !mask
                }
                self.send(Input::Mouse(0, 0, self.buttons));
            }
            Msg::Event(Event::Keyboard(event)) if self.anchor.is_some() => {
                let (code, down) = match event {
                    keyboard::Event::KeyPressed {
                        physical_key: Physical::Code(code),
                        ..
                    } => (code, true),
                    keyboard::Event::KeyReleased {
                        physical_key: Physical::Code(code),
                        ..
                    } => (code, false),
                    _ => return Task::none(),
                };
                if code == Code::ControlRight {
                    self.release()
                } else if let Some(scan) = keys::scan(code) {
                    if down {
                        self.keys.insert(scan);
                    } else {
                        self.keys.remove(&scan);
                    }
                    self.key(scan, down);
                }
            }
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
        let captured = self.anchor.is_some();
        column![
            mouse_area(screen).interaction(if captured {
                mouse::Interaction::Hidden
            } else {
                mouse::Interaction::Pointer
            }),
            container(
                text(if captured {
                    "Input captured    ·    Right Ctrl to release"
                } else {
                    "Click to capture input    ·    Closing this window keeps the VM running"
                })
                .size(14)
            )
            .padding(8)
        ]
        .into()
    }
}
