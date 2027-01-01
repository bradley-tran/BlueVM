mod keys;
mod picture;
use super::*;
use iced::{
    Element, Event, Fill, Length, Point, Rectangle, Size, Subscription, Task, Theme,
    advanced::{
        Layout, Widget,
        image::{Image, Renderer as ImageRenderer},
        layout, renderer,
        widget::Tree,
    },
    futures::{SinkExt, Stream},
    keyboard::{
        self,
        key::{Code, Physical},
    },
    mouse,
    widget::{button, column, container, image, mouse_area, row, shader, space, stack, text},
    window,
};
use picture::Picture;
use std::{
    collections::HashSet,
    hash::{Hash, Hasher},
    time::Instant,
};
use windows_sys::Win32::{
    Foundation::POINT,
    System::{
        DataExchange::{CloseClipboard, GetClipboardData, OpenClipboard},
        Memory::{GlobalLock, GlobalSize, GlobalUnlock},
        Ole::CF_UNICODETEXT,
        Threading::GetCurrentThreadId,
    },
    UI::{
        HiDpi::{
            DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForSystem,
            SetThreadDpiAwarenessContext,
        },
        WindowsAndMessaging::{
            GetCursorPos, GetSystemMetrics, PostThreadMessageW, SM_CXFULLSCREEN, SM_CYFULLSCREEN,
            SetCursorPos, WM_NULL,
        },
    },
};

const TOOLBAR: f32 = 44.;
const MIN_WINDOW: Size = Size::new(840., 380.);
const FRAMEBUFFER_WINDOW: Size = Size::new(1024., 576. + TOOLBAR);
const RESIZE_DEBOUNCE: Duration = Duration::from_millis(250);
const BSD_SETUP_CMD: &str = "fetch -qo - http://10.0.2.1/bsd | sudo sh\n";
const MAX_PASTE_CHARS: usize = 4096;
const TYPE_KEY_DELAY: Duration = Duration::from_millis(6);
pub fn run(shared: Arc<Shared>) -> iced::Result {
    iced::daemon(
        move || Console::new(shared.clone()),
        Console::update,
        Console::view,
    )
    .title(|console: &Console, _| format!("{}  —  BlueVM", console.shared.name()))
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
    AutoResize,
    ToggleClipboard,
    PasteText,
    ToggleBsdSetup,
    TypeBsdSetup,
    ToggleMute,
    ToggleMicrophone,
    /// All files of a drop have arrived.
    Dropped,
    CloseCopyNote,
    /// Whether the mouse is on the note about copied files.
    OnNote(bool),
}

/// The guest's pointer, on top of its picture.
struct Pointer {
    handle: image::Handle,
    position: (i32, i32),
    size: (u32, u32),
    frame_size: (u32, u32),
    scale_factor: f32,
}

impl Widget<Msg, Theme, iced::Renderer> for Pointer {
    fn size(&self) -> Size<Length> {
        Size::new(Fill, Fill)
    }

    fn layout(
        &mut self,
        _tree: &mut Tree,
        _renderer: &iced::Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        layout::Node::new(limits.max())
    }

    fn draw(
        &self,
        _tree: &Tree,
        renderer: &mut iced::Renderer,
        _theme: &Theme,
        _style: &renderer::Style,
        layout: Layout<'_>,
        _cursor: mouse::Cursor,
        _viewport: &Rectangle,
    ) {
        let bounds = layout.bounds();
        let shown = fit(self.frame_size, bounds.size(), self.scale_factor);
        let scale = shown.width / self.frame_size.0 as f32;
        if scale <= 0. {
            return;
        }
        let picture = shown + iced::Vector::new(bounds.x, bounds.y);
        let pointer = Rectangle {
            x: picture.x + self.position.0 as f32 * scale,
            y: picture.y + self.position.1 as f32 * scale,
            width: self.size.0 as f32 * scale,
            height: self.size.1 as f32 * scale,
        };
        renderer.draw_image(Image::new(self.handle.clone()), pointer, picture);
    }
}

/// Everything the console shows or acts on besides the picture and pointer.
#[derive(PartialEq)]
struct Flags(
    [bool; 6],
    u64,
    Option<String>,
    NoPicture,
    Option<CopyNote>,
    Option<MicrophoneState>,
);
impl Flags {
    fn read(shared: &Shared) -> Self {
        let display = &shared.display;
        Self(
            [
                &shared.done,
                &shared.show,
                &shared.ready,
                &shared.suspending,
                &display.tablet_ready,
                &display.gpu_ready,
            ]
            .map(|flag| flag.load(Ordering::Acquire)),
            shared.boot.load(Ordering::Acquire),
            shared.saving(),
            display.no_picture.lock().unwrap().clone(),
            shared.copy_note(),
            shared.microphone.as_ref().map(|m| m.state()),
        )
    }
}

/// What the button for the microphone says.
fn microphone_label(microphone: &Microphone) -> &'static str {
    match microphone.state() {
        _ if microphone.muted.load(Ordering::Acquire) => "Mic muted",
        MicrophoneState::Idle => "Mic",
        MicrophoneState::Recording => "Mic in use",
        MicrophoneState::Missing => "No mic",
        MicrophoneState::Blocked => "Mic blocked",
        MicrophoneState::Failed => "Mic failed",
    }
}

/// Lets iced recognize the subscription of this VM.
struct Watched(Arc<Shared>);
impl Hash for Watched {
    fn hash<H: Hasher>(&self, state: &mut H) {
        Arc::as_ptr(&self.0).hash(state);
    }
}

/// A message whenever the VM has something new for the console. iced draws the
/// window again after every message, so there are none without a reason.
fn watch(watched: &Watched) -> impl Stream<Item = Msg> + use<> {
    let shared = watched.0.clone();
    iced::stream::channel(1, async move |mut console| {
        let mut flags = None;
        let mut look = tokio::time::interval(Duration::from_millis(50));
        look.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            let news = tokio::select! {
                () = shared.news.notified() => !shared.told.swap(true, Ordering::AcqRel),
                _ = look.tick() => {
                    let now = Some(Flags::read(&shared));
                    let changed = flags != now;
                    flags = now;
                    // Without a window, iced can need more than one to exit.
                    changed || shared.done.load(Ordering::Acquire)
                }
            };
            if news && console.send(Msg::Tick).await.is_err() {
                return;
            }
        }
    })
}

/// DPI of the primary monitor, where the console opens.
pub fn system_dpi() -> u32 {
    // SAFETY: changes only how this thread sees monitors, and only in this call.
    unsafe {
        let before = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let dpi = GetDpiForSystem();
        SetThreadDpiAwarenessContext(before);
        dpi
    }
}

fn primary_client_size() -> (Size, f32) {
    // Iced centers the new window on the primary monitor in logical pixels.
    // SAFETY: These Win32 queries take no pointers or handles.
    unsafe {
        let scale = GetDpiForSystem() as f32 / 96.;
        let size = Size::new(
            GetSystemMetrics(SM_CXFULLSCREEN) as f32,
            GetSystemMetrics(SM_CYFULLSCREEN) as f32,
        );
        (size / scale, scale)
    }
}

// The frame is in physical pixels. Iced sizes the client and toolbar in logical pixels.
fn gpu_window_size(frame: (u32, u32), available: Size, scale_factor: f32) -> Size {
    let content = iced::ContentFit::ScaleDown.fit(
        Size::from(frame) / scale_factor,
        Size::new(available.width, available.height - TOOLBAR),
    );
    Size::new(content.width, content.height + TOOLBAR)
}

fn dpi(scale_factor: f32) -> u32 {
    (scale_factor * 96.).round() as u32
}

/// The size of the guest is a multiple of these. GNOME only offers the scales
/// that divide the size of its screen, and falls back to another one otherwise.
fn size_steps(desktop: Option<Desktop>, dpi: u32) -> (u32, u32) {
    // The scale is `dpi / 96`, which GNOME needs in quarters or thirds.
    let quotient = (1..=4).find(|q| (dpi * q).is_multiple_of(96));
    match quotient {
        Some(q) if desktop == Some(Desktop::Gnome) => {
            let divisor = dpi * q / 96;
            let step = |least: u32| (least..).step_by(least as usize).find(|n| n % divisor == 0);
            (step(8).unwrap(), step(2).unwrap())
        }
        _ => (8, 2),
    }
}

fn target_resolution(
    size: Size,
    fullscreen: bool,
    scale_factor: f32,
    desktop: Option<Desktop>,
) -> Option<(u32, u32)> {
    let top = if fullscreen { 0. } else { TOOLBAR };
    let content_h = size.height - top;
    if size.width <= 0. || content_h <= 0. {
        return None;
    }
    // Only a window can hide the narrow borders that larger steps leave.
    let desktop = desktop.filter(|_| !fullscreen);
    let (step_w, step_h) = size_steps(desktop, dpi(scale_factor));
    let fit = |logical: f32, min: u32, max: u32, step: u32| {
        let pixels = ((logical * scale_factor).round() as u32).clamp(min, max);
        (pixels / step * step).max(min.next_multiple_of(step))
    };
    Some((
        fit(size.width, 640, 3840, step_w),
        fit(content_h, 480, 2160, step_h),
    ))
}

/// Where a picture goes in an area of this size, in logical pixels. It is as
/// large as possible, but one that almost fills the area keeps its own size on
/// whole pixels of the monitor. Stretching it by a few pixels would only blur it.
fn fit(frame: (u32, u32), area: Size, scale_factor: f32) -> Rectangle {
    let (w, h) = (frame.0 as f32, frame.1 as f32);
    let mut scale = (area.width / w).min(area.height / h);
    if (0.9999..1.05).contains(&(scale * scale_factor)) {
        scale = 1. / scale_factor;
    }
    let (width, height) = (w * scale, h * scale);
    let center =
        |outer: f32, inner: f32| ((outer - inner) / 2. * scale_factor).round() / scale_factor;
    Rectangle {
        x: center(area.width, width),
        y: center(area.height, height),
        width,
        height,
    }
}

// Iced supplies both the client size and mouse position in logical pixels,
// including after a monitor DPI change. Match the picture exactly.
fn position(
    frame_size: (u32, u32),
    size: Size,
    fullscreen: bool,
    scale_factor: f32,
    p: Point,
) -> Option<(u16, u16)> {
    let top = if fullscreen { 0. } else { TOOLBAR };
    if frame_size.0 == 0 || frame_size.1 == 0 || size.width <= 0. || size.height <= top {
        return None;
    }
    let area = Size::new(size.width, size.height - top);
    let shown = fit(frame_size, area, scale_factor);
    let x = (p.x - shown.x) / shown.width;
    let y = (p.y - top - shown.y) / shown.height;
    if !(0.0..1.0).contains(&x) || !(0.0..1.0).contains(&y) {
        return None;
    }
    let units = |part: f32| (part * 32768.).round().min(32767.) as u16;
    Some((units(x), units(y)))
}

fn card(theme: &Theme) -> container::Style {
    container::Style {
        background: Some(theme.extended_palette().background.weak.color.into()),
        border: iced::border::rounded(8),
        ..Default::default()
    }
}

struct Console {
    shared: Arc<Shared>,
    id: Option<window::Id>,
    frame: Option<Frame>,
    frame_size: (u32, u32),
    cursor_handle: Option<image::Handle>,
    cursor_gen: u64,
    cursor_visible: bool,
    cursor_pos: (i32, i32),
    cursor_size: (u32, u32),
    auto_resize: bool,
    /// Width, height and DPI.
    last_requested: (u32, u32, u32),
    pending_resize: Option<(u32, u32, Instant)>,
    size: Size,
    scale_factor: f32,
    boot: u64,
    /// Whether there is a notice in place of the picture.
    notified: bool,
    fullscreen: bool,
    reveal: bool,
    edge: Option<Instant>,
    manual: bool,
    seamless: bool,
    /// Whether Windows sends the keyboard to this window.
    active: bool,
    /// Whether the guest gets the keyboard.
    focused: bool,
    host_key: bool,
    keys: HashSet<u16>,
    buttons: u8,
    anchor: Option<POINT>,
    pointer: Option<(u16, u16)>,
    last: (u16, u16),
    scroll: f32,
    /// Files are held over the window.
    hovered: bool,
    dropped: Vec<std::path::PathBuf>,
    on_note: bool,
    bsd_setup: bool,
}
impl Console {
    fn new(shared: Arc<Shared>) -> (Self, Task<Msg>) {
        let (rw, rh) = shared.resolution.dimensions();
        let initial_dims = (rw as u32, rh as u32);
        let auto_resize = shared.display_mode == DisplayMode::Gpu;
        let mut this = Self {
            shared,
            id: None,
            frame: None,
            frame_size: initial_dims,
            cursor_handle: None,
            cursor_gen: 0,
            cursor_visible: false,
            cursor_pos: (0, 0),
            cursor_size: (0, 0),
            auto_resize,
            last_requested: (0, 0, 0),
            pending_resize: None,
            size: Size::ZERO,
            scale_factor: 1.,
            boot: 0,
            notified: false,
            fullscreen: false,
            reveal: false,
            edge: None,
            manual: false,
            seamless: false,
            active: false,
            focused: false,
            host_key: false,
            keys: HashSet::new(),
            buttons: 0,
            anchor: None,
            pointer: None,
            last: (0, 0),
            scroll: 0.,
            hovered: false,
            dropped: Vec::new(),
            on_note: false,
            bsd_setup: false,
        };
        let task = this.open();
        (this, task)
    }
    /// Current resolution of the guest's `virtio-gpu`, or the VM's configured
    /// resolution while firmware or a boot console still owns the screen.
    fn gpu_resolution(&self) -> (u32, u32) {
        let (w, h) = self.shared.resolution.dimensions();
        let configured = (w as u32, h as u32);
        if !self.shared.display.gpu_ready.load(Ordering::Acquire) {
            return configured;
        }
        self.shared
            .frame
            .lock()
            .unwrap()
            .as_ref()
            .map_or(configured, |f| (f.width, f.height))
    }
    fn open(&mut self) -> Task<Msg> {
        if let Some(id) = self.id {
            return Task::batch([window::minimize(id, false), window::gain_focus(id)]);
        }
        self.size = match self.shared.display_mode {
            DisplayMode::Gpu => {
                let (available, scale_factor) = primary_client_size();
                self.set_scale(scale_factor);
                // The guest may have changed modes while the console was closed, or resumed.
                gpu_window_size(self.gpu_resolution(), available, scale_factor)
            }
            DisplayMode::Framebuffer => FRAMEBUFFER_WINDOW,
        };
        let (id, task) = window::open(window::Settings {
            size: self.size,
            min_size: Some(MIN_WINDOW.min(self.size)),
            position: window::Position::Centered,
            ..Default::default()
        });
        self.id = Some(id);
        self.shared.display.visible.store(true, Ordering::Release);
        task.discard()
    }
    fn set_scale(&mut self, scale_factor: f32) {
        self.scale_factor = scale_factor;
        // For the next boot of the guest.
        let dpi = dpi(scale_factor);
        self.shared.display.dpi.store(dpi, Ordering::Release);
    }
    fn schedule_resize(&mut self, since: Instant) {
        self.pending_resize = if self.auto_resize {
            target_resolution(
                self.size,
                self.fullscreen,
                self.scale_factor,
                self.shared.desktop,
            )
            .map(|(w, h)| (w, h, since))
        } else {
            None
        };
    }
    /// Whether something happens later without a message from the VM or iced.
    fn waits(&self) -> bool {
        self.anchor.is_some()
            || self.edge.is_some()
            || (self.pending_resize.is_some() && self.can_resize())
    }
    fn subscription(&self) -> Subscription<Msg> {
        Subscription::batch([
            Subscription::run_with(Watched(self.shared.clone()), watch),
            if self.waits() {
                iced::time::every(Duration::from_millis(16)).map(|_| Msg::Tick)
            } else {
                Subscription::none()
            },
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
    fn type_text(&mut self, text: &str) {
        for k in std::mem::take(&mut self.keys) {
            self.key(k, false);
        }
        let keys: Vec<(u16, bool)> = text
            .chars()
            .filter_map(keys::ascii_key)
            .take(MAX_PASTE_CHARS)
            .collect();
        if keys.is_empty()
            || self
                .shared
                .typing
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
        {
            return;
        }
        let tx = self.shared.tx.clone();
        let typing = self.shared.typing.clone();
        let _ = std::thread::Builder::new()
            .name("bluevm-type".into())
            .spawn(move || {
                struct Guard(Arc<AtomicBool>);
                impl Drop for Guard {
                    fn drop(&mut self) {
                        self.0.store(false, Ordering::Release);
                    }
                }
                let _guard = Guard(typing);
                const SHIFT: u8 = 42;
                for (scan, shift) in keys {
                    if shift {
                        let _ = tx.send(Input::Key(SHIFT));
                        std::thread::sleep(TYPE_KEY_DELAY);
                    }
                    let _ = tx.send(Input::Key(scan as u8));
                    std::thread::sleep(TYPE_KEY_DELAY);
                    let _ = tx.send(Input::Key(scan as u8 | 128));
                    std::thread::sleep(TYPE_KEY_DELAY);
                    if shift {
                        let _ = tx.send(Input::Key(SHIFT | 128));
                        std::thread::sleep(TYPE_KEY_DELAY);
                    }
                }
            });
    }
    fn tablet(&mut self, wheel: i16) {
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
                self.send(Input::Mouse(0, 0, 0, 0))
            }
        }
        self.scroll = 0.;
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
            if tablet && self.pointer.is_some() {
                self.tablet(0);
            }
        }
    }
    /// Boot menus wait only a few seconds, and nothing but the console can show
    /// some questions. Both get the keyboard without a click, until the guest
    /// has a driver for the tablet.
    fn focus_early(&mut self) {
        let early = self.shared.firmware || self.notified;
        if self.active && early && !self.seamless && !self.manual {
            self.focused = true;
        }
    }
    fn can_resize(&self) -> bool {
        self.auto_resize
            && self.shared.ready.load(Ordering::Acquire)
            && self.shared.display.gpu_ready.load(Ordering::Acquire)
    }
    fn tick(&mut self) -> Task<Msg> {
        // Before looking, so that nothing new stays unnoticed.
        self.shared.told.store(false, Ordering::Release);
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
        let ready = self.shared.ready.load(Ordering::Acquire);
        let started = boot != self.boot;
        // The note can go away under the mouse.
        self.on_note &= self.shared.copy_note().is_some();
        // A VM that is being suspended keeps its last picture.
        if started || !(ready || self.shared.suspending.load(Ordering::Acquire)) {
            // A resumed guest keeps the size that it had.
            let size = self.gpu_resolution();
            self.release();
            self.host_key = false;
            self.frame = None;
            self.frame_size = size;
            let dpi = self.shared.display.dpi.load(Ordering::Acquire);
            self.last_requested = (size.0, size.1, dpi);
            self.pending_resize = None;
            self.cursor_handle = None;
            self.cursor_gen = 0;
            self.cursor_visible = false;
            self.cursor_pos = (0, 0);
            self.cursor_size = (0, 0);
            self.boot = boot;
        }
        self.sync_mode();
        let notified = self.notice().is_some();
        let asked = notified && !self.notified;
        self.notified = notified;
        if started || asked {
            self.focus_early();
        }
        let latest = self.shared.frame.lock().unwrap().clone();
        if let Some(f) = latest {
            self.frame_size = (f.width, f.height);
            self.frame = Some(f);
        }
        {
            let cur = self.shared.cursor.lock().unwrap();
            self.cursor_visible = cur.visible;
            self.cursor_pos = (cur.x, cur.y);
            if cur.generation != self.cursor_gen
                && let Some(pixels) = &cur.pixels
                && cur.width > 0
                && cur.height > 0
            {
                self.cursor_gen = cur.generation;
                self.cursor_size = (cur.width, cur.height);
                self.cursor_handle = Some(image::Handle::from_rgba(
                    cur.width,
                    cur.height,
                    pixels.clone(),
                ));
            }
        }
        if self.can_resize()
            && let Some((w, h, since)) = self.pending_resize
            && since.elapsed() >= RESIZE_DEBOUNCE
        {
            self.pending_resize = None;
            let dpi = dpi(self.scale_factor);
            if (w, h, dpi) != self.last_requested {
                self.last_requested = (w, h, dpi);
                self.send(Input::Resize {
                    width: w,
                    height: h,
                    dpi,
                });
            }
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
        if let (Some(a), Some(p)) = (self.anchor, Self::cursor())
            && (a.x != p.x || a.y != p.y)
        {
            self.send(Input::Mouse(
                (p.x - a.x).clamp(-255, 255) as i16,
                (p.y - a.y).clamp(-255, 255) as i16,
                self.buttons,
                0,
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
        self.pointer = if self.reveal || self.on_note {
            None
        } else {
            position(
                self.frame_size,
                self.size,
                self.fullscreen,
                self.scale_factor,
                p,
            )
        };
        if let Some(xy) = self.pointer {
            self.last = xy;
            if self.seamless {
                self.tablet(0);
            }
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
            self.send(Input::Mouse(0, 0, self.buttons, 0))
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
            if code == Code::KeyB && down && !repeat && self.shared.clipboard.is_enabled() {
                return self.update(Msg::ToggleClipboard);
            }
            if code == Code::KeyV && down && !repeat {
                return self.update(Msg::PasteText);
            }
            if code == Code::KeyM && down && !repeat && self.shared.audio == AudioMode::On {
                return self.update(Msg::ToggleMute);
            }
            if code == Code::KeyN && down && !repeat {
                return self.update(Msg::ToggleMicrophone);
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
            Msg::AutoResize => {
                if self.shared.display_mode == DisplayMode::Gpu {
                    self.auto_resize = !self.auto_resize;
                    self.schedule_resize(Instant::now() - RESIZE_DEBOUNCE);
                    tracing::debug!(
                        auto_resize = self.auto_resize,
                        "console auto-resize toggled"
                    );
                }
            }
            Msg::ToggleClipboard => {
                if self.shared.clipboard.is_enabled() {
                    let paused = !self
                        .shared
                        .clipboard_paused
                        .fetch_xor(true, Ordering::AcqRel);
                    tracing::debug!(paused, "console clipboard pause toggled");
                }
            }
            Msg::PasteText => {
                if let Some(text) = read_host_clipboard_text() {
                    self.type_text(&text);
                }
            }
            Msg::ToggleBsdSetup => {
                self.bsd_setup = !self.bsd_setup;
                self.on_note = false;
            }
            Msg::TypeBsdSetup => {
                self.bsd_setup = false;
                self.on_note = false;
                self.focused = true;
                self.type_text(BSD_SETUP_CMD);
            }
            Msg::ToggleMute => {
                if self.shared.audio == AudioMode::On {
                    let muted = !self.shared.muted.fetch_xor(true, Ordering::AcqRel);
                    tracing::debug!(muted, "console audio mute toggled");
                }
            }
            Msg::ToggleMicrophone => {
                if let Some(microphone) = &self.shared.microphone {
                    let muted = !microphone.muted.fetch_xor(true, Ordering::AcqRel);
                    tracing::debug!(muted, "console microphone mute toggled");
                }
            }
            Msg::Dropped => {
                let files = std::mem::take(&mut self.dropped);
                if !files.is_empty() {
                    self.shared.drop_files(files);
                }
            }
            Msg::CloseCopyNote => {
                self.shared.close_copy_note();
                self.on_note = false;
            }
            Msg::OnNote(on) => {
                self.on_note = on;
                if on && self.anchor.is_none() {
                    self.pointer = None;
                    self.release_buttons();
                }
            }
            Msg::Event(Event::Window(window::Event::FileHovered(_))) => self.hovered = true,
            Msg::Event(Event::Window(window::Event::FilesHoveredLeft)) => self.hovered = false,
            Msg::Event(Event::Window(window::Event::FileDropped(path))) => {
                self.hovered = false;
                self.dropped.push(path);
                // There is one event for each file.
                return Task::done(Msg::Dropped);
            }
            Msg::Fullscreen => {
                if let Some(id) = self.id {
                    self.release();
                    self.fullscreen = !self.fullscreen;
                    tracing::debug!(fullscreen = self.fullscreen, "changing console window mode");
                    self.pointer = None;
                    self.edge = None;
                    self.reveal = false;
                    self.schedule_resize(Instant::now());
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
                self.active = false;
                self.host_key = false;
                self.pointer = None;
                self.edge = None;
                self.reveal = false;
                self.pending_resize = None;
                self.fullscreen = false;
                self.id = None;
                self.frame = None;
                self.hovered = false;
                self.on_note = false;
                self.shared.display.visible.store(false, Ordering::Release);
            }
            Msg::Event(Event::Window(window::Event::Focused)) => {
                self.active = true;
                self.focus_early();
            }
            Msg::Event(Event::Window(window::Event::Unfocused)) => {
                self.release();
                self.active = false;
                self.edge = None;
                self.host_key = false;
            }
            Msg::Event(Event::Window(window::Event::Opened { size, .. })) => {
                tracing::debug!(?size, "console opened");
                self.size = size;
                self.pointer = None;
                self.release_buttons();
            }
            Msg::Event(Event::Window(window::Event::Resized(size))) | Msg::Size(size) => {
                // Windows can echo the opening size several times. Only an actual
                // change should replace the guest's configured initial resolution.
                if size == self.size || size.width <= 0. || size.height <= 0. {
                    return Task::none();
                }
                tracing::debug!(?size, "console resized");
                self.size = size;
                self.pointer = None;
                self.release_buttons();
                self.schedule_resize(Instant::now());
            }
            Msg::Event(Event::Window(window::Event::Rescaled(scale_factor))) => {
                if let Some(id) = self.id {
                    // Moving monitors can change the pixel count at the same logical size.
                    if self.scale_factor != scale_factor {
                        self.set_scale(scale_factor);
                        self.schedule_resize(Instant::now());
                    }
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
                    if (self.seamless && self.pointer.is_some())
                        || (!self.seamless && self.anchor.is_some()) =>
                {
                    self.scroll += match delta {
                        mouse::ScrollDelta::Lines { y, .. } => y,
                        mouse::ScrollDelta::Pixels { y, .. } => y / 40.,
                    };
                    let steps = self.scroll.trunc() as i16;
                    self.scroll = self.scroll.fract();
                    if steps != 0 {
                        if self.seamless {
                            self.tablet(steps)
                        } else {
                            self.send(Input::Mouse(0, 0, self.buttons, steps.clamp(-8, 7) as i8))
                        }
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
    /// What to show in place of the picture: the question of the guest, if it
    /// has one, and what to do.
    fn notice(&self) -> Option<(Option<String>, &'static str)> {
        match self.shared.display.no_picture.lock().unwrap().clone() {
            NoPicture::Fine => None,
            NoPicture::Late => Some((
                None,
                "The guest has not started its display yet. If its disk is encrypted, it may be waiting for the password. Type it and press Enter.",
            )),
            NoPicture::Question(question) => Some((
                Some(question),
                "The guest has not started its display yet, so it cannot show what you type. Press Enter after your answer.",
            )),
        }
    }
    fn view(&self, _: window::Id) -> Element<'_, Msg> {
        let screen: Element<'_, Msg> = match &self.frame {
            Some(frame) => {
                let picture = shader(Picture {
                    frame: frame.clone(),
                    drawn: self.shared.drawn.clone(),
                });
                let pointer = self
                    .cursor_handle
                    .as_ref()
                    .filter(|_| self.cursor_visible)
                    .map(|handle| {
                        Element::new(Pointer {
                            handle: handle.clone(),
                            position: self.cursor_pos,
                            size: self.cursor_size,
                            frame_size: self.frame_size,
                            scale_factor: self.scale_factor,
                        })
                    });
                stack![picture.width(Fill).height(Fill)]
                    .push(pointer)
                    .into()
            }
            None => container(text("Waiting for the guest display…"))
                .center(Fill)
                .into(),
        };
        let notice = self.notice().map(|(question, hint)| {
            let question = question.map(|q| text(q).size(18).font(iced::Font::MONOSPACE));
            container(
                column![]
                    .push(question)
                    .push(text(hint).size(14))
                    .spacing(16)
                    .align_x(iced::Alignment::Center),
            )
            .padding(24)
            .center(Fill)
        });
        let screen = stack![screen].push(notice);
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
        let drop = self.hovered.then(|| match self.shared.files.check() {
            Ok(()) => "Drop to copy into the guest".to_owned(),
            Err(reason) => reason.to_string(),
        });
        let saving = self.shared.saving().or(drop).map(|status| {
            container(
                container(text(status).size(18))
                    .padding([14, 24])
                    .style(card),
            )
            .padding(24)
            .center(Fill)
        });
        let note = self.shared.copy_note().map(|note| {
            let label = if note.running { "Cancel" } else { "Close" };
            let content = row![
                container(text(note.text).size(14)).max_width(480),
                button(text(label).size(14))
                    .style(button::secondary)
                    .on_press(Msg::CloseCopyNote),
            ]
            .spacing(16)
            .align_y(iced::Alignment::Center);
            let note = mouse_area(container(content).padding([10, 16]).style(card))
                .on_enter(Msg::OnNote(true))
                .on_exit(Msg::OnNote(false))
                .interaction(mouse::Interaction::Idle);
            container(note)
                .padding(16)
                .align_bottom(Fill)
                .align_right(Fill)
        });
        let clipboard_ready = self.shared.display.clipboard_ready.load(Ordering::Acquire);
        let setup_card = (self.bsd_setup && !clipboard_ready).then(|| {
            let content = column![
                text("Open a terminal in the guest, click in it, then click Type command:").size(14),
                text(BSD_SETUP_CMD.trim_end())
                    .size(14)
                    .font(iced::Font::MONOSPACE),
                row![
                    button(text("Type command").size(14))
                        .style(button::primary)
                        .on_press(Msg::TypeBsdSetup),
                    button(text("Close").size(14))
                        .style(button::secondary)
                        .on_press(Msg::ToggleBsdSetup),
                ]
                .spacing(10)
                .align_y(iced::Alignment::Center),
            ]
            .spacing(10);
            let card = mouse_area(container(content).padding([12, 16]).style(card))
                .on_enter(Msg::OnNote(true))
                .on_exit(Msg::OnNote(false))
                .interaction(mouse::Interaction::Idle);
            container(card)
                .padding(16)
                .align_bottom(Fill)
                .align_right(Fill)
        });
        let area = stack![area].push(saving).push(note).push(setup_card);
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
        let compact = self.size.width < MIN_WINDOW.width;
        let mut controls = row![
            text(format!("{}×{}", self.frame_size.0, self.frame_size.1)).size(14),
            button(text(mode).size(14))
                .style(button::secondary)
                .on_press(Msg::MouseMode),
        ]
        .spacing(if compact { 4 } else { 8 })
        .align_y(iced::Alignment::Center);
        if !compact {
            controls = controls.push(text(status).size(13));
        }
        controls = controls.push(space().width(Fill));
        if self.shared.display_mode == DisplayMode::Gpu {
            let label = if self.auto_resize {
                "Auto-resize"
            } else {
                "Fixed size"
            };
            controls = controls.push(
                button(text(label).size(14))
                    .style(button::secondary)
                    .on_press(Msg::AutoResize),
            );
        }
        if !clipboard_ready {
            controls = controls.push(
                button(text("Paste").size(14))
                    .style(button::secondary)
                    .on_press(Msg::PasteText),
            );
        }
        if self.shared.clipboard.is_enabled() {
            if self.shared.bsd && self.shared.has_network && !clipboard_ready {
                controls = controls.push(
                    button(text("Set up clipboard").size(14))
                        .style(button::secondary)
                        .on_press(Msg::ToggleBsdSetup),
                );
            } else {
                let label = if self.shared.clipboard_paused.load(Ordering::Acquire) {
                    "Clipboard paused"
                } else {
                    "Clipboard"
                };
                controls = controls.push(
                    button(text(label).size(14))
                        .style(button::secondary)
                        .on_press(Msg::ToggleClipboard),
                );
            }
        }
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
        if let Some(microphone) = &self.shared.microphone {
            controls = controls.push(
                button(text(microphone_label(microphone)).size(14))
                    .style(button::secondary)
                    .on_press(Msg::ToggleMicrophone),
            );
        }
        controls = controls.push(
            button(
                text(if self.fullscreen {
                    "Exit fullscreen"
                } else if compact {
                    "Fullscreen"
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

fn read_host_clipboard_text() -> Option<String> {
    let mut opened = false;
    for _ in 0..5 {
        // SAFETY: HWND null opens clipboard for the current task.
        if unsafe { OpenClipboard(std::ptr::null_mut()) } != 0 {
            opened = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    if !opened {
        return None;
    }
    struct Guard;
    impl Drop for Guard {
        fn drop(&mut self) {
            // SAFETY: paired with successful OpenClipboard above.
            unsafe {
                CloseClipboard();
            }
        }
    }
    let _guard = Guard;
    // SAFETY: CF_UNICODETEXT is valid while the clipboard is open.
    let handle = unsafe { GetClipboardData(CF_UNICODETEXT.into()) };
    if handle.is_null() {
        return None;
    }
    // SAFETY: handle comes from GetClipboardData while clipboard is open.
    let len = unsafe { GlobalSize(handle) } / 2;
    if len == 0 {
        return None;
    }
    // SAFETY: paired with GlobalUnlock below.
    let ptr = unsafe { GlobalLock(handle) }.cast::<u16>();
    if ptr.is_null() {
        return None;
    }
    // SAFETY: GlobalLock returned a valid allocation of at least `len` u16 values.
    let slice = unsafe { std::slice::from_raw_parts(ptr, len) };
    let end = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
    let text = String::from_utf16_lossy(&slice[..end]);
    // SAFETY: paired with GlobalLock above.
    unsafe {
        GlobalUnlock(handle);
    }
    Some(text.replace("\r\n", "\n").replace('\r', "\n"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use iced::futures::StreamExt;

    fn show_frame(shared: &Shared, width: u32, height: u32) {
        let mut pixels = vec![255; (width * height * 4) as usize];
        let changed = Some(Rect::full(width, height));
        shared.publish((width, height), changed, &mut pixels, &Pool::new());
    }
    fn console() -> (Console, mpsc::Receiver<Input>) {
        console_with(
            DisplayMode::Gpu,
            Resolution::HdPlus,
            AudioMode::On,
            ClipboardMode::Bidirectional,
        )
    }
    fn console_with(
        display_mode: DisplayMode,
        resolution: Resolution,
        audio: AudioMode,
        clipboard: ClipboardMode,
    ) -> (Console, mpsc::Receiver<Input>) {
        let (tx, rx) = mpsc::channel();
        let state = Arc::new(Shared {
            display_mode,
            resolution,
            audio,
            microphone: (audio == AudioMode::On).then(Default::default),
            clipboard,
            ..Shared::sample(tx)
        });
        let (mut ui, _) = Console::new(state);
        // Keep event tests independent of the host monitor's DPI.
        ui.scale_factor = 1.;
        ui.shared
            .display
            .tablet_ready
            .store(true, Ordering::Release);
        ui.sync_mode();
        (ui, rx)
    }
    fn simulator(ui: &Console) -> iced_test::Simulator<'_, Msg> {
        let settings = iced::Settings {
            default_font: iced::Font::with_name("Segoe UI"),
            ..Default::default()
        };
        iced_test::Simulator::with_size(settings, ui.size, ui.view(ui.id.unwrap()))
    }
    fn click(ui: &mut Console, label: &str) {
        let mut simulator = simulator(ui);
        simulator.click(label).unwrap();
        for message in simulator.into_messages().collect::<Vec<_>>() {
            drop(ui.update(message));
        }
    }
    #[test]
    fn the_console_only_hears_about_news() {
        let shared = Arc::new(Shared::sample(mpsc::channel().0));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        runtime.block_on(async {
            let mut messages = std::pin::pin!(watch(&Watched(shared.clone())));
            let mut told = async || {
                let limit = Duration::from_millis(200);
                tokio::time::timeout(limit, messages.next()).await.is_ok()
            };
            let looked = || shared.told.store(false, Ordering::Release);
            // Once to begin with.
            assert!(told().await);
            assert!(!told().await);
            show_frame(&shared, 4, 4);
            assert!(told().await);
            // The console has not looked yet, and will then see both frames.
            show_frame(&shared, 4, 4);
            assert!(!told().await);
            looked();
            assert!(!told().await);
            show_frame(&shared, 4, 4);
            assert!(told().await);
            looked();
            for flag in [&shared.display.gpu_ready, &shared.show] {
                flag.store(true, Ordering::Release);
                assert!(told().await);
                assert!(!told().await);
            }
            *shared.display.snapshot.lock().unwrap() = LiveSnapshot::Saving(7);
            assert!(told().await);
            assert!(!told().await);
            *shared.display.no_picture.lock().unwrap() = NoPicture::Late;
            assert!(told().await);
            assert!(!told().await);
            shared.done.store(true, Ordering::Release);
            assert!(told().await && told().await);
        });
    }

    #[test]
    fn the_console_shows_what_a_guest_without_a_picture_asks() {
        let (ui, _rx) = console();
        assert!(ui.notice().is_none());
        let waits = |state| *ui.shared.display.no_picture.lock().unwrap() = state;
        waits(NoPicture::Late);
        assert!(ui.notice().unwrap().0.is_none());
        waits(NoPicture::Question("Password:".into()));
        assert_eq!(ui.notice().unwrap().0.as_deref(), Some("Password:"));
    }

    #[test]
    fn a_question_gets_the_keyboard_without_a_click() {
        let (mut ui, _rx) = console();
        ui.shared
            .display
            .tablet_ready
            .store(false, Ordering::Release);
        ui.active = true;
        let _ = ui.tick();
        assert!(!ui.seamless && !ui.focused);
        let waits = |ui: &Console, state| *ui.shared.display.no_picture.lock().unwrap() = state;
        waits(&ui, NoPicture::Late);
        let _ = ui.tick();
        assert!(ui.focused);
        // Not again after Right Ctrl.
        ui.release();
        waits(&ui, NoPicture::Question("Password:".into()));
        let _ = ui.tick();
        assert!(!ui.focused);
        let _ = ui.update(Msg::Event(Event::Window(window::Event::Focused)));
        assert!(ui.focused);
    }

    #[test]
    fn the_console_only_looks_by_itself_when_it_has_to() {
        let (mut ui, _rx) = console();
        assert!(!ui.waits());
        // A resize waits for the guest's driver first and then for its time.
        ui.pending_resize = Some((1440, 900, Instant::now()));
        assert!(!ui.waits());
        ui.shared.display.gpu_ready.store(true, Ordering::Release);
        assert!(ui.waits());
        drop(ui.tick());
        assert!(ui.waits());
        ui.pending_resize = Some((1440, 900, Instant::now() - RESIZE_DEBOUNCE));
        drop(ui.tick());
        assert!(!ui.waits());
        // The toolbar is about to appear.
        drop(ui.update(Msg::Fullscreen));
        ui.pending_resize = None;
        ui.moved(Point::new(100., 0.));
        assert!(ui.waits());
        ui.edge = Some(Instant::now() - Duration::from_secs(1));
        drop(ui.tick());
        assert!(ui.reveal && !ui.waits());
        // Nobody reports the movements of a captured mouse.
        ui.anchor = Some(POINT::default());
        assert!(ui.waits());
        ui.release();
        assert!(!ui.waits());
    }

    #[test]
    fn toolbar_buttons_work_windowed_and_fullscreen() {
        let (mut ui, _) = console();
        ui.size = Size::new(840., 380.);
        click(&mut ui, "Seamless");
        assert!(ui.manual && !ui.seamless);
        click(&mut ui, "Captured");
        assert!(!ui.manual && ui.seamless);
        click(&mut ui, "Auto-resize");
        assert!(!ui.auto_resize);
        click(&mut ui, "Fixed size");
        assert!(ui.auto_resize);
        click(&mut ui, "Clipboard");
        assert!(ui.shared.clipboard_paused.load(Ordering::Acquire));
        click(&mut ui, "Clipboard paused");
        assert!(!ui.shared.clipboard_paused.load(Ordering::Acquire));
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
        click(&mut ui, "Clipboard");
        assert!(ui.shared.clipboard_paused.load(Ordering::Acquire));
        click(&mut ui, "Mute");
        assert!(ui.shared.muted.load(Ordering::Acquire));
        click(&mut ui, "Exit fullscreen");
        assert!(!ui.fullscreen);
        // A 720p guest at 200% scaling still needs all the toolbar buttons.
        ui.size = Size::new(640., 360. + TOOLBAR);
        click(&mut ui, "Clipboard paused");
        click(&mut ui, "Unmute");
        click(&mut ui, "Auto-resize");
        click(&mut ui, "Fullscreen");
        assert!(ui.fullscreen);
    }
    #[test]
    fn dropped_files_go_to_the_guest() {
        fn drop_file(ui: &mut Console, path: &std::path::Path) {
            let event = window::Event::FileDropped(path.to_owned());
            drop(ui.update(Msg::Event(Event::Window(event))));
        }
        let window = |event| Msg::Event(Event::Window(event));
        let (mut ui, rx) = console();
        assert!(ui.shared.copy_note().is_none());
        drop(ui.update(window(window::Event::FileHovered("a".into()))));
        assert!(simulator(&ui).find("Drop to copy into the guest").is_ok());
        drop(ui.update(window(window::Event::FilesHoveredLeft)));
        assert!(simulator(&ui).find("Drop to copy into the guest").is_err());

        // Without a device in the guest.
        let exe = std::env::current_exe().unwrap();
        drop(ui.update(window(window::Event::FileHovered("a".into()))));
        drop_file(&mut ui, &exe);
        drop_file(&mut ui, exe.parent().unwrap());
        assert!(!ui.hovered && ui.shared.copy_note().is_none());
        drop(ui.update(Msg::Dropped));
        let note = ui.shared.copy_note().unwrap();
        assert!(
            !note.running && note.text.contains("is a folder"),
            "{note:?}"
        );
        // The second message of the same drop has nothing left.
        drop(ui.update(Msg::Dropped));
        assert_eq!(ui.shared.copy_note(), Some(note));

        // A click on the note does not reach the guest behind it.
        ui.moved(Point::new(500., 300.));
        drop(ui.update(Msg::OnNote(true)));
        assert!(ui.pointer.is_none());
        ui.moved(Point::new(501., 300.));
        ui.click(mouse::Button::Left, true);
        assert!(ui.pointer.is_none() && ui.buttons == 0);
        assert!(
            rx.try_iter()
                .all(|input| matches!(input, Input::Tablet { buttons: 0, .. }))
        );
        click(&mut ui, "Close");
        assert!(ui.shared.copy_note().is_none() && !ui.on_note);
        ui.moved(Point::new(500., 300.));
        assert!(ui.pointer.is_some());

        let (mut ui, _rx) = console_with(
            DisplayMode::Gpu,
            Resolution::HdPlus,
            AudioMode::On,
            ClipboardMode::Off,
        );
        drop_file(&mut ui, &exe);
        drop(ui.update(Msg::Dropped));
        let note = ui.shared.copy_note().unwrap();
        assert!(
            note.text.contains("not ready") || note.text.contains("clipboard"),
            "{note:?}"
        );
        *ui.shared.refused.lock().unwrap() = None;
        assert_eq!(shorten("kurz.txt"), "kurz.txt");
        let long = shorten(&format!("{}Ende.txt", "ä".repeat(60)));
        assert!(long.chars().count() == 40 && long.ends_with("Ende.txt"));
    }

    #[test]
    fn the_microphone_stays_muted_without_a_console() {
        let (mut ui, _rx) = console();
        let microphone = ui.shared.microphone.clone().unwrap();
        let muted = || microphone.muted.load(Ordering::Acquire);
        click(&mut ui, "Mic");
        assert!(muted());
        drop(ui.update(Msg::Event(Event::Window(window::Event::Closed))));
        drop(ui.open());
        assert!(muted());
        click(&mut ui, "Mic muted");
        assert!(!muted());
        drop(ui.shortcut(Code::KeyN, true, false));
        assert!(!muted());
        drop(ui.shortcut(Code::ControlRight, true, false));
        drop(ui.shortcut(Code::KeyN, true, false));
        drop(ui.shortcut(Code::KeyN, true, true));
        assert!(muted());
    }

    #[test]
    fn mute_shortcut_persists_and_hidden_when_audio_off() {
        let (mut ui, _) = console();
        drop(ui.shortcut(Code::ControlRight, true, false));
        drop(ui.shortcut(Code::KeyM, true, false));
        drop(ui.shortcut(Code::KeyB, true, false));
        assert!(ui.shared.muted.load(Ordering::Acquire));
        assert!(ui.shared.clipboard_paused.load(Ordering::Acquire));
        drop(ui.shortcut(Code::KeyM, true, true));
        drop(ui.shortcut(Code::KeyB, true, true));
        assert!(ui.shared.muted.load(Ordering::Acquire));
        assert!(ui.shared.clipboard_paused.load(Ordering::Acquire));
        drop(ui.shortcut(Code::ControlRight, false, false));
        drop(ui.update(Msg::Event(Event::Window(window::Event::Closed))));
        assert!(ui.shared.muted.load(Ordering::Acquire));
        assert!(ui.shared.clipboard_paused.load(Ordering::Acquire));
        drop(ui.open());
        assert!(ui.shared.muted.load(Ordering::Acquire));
        assert!(ui.shared.clipboard_paused.load(Ordering::Acquire));

        let (mut offline, _) = console_with(
            DisplayMode::Framebuffer,
            Resolution::HdPlus,
            AudioMode::Off,
            ClipboardMode::Off,
        );
        drop(offline.shortcut(Code::ControlRight, true, false));
        drop(offline.shortcut(Code::KeyM, true, false));
        drop(offline.shortcut(Code::KeyB, true, false));
        assert!(!offline.shared.muted.load(Ordering::Acquire));
        assert!(!offline.shared.clipboard_paused.load(Ordering::Acquire));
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
        assert!(simulator.find("Mic").is_err());
        assert!(simulator.find("Clipboard").is_err());
        assert!(simulator.find("Clipboard paused").is_err());
        assert!(simulator.find("Auto-resize").is_err());
        assert!(simulator.find("Fixed size").is_err());
    }

    #[test]
    fn mapping_respects_toolbar_dpi_and_black_bars() {
        for mode in Resolution::ALL {
            let (w, h) = mode.dimensions();
            let dims = (w as u32, h as u32);
            for factor in [1., 1.25, 1.5, 2.] {
                let size = Size::new(1600. / factor, 1000. / factor);
                assert_eq!(
                    position(
                        dims,
                        size,
                        true,
                        factor,
                        Point::new(800. / factor, 500. / factor)
                    ),
                    Some((16384, 16384))
                );
                assert_eq!(
                    position(dims, size, true, factor, Point::new(10., 10.)),
                    None
                );
            }
            assert_eq!(
                position(dims, FRAMEBUFFER_WINDOW, false, 1., Point::new(0., TOOLBAR)),
                Some((0, 0))
            );
            assert_eq!(
                position(
                    dims,
                    FRAMEBUFFER_WINDOW,
                    false,
                    1.,
                    Point::new(14., TOOLBAR - 1.)
                ),
                None
            );
            assert_eq!(
                position(dims, FRAMEBUFFER_WINDOW, false, 1., Point::new(1024., 200.)),
                None
            );
            assert_eq!(
                position(dims, Size::new(1600., 720.), true, 1., Point::new(5., 200.)),
                None
            );
            assert_eq!(
                position(dims, Size::new(1600., 720.), true, 1., Point::new(160., 0.)),
                Some((0, 0))
            );
        }
        // Arbitrary dynamic scanout aspect ratio maps accurately.
        assert_eq!(
            position(
                (800, 600),
                Size::new(1200., 600.),
                true,
                1.,
                Point::new(200., 0.)
            ),
            Some((0, 0))
        );
        assert_eq!(
            position(
                (800, 600),
                Size::new(1200., 600.),
                true,
                1.,
                Point::new(600., 300.)
            ),
            Some((16384, 16384))
        );
        assert_eq!(
            position(
                (800, 600),
                Size::new(1200., 600.),
                true,
                1.,
                Point::new(199., 300.)
            ),
            None
        );
    }

    #[test]
    fn startup_size_notifications_preserve_gpu_resolution() {
        for resolution in Resolution::ALL {
            let (mut ui, rx) = console_with(
                DisplayMode::Gpu,
                resolution,
                AudioMode::Off,
                ClipboardMode::Off,
            );
            let (w, h) = resolution.dimensions();
            assert_eq!(ui.frame_size, (w as u32, h as u32));
            for scale in [1., 1.25, 1.5, 1.75, 2.] {
                let size = gpu_window_size(ui.frame_size, Size::new(2560., 1440.), scale);
                assert_eq!(
                    size,
                    Size::new(w as f32 / scale, h as f32 / scale + TOOLBAR)
                );
                assert_eq!(
                    target_resolution(size, false, scale, None),
                    Some(ui.frame_size)
                );
            }
            // A smaller host window can report its opening size more than once.
            ui.scale_factor = 1.25;
            let size = gpu_window_size(
                ui.frame_size,
                Size::new(1200., 450. + TOOLBAR),
                ui.scale_factor,
            );
            assert_eq!(size, Size::new(800., 450. + TOOLBAR));
            drop(ui.update(Msg::Event(Event::Window(window::Event::Opened {
                position: None,
                size,
            }))));
            for _ in 0..2 {
                drop(ui.update(Msg::Event(Event::Window(window::Event::Resized(size)))));
            }
            drop(ui.update(Msg::Size(Size::ZERO)));
            drop(ui.update(Msg::Size(size)));
            assert!(ui.pending_resize.is_none());
            ui.shared.display.gpu_ready.store(true, Ordering::Release);
            drop(ui.tick());
            assert!(rx.try_recv().is_err());
        }
    }

    #[test]
    fn bios_boot_frame_does_not_shrink_initial_gpu_window() {
        let (tx, _rx) = mpsc::channel();
        let shared = Arc::new(Shared {
            firmware: true,
            display_mode: DisplayMode::Gpu,
            resolution: Resolution::Hd,
            ..Shared::sample(tx)
        });
        // SeaBIOS publishes a 640x400 VGA text frame before virtio-gpu activates.
        show_frame(&shared, 640, 400);
        assert!(!shared.display.gpu_ready.load(Ordering::Acquire));

        let (mut ui, _) = Console::new(shared.clone());
        let (available, scale) = primary_client_size();
        assert_eq!(ui.size, gpu_window_size((1280, 720), available, scale));
        let dpi = shared.display.dpi.load(Ordering::Acquire);
        shared.boot.store(1, Ordering::Release);
        drop(ui.tick());
        assert_eq!(ui.last_requested, (1280, 720, dpi));
    }

    #[test]
    fn reopening_gpu_console_fits_the_current_frame() {
        let (mut ui, rx) = console();
        let (available, scale) = primary_client_size();
        // While firmware or a boot console owns the screen, keep configured size.
        drop(ui.update(Msg::Event(Event::Window(window::Event::Closed))));
        show_frame(&ui.shared, 640, 400);
        drop(ui.open());
        assert_eq!(ui.size, gpu_window_size((1600, 900), available, scale));

        drop(ui.update(Msg::Event(Event::Window(window::Event::Closed))));
        ui.shared.display.gpu_ready.store(true, Ordering::Release);
        show_frame(&ui.shared, 800, 600);
        drop(ui.open());
        assert_eq!(ui.size, gpu_window_size((800, 600), available, scale));
        assert!(ui.pending_resize.is_none());
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn gpu_resize_tracks_physical_pixels_across_monitors() {
        let (mut ui, rx) = console();
        ui.shared.display.gpu_ready.store(true, Ordering::Release);
        let size = Size::new(1024., 576. + TOOLBAR);
        drop(ui.update(Msg::Event(Event::Window(window::Event::Opened {
            position: None,
            size,
        }))));
        drop(ui.update(Msg::Event(Event::Window(window::Event::Rescaled(1.25)))));
        drop(ui.update(Msg::Size(size)));
        assert!(matches!(ui.pending_resize, Some((1280, 720, _))));
        drop(ui.update(Msg::AutoResize));
        drop(ui.update(Msg::Event(Event::Window(window::Event::Rescaled(1.5)))));
        assert!(ui.pending_resize.is_none());
        assert_eq!(ui.shared.display.dpi.load(Ordering::Acquire), 144);
        drop(ui.update(Msg::AutoResize));
        drop(ui.tick());
        assert!(matches!(
            rx.try_recv(),
            Ok(Input::Resize {
                width: 1536,
                height: 864,
                dpi: 144
            })
        ));

        drop(ui.update(Msg::Fullscreen));
        drop(ui.update(Msg::Size(Size::new(1280., 720.))));
        assert!(matches!(ui.pending_resize, Some((1920, 1080, _))));
    }

    #[test]
    fn a_monitor_with_the_same_pixels_but_another_dpi() {
        let (mut ui, rx) = console();
        ui.shared.display.gpu_ready.store(true, Ordering::Release);
        let requests = |ui: &mut Console, logical: Size, scale: f32| {
            drop(ui.update(Msg::Event(Event::Window(window::Event::Rescaled(scale)))));
            drop(ui.update(Msg::Size(logical)));
            ui.schedule_resize(Instant::now() - RESIZE_DEBOUNCE);
            drop(ui.tick());
            rx.try_iter()
                .filter_map(|input| match input {
                    Input::Resize { width, height, dpi } => Some((width, height, dpi)),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        drop(ui.update(Msg::Fullscreen));
        let size = |scale: f32| Size::new(1920. / scale, 1080. / scale);
        assert_eq!(requests(&mut ui, size(1.25), 1.25), [(1920, 1080, 120)]);
        assert_eq!(requests(&mut ui, size(1.25), 1.25), []);
        assert_eq!(requests(&mut ui, size(1.5), 1.5), [(1920, 1080, 144)]);
        // The guest starts again with the DPI that the runner noted for it.
        ui.shared.boot.fetch_add(1, Ordering::AcqRel);
        drop(ui.tick());
        assert_eq!(ui.last_requested, (1600, 900, 144));
    }

    #[test]
    fn gnome_gets_sizes_that_its_scale_divides() {
        for percent in [100, 125, 150, 175, 200, 225, 250, 300, 350] {
            let scale = percent as f32 / 100.;
            let dpi = percent * 96 / 100;
            let (w, h) = size_steps(Some(Desktop::Gnome), dpi);
            assert!(w.is_multiple_of(8) && h.is_multiple_of(2), "{percent}%");
            assert!((w * 100).is_multiple_of(percent) && (h * 100).is_multiple_of(percent));
            assert!(w <= 72 && h <= 18, "{percent}%: {w}x{h}");
            assert_eq!(size_steps(None, dpi), (8, 2));
            assert_eq!(size_steps(Some(Desktop::Kde), dpi), (8, 2));

            // Whatever is left over becomes a border, not a blurred picture.
            for physical in [(1920, 947), (2560, 1381), (3840, 2051)] {
                let area = Size::new(physical.0 as f32 / scale, physical.1 as f32 / scale);
                let window = Size::new(area.width, area.height + TOOLBAR);
                let gnome = Some(Desktop::Gnome);
                let size = target_resolution(window, false, scale, gnome).unwrap();
                assert!(size.0.is_multiple_of(w) && size.1.is_multiple_of(h));
                let shown = fit(size, area, scale) * scale;
                for (pixels, value) in [(size.0, shown.width), (size.1, shown.height)] {
                    assert!(
                        (pixels as f32 - value).abs() < 0.01,
                        "{percent}%: {shown:?}"
                    );
                }
                for start in [shown.x, shown.y] {
                    assert!(
                        (start - start.round()).abs() < 0.01,
                        "{percent}%: {shown:?}"
                    );
                    assert!((0.0..=36.).contains(&start), "{percent}%: {shown:?}");
                }
            }
        }
        // Windows also allows a scale that GNOME does not know.
        assert_eq!(size_steps(Some(Desktop::Gnome), 106), (8, 2));
        // The smallest size stays large enough, and full screen has no borders.
        let gnome = Some(Desktop::Gnome);
        assert_eq!(
            target_resolution(Size::new(200., 200.), false, 1.75, gnome),
            Some((672, 490))
        );
        assert_eq!(
            target_resolution(Size::new(1366., 768.), true, 1., gnome),
            Some((1360, 768))
        );
        assert_eq!(
            target_resolution(Size::new(2560. / 1.5, 1440. / 1.5), true, 1.5, gnome),
            Some((2560, 1440))
        );
        // A picture that is much smaller or larger than the window still fills it.
        let area = Size::new(1600., 900.);
        assert_eq!(fit((1280, 720), area, 1.).size(), area);
        assert_eq!(fit((3200, 1800), area, 1.).size(), area);
    }

    #[test]
    fn debounced_resize_and_screen_cursor_overlay() {
        assert_eq!(
            target_resolution(Size::new(1366., 769. + TOOLBAR), false, 1., None),
            Some((1360, 768))
        );
        assert_eq!(
            target_resolution(Size::new(300., 200.), true, 1., None),
            Some((640, 480))
        );
        assert_eq!(
            target_resolution(Size::new(5000., 3000.), true, 1., None),
            Some((3840, 2160))
        );
        assert_eq!(
            target_resolution(Size::new(800., TOOLBAR), false, 1., None),
            None
        );

        let (mut ui, rx) = console();
        // Window opened does NOT trigger resize.
        drop(ui.update(Msg::Event(Event::Window(window::Event::Opened {
            position: None,
            size: Size::new(1024., 576. + TOOLBAR),
        }))));
        assert!(ui.pending_resize.is_none());
        // Resized debounces and waits for gpu_ready.
        drop(ui.update(Msg::Event(Event::Window(window::Event::Resized(
            Size::new(1440., 900. + TOOLBAR),
        )))));
        assert!(ui.pending_resize.is_some());
        drop(ui.tick());
        assert!(rx.try_recv().is_err());
        ui.pending_resize = Some((1440, 900, Instant::now() - RESIZE_DEBOUNCE));
        drop(ui.tick());
        assert!(rx.try_recv().is_err()); // still waiting for gpu_ready
        ui.shared.display.gpu_ready.store(true, Ordering::Release);
        drop(ui.tick());
        assert!(matches!(
            rx.try_recv(),
            Ok(Input::Resize {
                width: 1440,
                height: 900,
                dpi: 96
            })
        ));

        // Render the pointer using tiny-skia, which cannot draw the picture.
        show_frame(&ui.shared, 64, 36);
        {
            let mut cur = ui.shared.cursor.lock().unwrap();
            cur.visible = true;
            cur.x = -2;
            cur.y = 4;
            cur.generation = 1;
            cur.width = 8;
            cur.height = 8;
            cur.pixels = Some(Bytes::from(vec![255u8; 8 * 8 * 4]));
        }
        drop(ui.tick());
        assert_eq!(ui.frame_size, (64, 36));
        assert!(ui.cursor_visible && ui.cursor_handle.is_some());
        let mut simulator = iced_test::Simulator::with_size(
            iced::Settings {
                default_font: iced::Font::with_name("Segoe UI"),
                ..Default::default()
            },
            ui.size,
            ui.view(ui.id.unwrap()),
        );
        let _ = simulator.snapshot(&Theme::Dark).unwrap();
    }
    #[test]
    fn seamless_click_keyboard_and_release() {
        let (mut ui, rx) = console();
        ui.moved(Point::new(
            ui.size.width / 2.,
            (ui.size.height + TOOLBAR) / 2.,
        ));
        // The pointer moves at once, but the keyboard needs a click.
        drop(ui.shortcut(Code::KeyA, true, false));
        assert!(matches!(
            rx.try_recv(),
            Ok(Input::Tablet {
                x: 16384,
                y: 16384,
                buttons: 0,
                wheel: 0
            })
        ));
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
    fn boot_menus_get_the_keyboard_without_a_click() {
        for firmware in [false, true] {
            let (tx, rx) = mpsc::channel();
            let shared = Shared {
                firmware,
                ..Shared::sample(tx)
            };
            let (mut ui, _) = Console::new(Arc::new(shared));
            let press = |ui: &mut Console| {
                drop(ui.shortcut(Code::Escape, true, false));
                drop(ui.shortcut(Code::Escape, false, false));
                let keys: Vec<_> = rx.try_iter().collect();
                let sent = matches!(keys[..], [Input::Key(1), Input::Key(129)]);
                assert!(sent || keys.is_empty());
                sent
            };
            let window = |event| Msg::Event(Event::Window(event));
            assert!(!press(&mut ui));
            drop(ui.update(window(window::Event::Focused)));
            assert_eq!(press(&mut ui), firmware);
            drop(ui.shortcut(Code::ControlRight, true, false));
            drop(ui.shortcut(Code::ControlRight, false, false));
            assert!(!press(&mut ui));
            // The next start has a boot menu again.
            ui.shared.boot.store(1, Ordering::Release);
            drop(ui.tick());
            assert_eq!(press(&mut ui), firmware);
            drop(ui.tick());
            drop(ui.update(window(window::Event::Unfocused)));
            assert!(!press(&mut ui));
            ui.shared.boot.store(2, Ordering::Release);
            drop(ui.tick());
            assert!(!press(&mut ui));
            drop(ui.update(window(window::Event::Focused)));
            assert_eq!(press(&mut ui), firmware);
            // The desktop needs a click, as in every other VM.
            let tablet = &ui.shared.display.tablet_ready;
            tablet.store(true, Ordering::Release);
            drop(ui.tick());
            assert!(!press(&mut ui));
            drop(ui.update(window(window::Event::Focused)));
            assert!(!press(&mut ui));
        }
    }
    #[test]
    fn scroll_mode_toggle_reboot_and_fullscreen() {
        let (mut ui, rx) = console();
        ui.moved(Point::new(50., 100.));
        assert!(matches!(rx.try_recv(), Ok(Input::Tablet { wheel: 0, .. })));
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
        // Captured PS/2 mouse forwards scroll wheel deltas.
        ui.anchor = Some(windows_sys::Win32::Foundation::POINT { x: 100, y: 100 });
        drop(
            ui.update(Msg::Event(Event::Mouse(mouse::Event::WheelScrolled {
                delta: mouse::ScrollDelta::Lines { x: 0., y: -2. },
            }))),
        );
        assert!(matches!(rx.try_recv(), Ok(Input::Mouse(0, 0, 0, -2))));
        ui.anchor = None;
        drop(ui.update(Msg::MouseMode));
        assert!(ui.seamless);
        // The guest learns where the pointer is without another movement.
        assert!(matches!(
            rx.try_recv(),
            Ok(Input::Tablet { buttons: 0, .. })
        ));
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

    #[test]
    fn bsd_toolbar_shows_paste_and_setup_until_agent_connects() {
        let (tx, rx) = mpsc::channel();
        let state = Arc::new(Shared {
            bsd: true,
            has_network: true,
            display_mode: DisplayMode::Framebuffer,
            ..Shared::sample(tx)
        });
        let (mut ui, _) = Console::new(state);
        ui.scale_factor = 1.;
        {
            let mut sim = simulator(&ui);
            assert!(sim.find("Paste").is_ok());
            assert!(sim.find("Set up clipboard").is_ok());
            assert!(sim.find("Clipboard").is_err());
        }
        click(&mut ui, "Set up clipboard");
        assert!(ui.bsd_setup);
        {
            let mut sim = simulator(&ui);
            assert!(sim.find("Type command").is_ok());
        }
        click(&mut ui, "Type command");
        assert!(!ui.bsd_setup);
        assert!(ui.focused);
        // Drain typed scancodes and verify the first character ('f' = scan 33) arrives.
        let first = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(matches!(first, Input::Key(33)));
        while ui.shared.typing.load(Ordering::Acquire) {
            std::thread::sleep(Duration::from_millis(10));
        }

        // Once the guest agent connects, the toolbar switches to Clipboard.
        ui.shared
            .display
            .clipboard_ready
            .store(true, Ordering::Release);
        let mut sim = simulator(&ui);
        assert!(sim.find("Clipboard").is_ok());
        assert!(sim.find("Set up clipboard").is_err());
        assert!(sim.find("Paste").is_err());
    }
}
