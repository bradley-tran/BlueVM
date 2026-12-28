//! Suspends the VM when the user signs out of, shuts down or restarts Windows.
//!
//! Windows ends a program after five seconds if it has no visible window, and
//! the user can close the console. This window is therefore always visible, but
//! stays off screen until the session ends.
use super::*;
use std::{cell::Cell, ptr};
use windows_sys::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, WPARAM},
    Graphics::Gdi::{
        BLACK_BRUSH, BeginPaint, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, CreateFontW,
        DEFAULT_CHARSET, DT_CENTER, DT_END_ELLIPSIS, DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER,
        DeleteObject, DrawTextW, EndPaint, FW_NORMAL, GetStockObject, HBRUSH, InvalidateRect,
        OUT_DEFAULT_PRECIS, PAINTSTRUCT, SelectObject, SetBkMode, SetTextColor, TRANSPARENT,
    },
    System::{
        LibraryLoader::GetModuleHandleW,
        Shutdown::{ShutdownBlockReasonCreate, ShutdownBlockReasonDestroy},
    },
    UI::{
        HiDpi::{
            DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForWindow,
            SetThreadDpiAwarenessContext,
        },
        WindowsAndMessaging::{
            CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GWLP_USERDATA,
            GetClientRect, GetMessageW, GetSystemMetrics, GetWindowLongPtrW, HWND_TOPMOST, MSG,
            PM_REMOVE, PeekMessageW, RegisterClassW, SM_CXSCREEN, SM_CYSCREEN, SWP_NOACTIVATE,
            SetWindowLongPtrW, SetWindowPos, TranslateMessage, WM_ENDSESSION, WM_PAINT,
            WM_QUERYENDSESSION, WNDCLASSW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_POPUP,
            WS_VISIBLE,
        },
    },
};

const OFF_SCREEN: i32 = -32000;
/// Size of the status window at 100% scaling.
const SIZE: (i32, i32) = (460, 96);

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

struct Session {
    name: String,
    shared: Arc<Shared>,
    /// Pumping messages while the VM is saved can deliver `WM_ENDSESSION` again.
    ending: Cell<bool>,
    exit: fn(),
}

impl Session {
    fn status(&self) -> String {
        // Zero until the first part of the state is written.
        match self.shared.display.suspending.load(Ordering::Acquire) {
            0 => format!("Suspending {}…", self.name),
            n => format!("Suspending {}…  {}%", self.name, n - 1),
        }
    }

    fn show(&self, hwnd: HWND) {
        let reason = wide(&format!("Suspending {}", self.name));
        // SAFETY: the window belongs to this thread and the text is NUL-terminated.
        unsafe {
            ShutdownBlockReasonCreate(hwnd, reason.as_ptr());
            let dpi = GetDpiForWindow(hwnd).max(96) as i32;
            let (w, h) = (SIZE.0 * dpi / 96, SIZE.1 * dpi / 96);
            let x = (GetSystemMetrics(SM_CXSCREEN) - w) / 2;
            let y = (GetSystemMetrics(SM_CYSCREEN) - h) / 2;
            SetWindowPos(hwnd, HWND_TOPMOST, x, y, w, h, SWP_NOACTIVATE);
        }
    }

    fn hide(&self, hwnd: HWND) {
        // SAFETY: the window belongs to this thread.
        unsafe {
            ShutdownBlockReasonDestroy(hwnd);
            SetWindowPos(
                hwnd,
                HWND_TOPMOST,
                OFF_SCREEN,
                OFF_SCREEN,
                1,
                1,
                SWP_NOACTIVATE,
            );
        }
    }

    /// Windows can end the process as soon as this returns, but does not always
    /// do so.
    fn suspend(&self, hwnd: HWND) {
        if self.ending.replace(true) {
            return;
        }
        tracing::info!("the Windows session ends, suspending the VM");
        if let Err(error) = self.shared.suspend() {
            tracing::warn!(%error, "the VM has already stopped");
        }
        let mut shown = u32::MAX;
        while !self.shared.done.load(Ordering::Acquire)
            && self.shared.suspending.load(Ordering::Acquire)
        {
            let progress = self.shared.display.suspending.load(Ordering::Acquire);
            if std::mem::replace(&mut shown, progress) != progress {
                // SAFETY: repaints this thread's own window.
                unsafe { InvalidateRect(hwnd, ptr::null(), 1) };
            }
            let mut msg = MSG::default();
            // SAFETY: Windows treats a window that handles no messages as hung.
            unsafe {
                while PeekMessageW(&mut msg, ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
                    TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
            std::thread::sleep(Duration::from_millis(30));
        }
        if self.shared.done.load(Ordering::Acquire) {
            (self.exit)();
        }
        self.ending.set(false);
    }

    fn paint(&self, hwnd: HWND) {
        let mut text = wide(&self.status());
        let face = wide("Segoe UI");
        // SAFETY: all objects are created, used and released in this call.
        unsafe {
            let mut paint = PAINTSTRUCT::default();
            let dc = BeginPaint(hwnd, &mut paint);
            let mut area = Default::default();
            GetClientRect(hwnd, &mut area);
            let font = CreateFontW(
                -(18 * GetDpiForWindow(hwnd).max(96) as i32 / 96),
                0,
                0,
                0,
                FW_NORMAL as i32,
                0,
                0,
                0,
                DEFAULT_CHARSET.into(),
                OUT_DEFAULT_PRECIS.into(),
                CLIP_DEFAULT_PRECIS.into(),
                CLEARTYPE_QUALITY.into(),
                0,
                face.as_ptr(),
            );
            let old = SelectObject(dc, font);
            SetTextColor(dc, 0x00ff_ffff);
            SetBkMode(dc, TRANSPARENT as i32);
            DrawTextW(
                dc,
                text.as_mut_ptr(),
                -1,
                &mut area,
                DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS,
            );
            SelectObject(dc, old);
            DeleteObject(font);
            EndPaint(hwnd, &paint);
        }
    }
}

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // SAFETY: `listen` stores a session that outlives the window.
    let session = unsafe { (GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Session).as_ref() };
    match (msg, session) {
        (WM_QUERYENDSESSION, Some(session)) => {
            // Another program can still cancel, so the VM continues for now.
            session.show(hwnd);
            1
        }
        (WM_ENDSESSION, Some(session)) => {
            if wparam != 0 {
                session.suspend(hwnd);
            }
            session.hide(hwnd);
            0
        }
        (WM_PAINT, Some(session)) => {
            session.paint(hwnd);
            0
        }
        // SAFETY: forwards everything else unchanged.
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

fn create() -> Result<HWND> {
    let class = wide("BlueVmSession");
    // SAFETY: the class name outlives both calls, and the window uses only
    // system resources and this module's own window procedure.
    let hwnd = unsafe {
        SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let instance = GetModuleHandleW(ptr::null());
        RegisterClassW(&WNDCLASSW {
            lpfnWndProc: Some(window_proc),
            hInstance: instance,
            hbrBackground: GetStockObject(BLACK_BRUSH) as HBRUSH,
            lpszClassName: class.as_ptr(),
            ..std::mem::zeroed()
        });
        CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            class.as_ptr(),
            class.as_ptr(),
            WS_POPUP | WS_VISIBLE,
            OFF_SCREEN,
            OFF_SCREEN,
            1,
            1,
            ptr::null_mut(),
            ptr::null_mut(),
            instance,
            ptr::null(),
        )
    };
    ensure!(
        !hwnd.is_null(),
        "create the sign-out window: {}",
        std::io::Error::last_os_error()
    );
    Ok(hwnd)
}

/// Watch for the end of the session until the process exits. If the VM stops
/// because the session ends, `exit` has to end the process.
pub fn listen(name: String, shared: Arc<Shared>, exit: fn()) -> Result<HWND> {
    let (tx, rx) = mpsc::sync_channel(1);
    std::thread::Builder::new()
        .name("bluevm-session".into())
        .spawn(move || {
            let session = Session {
                name,
                shared,
                ending: false.into(),
                exit,
            };
            let hwnd = match create() {
                Ok(hwnd) => hwnd,
                Err(error) => {
                    let _ = tx.send(Err(error));
                    return;
                }
            };
            let mut msg = MSG::default();
            // SAFETY: the session stays in place until its window is destroyed.
            unsafe {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, ptr::from_ref(&session) as isize);
                let _ = tx.send(Ok(hwnd as isize));
                while GetMessageW(&mut msg, ptr::null_mut(), 0, 0) > 0 {
                    TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                DestroyWindow(hwnd);
            }
        })?;
    let hwnd = rx.recv().context("the sign-out thread stopped")??;
    Ok(hwnd as HWND)
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::{
        Foundation::RECT,
        UI::WindowsAndMessaging::{GetWindowRect, IsWindowVisible, SendMessageW},
    };

    #[test]
    fn end_of_session_waits_for_the_saved_state() -> Result<()> {
        let (tx, rx) = mpsc::channel();
        let shared = Arc::new(Shared::sample(tx));
        static EXITS: AtomicU64 = AtomicU64::new(0);
        let exit = || {
            EXITS.fetch_add(1, Ordering::SeqCst);
        };
        let hwnd = listen("Debian".into(), shared.clone(), exit)? as isize;
        let send = move |msg, wparam| {
            // SAFETY: the window lives until the process exits.
            unsafe { SendMessageW(hwnd as HWND, msg, wparam, 0) }
        };
        let on_screen = || {
            let mut area = RECT::default();
            // SAFETY: as above, with a valid rectangle.
            unsafe {
                assert_ne!(IsWindowVisible(hwnd as HWND), 0);
                GetWindowRect(hwnd as HWND, &mut area);
            }
            area.right > 0
        };
        assert!(!on_screen());

        // Another program cancels the sign-out.
        assert_eq!(send(WM_QUERYENDSESSION, 0), 1);
        assert!(on_screen());
        send(WM_ENDSESSION, 0);
        assert!(!on_screen());
        assert!(rx.try_recv().is_err());
        assert!(shared.ready.load(Ordering::Acquire));

        // The reply comes only after the VM has been saved.
        for saved in [false, true] {
            assert_eq!(send(WM_QUERYENDSESSION, 0), 1);
            let end = std::thread::spawn(move || send(WM_ENDSESSION, 1));
            assert!(matches!(
                rx.recv_timeout(Duration::from_secs(5))?,
                Input::Suspend
            ));
            shared.display.suspending.store(43, Ordering::Release);
            std::thread::sleep(Duration::from_millis(200));
            assert!(!end.is_finished() && on_screen());
            assert!(!shared.ready.load(Ordering::Acquire));
            if saved {
                shared.done.store(true, Ordering::Release);
            } else {
                shared.suspending.store(false, Ordering::Release);
            }
            assert_eq!(end.join().unwrap(), 0);
            assert_eq!(EXITS.load(Ordering::SeqCst), u64::from(saved));
        }
        assert!(rx.try_recv().is_err());
        Ok(())
    }
}
