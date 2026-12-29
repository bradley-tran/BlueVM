//! Windows host clipboard session and hidden `HWND_MESSAGE` listener thread
//! bridging the Win32 clipboard to `virtio-console` + SPICE VDAgent.
use crate::{
    agent::AgentSession,
    files::{Copier, FileSession},
    guest::GuestSession,
    serial::{ClipboardBackend, ClipboardCmd, ClipboardDone, Serial},
    vdagent::{
        CLIPBOARD_IMAGE_BMP, CLIPBOARD_IMAGE_PNG, CLIPBOARD_UTF8_TEXT, HostAction,
        HostClipboardData, MAX_CLIPBOARD_BYTES, PNG_SIGNATURE, VdaEngine, cancel_transfer,
        dib_to_bmp, dib_to_png, host_text_to_guest, png_to_bmp,
    },
};
use anyhow::{Context, Result, bail};
use async_channel::{Receiver, Sender, bounded};
use bluevm_core::{ClipboardMode, Vm};
use std::{
    panic::{AssertUnwindSafe, catch_unwind},
    ptr,
    sync::{Arc, atomic::AtomicBool, mpsc},
    thread::{self, JoinHandle},
    time::Duration,
};
use windows_sys::Win32::{
    Foundation::{
        ERROR_CLASS_ALREADY_EXISTS, GetLastError, GlobalFree, HGLOBAL, HWND, LPARAM, LRESULT,
        WPARAM,
    },
    System::{
        DataExchange::{
            AddClipboardFormatListener, CloseClipboard, EmptyClipboard, GetClipboardData,
            GetClipboardOwner, GetClipboardSequenceNumber, IsClipboardFormatAvailable,
            OpenClipboard, RegisterClipboardFormatW, RemoveClipboardFormatListener,
            SetClipboardData,
        },
        LibraryLoader::GetModuleHandleW,
        Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock},
        Ole::{CF_DIB, CF_DIBV5, CF_UNICODETEXT},
    },
    UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GWLP_USERDATA,
        GetMessageW, GetWindowLongPtrW, HWND_MESSAGE, KillTimer, MSG, PostMessageW,
        PostQuitMessage, RegisterClassW, SetTimer, SetWindowLongPtrW, TranslateMessage,
        WM_CLIPBOARDUPDATE, WM_DESTROY, WM_TIMER, WM_USER, WNDCLASSW,
    },
};

const CHANNEL_CAPACITY: usize = 512;
const WM_APP_CMD: u32 = WM_USER + 1;
const WM_APP_QUIT: u32 = WM_USER + 2;
const OPEN_RETRIES: usize = 5;
const OPEN_RETRY_DELAY: Duration = Duration::from_millis(10);

fn wide_nul(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

/// Runs while files are copied, to notice an agent that does not answer.
const FILE_TIMER: usize = 1;

/// Holds clipboard mode and shared pause state across guest reboots.
pub struct ClipboardSession {
    mode: ClipboardMode,
    paused: Arc<AtomicBool>,
    files: FileSession,
    agent: AgentSession,
}

impl ClipboardSession {
    pub fn new(vm: &Vm, paused: Arc<AtomicBool>, files: FileSession, guest: &GuestSession) -> Self {
        Self {
            mode: vm.clipboard,
            paused,
            files,
            agent: guest.agent(),
        }
    }

    /// The guest agent needs this device even without a clipboard.
    pub(crate) fn device(&self, wake: Arc<dyn Fn() + Send + Sync>) -> Result<Serial> {
        let mut device = self.clipboard(wake.clone())?;
        device.connect_agent(self.agent.clone(), wake);
        Ok(device)
    }

    fn clipboard(&self, wake: Arc<dyn Fn() + Send + Sync>) -> Result<Serial> {
        if !self.mode.is_enabled() {
            return Ok(Serial::new(None, self.paused.clone()));
        }
        let (cmd_tx, cmd_rx) = bounded(CHANNEL_CAPACITY);
        let (done_tx, done_rx) = bounded(CHANNEL_CAPACITY);
        let (init_tx, init_rx) = mpsc::sync_channel::<Result<isize>>(1);
        let mode = self.mode;
        let files = self.files.clone();
        let worker = thread::Builder::new()
            .name("bluevm-clipboard".into())
            .spawn(move || {
                worker_loop(mode, files, cmd_rx, done_tx, wake, init_tx);
            })?;
        let hwnd = init_rx
            .recv()
            .context("clipboard worker exited during initialization")??;
        Ok(Serial::new(
            Some(Box::new(Win32ClipboardBackend {
                cmd_tx: Some(cmd_tx),
                done_rx,
                hwnd,
                worker: Some(worker),
            })),
            self.paused.clone(),
        ))
    }
}

struct Win32ClipboardBackend {
    cmd_tx: Option<Sender<ClipboardCmd>>,
    done_rx: Receiver<ClipboardDone>,
    hwnd: isize,
    worker: Option<JoinHandle<()>>,
}

impl ClipboardBackend for Win32ClipboardBackend {
    fn send(&mut self, cmd: ClipboardCmd) {
        if let Some(tx) = &self.cmd_tx {
            if let Err(err) = tx.try_send(cmd) {
                tracing::warn!(%err, "clipboard command queue full");
            }
            // SAFETY: hwnd belongs to the live worker message loop until Drop.
            unsafe {
                PostMessageW(self.hwnd as HWND, WM_APP_CMD, 0, 0);
            }
        }
    }

    fn try_recv(&mut self) -> Option<ClipboardDone> {
        self.done_rx.try_recv().ok()
    }
}

impl Drop for Win32ClipboardBackend {
    fn drop(&mut self) {
        self.cmd_tx.take();
        // SAFETY: posting WM_APP_QUIT cleanly destroys the worker's HWND and exits GetMessageW.
        unsafe {
            PostMessageW(self.hwnd as HWND, WM_APP_QUIT, 0, 0);
        }
        if let Some(worker) = self.worker.take()
            && worker.join().is_err()
        {
            tracing::error!("clipboard worker panicked");
        }
    }
}

struct ClipboardGuard;

impl Drop for ClipboardGuard {
    fn drop(&mut self) {
        // SAFETY: paired with a successful OpenClipboard on the calling thread.
        unsafe {
            CloseClipboard();
        }
    }
}

fn open_clipboard_retry(hwnd: HWND) -> Option<ClipboardGuard> {
    for attempt in 0..OPEN_RETRIES {
        // SAFETY: hwnd is a valid message-only window owned by this thread.
        if unsafe { OpenClipboard(hwnd) } != 0 {
            return Some(ClipboardGuard);
        }
        if attempt + 1 < OPEN_RETRIES {
            thread::sleep(OPEN_RETRY_DELAY);
        }
    }
    None
}

struct GlobalLockGuard {
    handle: HGLOBAL,
    ptr: *const u8,
    len: usize,
}

impl GlobalLockGuard {
    fn lock(handle: HGLOBAL) -> Option<Self> {
        if handle.is_null() {
            return None;
        }
        // SAFETY: handle comes from GetClipboardData while the clipboard is open.
        let len = unsafe { GlobalSize(handle) };
        if len == 0 {
            return None;
        }
        // SAFETY: paired with GlobalUnlock in Drop.
        let ptr = unsafe { GlobalLock(handle) }.cast::<u8>();
        if ptr.is_null() {
            return None;
        }
        Some(Self { handle, ptr, len })
    }

    fn bytes(&self) -> &[u8] {
        // SAFETY: GlobalLock returned a valid allocation of `self.len` bytes.
        unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
    }
}

impl Drop for GlobalLockGuard {
    fn drop(&mut self) {
        // SAFETY: paired with GlobalLock above.
        unsafe {
            GlobalUnlock(self.handle);
        }
    }
}

fn write_hglobal(format: u32, data: &[u8]) -> Result<()> {
    // SAFETY: allocates movable global memory to transfer ownership to Windows clipboard.
    let hmem = unsafe { GlobalAlloc(GMEM_MOVEABLE, data.len()) };
    if hmem.is_null() {
        bail!("GlobalAlloc failed for clipboard format {format}");
    }
    // SAFETY: hmem is exclusively owned here before SetClipboardData.
    let dst = unsafe { GlobalLock(hmem) }.cast::<u8>();
    if dst.is_null() {
        // SAFETY: SetClipboardData has not taken ownership.
        unsafe {
            GlobalFree(hmem);
        }
        bail!("GlobalLock failed for clipboard format {format}");
    }
    // SAFETY: dst points to at least data.len() writable bytes.
    unsafe {
        ptr::copy_nonoverlapping(data.as_ptr(), dst, data.len());
        GlobalUnlock(hmem);
    }
    // SAFETY: on success Windows owns hmem; on failure we free it immediately.
    let res = unsafe { SetClipboardData(format, hmem) };
    if res.is_null() {
        // SAFETY: SetClipboardData failed so ownership stays with us.
        unsafe {
            GlobalFree(hmem);
        }
        bail!("SetClipboardData failed for format {format}");
    }
    Ok(())
}

struct WorkerState {
    hwnd: HWND,
    cf_png: u32,
    engine: VdaEngine,
    copier: Copier,
    copying: bool,
    cmd_rx: Receiver<ClipboardCmd>,
    done_tx: Sender<ClipboardDone>,
    wake: Arc<dyn Fn() + Send + Sync>,
    last_seen_seq: Option<u32>,
    last_written_seq: Option<u32>,
}

impl WorkerState {
    fn emit_bytes(&self, bytes: Vec<u8>) {
        if bytes.is_empty() {
            return;
        }
        if let Err(err) = self.done_tx.try_send(ClipboardDone::HostBytes(bytes)) {
            tracing::warn!(%err, "clipboard output queue full");
        }
        (self.wake)();
    }

    fn emit_ready(&self, ready: bool) {
        let _ = self.done_tx.try_send(ClipboardDone::Ready(ready));
        (self.wake)();
    }

    fn dispatch_result(&mut self, bytes: Vec<u8>, actions: Vec<HostAction>) {
        self.emit_bytes(bytes);
        for action in actions {
            match action {
                HostAction::ReadyChanged(r) => self.emit_ready(r),
                HostAction::ProbeHostClipboard => self.probe_host_clipboard(),
                HostAction::ReadHostFormat(fmt) => self.read_host_format(fmt),
                HostAction::WriteHostClipboard(data) => self.write_host_clipboard(data),
                HostAction::FileStatus(status) => self.copier.on_status(&mut self.engine, status),
            }
        }
    }

    fn copy_files(&mut self) {
        let bytes = self.copier.step(&mut self.engine);
        if !bytes.is_empty() {
            if let Err(err) = self.done_tx.try_send(ClipboardDone::FileBytes(bytes)) {
                tracing::warn!(%err, "clipboard output queue full");
            }
            (self.wake)();
        }
        let copying = self.copier.is_active();
        if copying != self.copying {
            self.copying = copying;
            // SAFETY: the timer belongs to this thread's own window.
            unsafe {
                match copying {
                    true => SetTimer(self.hwnd, FILE_TIMER, 1000, None) as i32,
                    false => KillTimer(self.hwnd, FILE_TIMER),
                };
            }
        }
    }

    fn handle_commands(&mut self) {
        while let Ok(cmd) = self.cmd_rx.try_recv() {
            let (bytes, actions) = match cmd {
                ClipboardCmd::Save(reply) => {
                    let _ = reply.send(self.engine.save());
                    continue;
                }
                ClipboardCmd::Restore(saved) => {
                    self.engine.restore(*saved);
                    if let Some(id) = self.engine.transfer.take() {
                        self.emit_bytes(cancel_transfer(id));
                    }
                    continue;
                }
                ClipboardCmd::FilesTaken => {
                    self.copier.taken();
                    continue;
                }
                ClipboardCmd::GuestConnected => {
                    self.copier.guest_gone();
                    self.engine.on_guest_connected()
                }
                ClipboardCmd::GuestDisconnected => {
                    self.copier.guest_gone();
                    self.engine.on_guest_disconnected()
                }
                ClipboardCmd::GuestBytes(data) => self.engine.on_guest_bytes(&data),
                ClipboardCmd::SyncActive(active) => self.engine.on_sync_active_changed(active),
                ClipboardCmd::Reset => {
                    self.copier.guest_gone();
                    self.engine.on_reset()
                }
            };
            self.dispatch_result(bytes, actions);
        }
        self.copy_files();
    }

    fn is_self_owned(&self) -> bool {
        // SAFETY: queries current clipboard owner and sequence number without opening clipboard.
        let owner = unsafe { GetClipboardOwner() };
        let seq = unsafe { GetClipboardSequenceNumber() };
        owner == self.hwnd || self.last_written_seq == Some(seq)
    }

    fn probe_host_clipboard(&mut self) {
        if self.is_self_owned() {
            return;
        }
        let mut formats = Vec::new();
        // SAFETY: IsClipboardFormatAvailable does not require opening the clipboard.
        unsafe {
            if IsClipboardFormatAvailable(u32::from(CF_UNICODETEXT)) != 0 {
                formats.push(CLIPBOARD_UTF8_TEXT);
            }
            let has_image = (self.cf_png != 0 && IsClipboardFormatAvailable(self.cf_png) != 0)
                || IsClipboardFormatAvailable(u32::from(CF_DIBV5)) != 0
                || IsClipboardFormatAvailable(u32::from(CF_DIB)) != 0;
            if has_image {
                formats.push(CLIPBOARD_IMAGE_PNG);
                formats.push(CLIPBOARD_IMAGE_BMP);
            }
        }
        let (bytes, actions) = self.engine.on_host_formats_available(&formats);
        self.dispatch_result(bytes, actions);
    }

    fn on_clipboard_update(&mut self) {
        // SAFETY: returns global monotonic clipboard sequence number.
        let seq = unsafe { GetClipboardSequenceNumber() };
        if self.last_seen_seq == Some(seq) {
            return;
        }
        self.last_seen_seq = Some(seq);
        if self.is_self_owned() {
            return;
        }
        self.probe_host_clipboard();
    }

    fn read_clipboard_bytes(&self, format: u32) -> Option<Vec<u8>> {
        if format == 0 {
            return None;
        }
        // SAFETY: caller holds ClipboardGuard.
        if unsafe { IsClipboardFormatAvailable(format) } == 0 {
            return None;
        }
        // SAFETY: caller holds ClipboardGuard; returned handle is owned by Windows.
        let handle = unsafe { GetClipboardData(format) };
        let locked = GlobalLockGuard::lock(handle)?;
        let bytes = locked.bytes();
        if bytes.len() > MAX_CLIPBOARD_BYTES * 4 {
            return None;
        }
        Some(bytes.to_vec())
    }

    fn read_host_format(&mut self, req_type: u32) {
        let data = open_clipboard_retry(self.hwnd).and_then(|_guard| match req_type {
            CLIPBOARD_UTF8_TEXT => {
                let raw = self.read_clipboard_bytes(u32::from(CF_UNICODETEXT))?;
                let units: Vec<u16> = raw
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|c| u16::from_le_bytes(*c))
                    .take_while(|&u| u != 0)
                    .collect();
                let text = String::from_utf16_lossy(&units);
                Some(host_text_to_guest(&text, self.engine.guest_crlf_only()))
            }
            CLIPBOARD_IMAGE_PNG => {
                if let Some(png) = self.read_clipboard_bytes(self.cf_png)
                    && png.starts_with(&PNG_SIGNATURE)
                    && png.len() <= MAX_CLIPBOARD_BYTES
                {
                    return Some(png);
                }
                if let Some(dib) = self
                    .read_clipboard_bytes(u32::from(CF_DIBV5))
                    .or_else(|| self.read_clipboard_bytes(u32::from(CF_DIB)))
                {
                    return dib_to_png(&dib).ok();
                }
                None
            }
            CLIPBOARD_IMAGE_BMP => {
                if let Some(dib) = self
                    .read_clipboard_bytes(u32::from(CF_DIB))
                    .or_else(|| self.read_clipboard_bytes(u32::from(CF_DIBV5)))
                    && let Ok(bmp) = dib_to_bmp(&dib)
                {
                    return Some(bmp);
                }
                if let Some(png) = self.read_clipboard_bytes(self.cf_png)
                    && png.starts_with(&PNG_SIGNATURE)
                {
                    return png_to_bmp(&png).ok();
                }
                None
            }
            _ => None,
        });
        let (bytes, actions) = self.engine.on_host_data_reply(req_type, data);
        self.dispatch_result(bytes, actions);
    }

    fn write_host_clipboard(&mut self, data: HostClipboardData) {
        let Some(_guard) = open_clipboard_retry(self.hwnd) else {
            tracing::warn!("could not open Windows clipboard to write guest data");
            return;
        };
        // SAFETY: caller holds ClipboardGuard.
        if unsafe { EmptyClipboard() } == 0 {
            tracing::warn!("EmptyClipboard failed");
            return;
        }
        let mut wrote_any = false;
        if let Some(text) = data.text {
            let wide = wide_nul(&text);
            let mut raw = Vec::with_capacity(wide.len() * 2);
            for u in wide {
                raw.extend_from_slice(&u.to_le_bytes());
            }
            match write_hglobal(u32::from(CF_UNICODETEXT), &raw) {
                Ok(()) => wrote_any = true,
                Err(err) => tracing::warn!(%err, "failed writing CF_UNICODETEXT"),
            }
        }
        if let Some(png) = data.png
            && self.cf_png != 0
        {
            match write_hglobal(self.cf_png, &png) {
                Ok(()) => wrote_any = true,
                Err(err) => tracing::warn!(%err, "failed writing PNG clipboard format"),
            }
        }
        if let Some(dib) = data.dib {
            match write_hglobal(u32::from(CF_DIB), &dib) {
                Ok(()) => wrote_any = true,
                Err(err) => tracing::warn!(%err, "failed writing CF_DIB"),
            }
        }
        drop(_guard);
        if wrote_any {
            // SAFETY: reads the sequence number assigned to our clipboard write for echo suppression.
            let seq = unsafe { GetClipboardSequenceNumber() };
            self.last_written_seq = Some(seq);
            self.last_seen_seq = Some(seq);
        }
    }
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_DESTROY {
        // SAFETY: clear pointer before returning and clean up clipboard listener.
        unsafe {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            RemoveClipboardFormatListener(hwnd);
            PostQuitMessage(0);
        }
        return 0;
    }
    if msg == WM_APP_QUIT {
        // SAFETY: destroys only the worker's own message-only window.
        unsafe {
            DestroyWindow(hwnd);
        }
        return 0;
    }
    // SAFETY: GWLP_USERDATA holds a valid *mut WorkerState while the message loop runs.
    let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut WorkerState;
    if !ptr.is_null() && matches!(msg, WM_APP_CMD | WM_CLIPBOARDUPDATE | WM_TIMER) {
        let res = catch_unwind(AssertUnwindSafe(|| {
            // SAFETY: WorkerState lives on worker_loop's stack for the entire message loop.
            let state = unsafe { &mut *ptr };
            match msg {
                WM_APP_CMD => state.handle_commands(),
                WM_CLIPBOARDUPDATE => state.on_clipboard_update(),
                WM_TIMER => state.copy_files(),
                _ => (),
            }
        }));
        if res.is_err() {
            tracing::error!("panic in clipboard window procedure");
            // SAFETY: destroy window so WM_DESTROY unregisters the listener and clears userdata.
            unsafe {
                DestroyWindow(hwnd);
            }
        }
        return 0;
    }
    // SAFETY: forwards unhandled messages to Windows default window procedure.
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

fn create_message_window() -> Result<HWND> {
    let class_name = wide_nul("BlueVmClipboardListener");
    // SAFETY: retrieves the current module handle.
    let hinstance = unsafe { GetModuleHandleW(ptr::null()) };
    let wc = WNDCLASSW {
        lpfnWndProc: Some(wnd_proc),
        hInstance: hinstance,
        lpszClassName: class_name.as_ptr(),
        ..unsafe { std::mem::zeroed() }
    };
    // SAFETY: class_name is NUL-terminated and lives across RegisterClassW.
    if unsafe { RegisterClassW(&wc) } == 0 {
        let err = unsafe { GetLastError() };
        if err != ERROR_CLASS_ALREADY_EXISTS {
            bail!("RegisterClassW failed: Win32 error {err}");
        }
    }
    // SAFETY: creates an invisible message-only window with HWND_MESSAGE parent.
    let hwnd = unsafe {
        CreateWindowExW(
            0,
            class_name.as_ptr(),
            class_name.as_ptr(),
            0,
            0,
            0,
            0,
            0,
            HWND_MESSAGE,
            ptr::null_mut(),
            hinstance,
            ptr::null(),
        )
    };
    if hwnd.is_null() {
        let err = unsafe { GetLastError() };
        bail!("CreateWindowExW failed: Win32 error {err}");
    }
    // SAFETY: registers hwnd for WM_CLIPBOARDUPDATE notifications.
    if unsafe { AddClipboardFormatListener(hwnd) } == 0 {
        let err = unsafe { GetLastError() };
        // SAFETY: destroy window we just created before returning error.
        unsafe {
            DestroyWindow(hwnd);
        }
        bail!("AddClipboardFormatListener failed: Win32 error {err}");
    }
    Ok(hwnd)
}

fn worker_loop(
    mode: ClipboardMode,
    files: FileSession,
    cmd_rx: Receiver<ClipboardCmd>,
    done_tx: Sender<ClipboardDone>,
    wake: Arc<dyn Fn() + Send + Sync>,
    init_tx: mpsc::SyncSender<Result<isize>>,
) {
    let hwnd = match create_message_window() {
        Ok(hwnd) => hwnd,
        Err(err) => {
            let _ = init_tx.send(Err(err));
            return;
        }
    };
    let window = hwnd as isize;
    // SAFETY: the window of this worker, or none once it has ended.
    let wake_worker = Arc::new(move || unsafe {
        PostMessageW(window as HWND, WM_APP_CMD, 0, 0);
    });
    let png_name = wide_nul("PNG");
    // SAFETY: png_name is NUL-terminated static format name.
    let cf_png = unsafe { RegisterClipboardFormatW(png_name.as_ptr()) };
    let mut state = WorkerState {
        hwnd,
        cf_png,
        engine: VdaEngine::new(mode),
        copier: files.copier(wake_worker),
        copying: false,
        cmd_rx,
        done_tx,
        wake,
        last_seen_seq: None,
        last_written_seq: None,
    };
    // SAFETY: state stays pinned on this stack frame until after the message loop exits.
    unsafe {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, (&raw mut state) as isize);
    }
    let _ = init_tx.send(Ok(hwnd as isize));

    let mut msg = MSG::default();
    // SAFETY: standard Win32 message loop for hwnd.
    while unsafe { GetMessageW(&mut msg, ptr::null_mut(), 0, 0) } > 0 {
        unsafe {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    // Ensure GWLP_USERDATA is cleared even if loop exited unexpectedly.
    unsafe {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
    }
}
