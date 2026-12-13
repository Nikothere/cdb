//! Window activation on Windows.
//!
//! `ShowWindow` alone doesn't bring a background process to the front:
//! Windows only lets the foreground change when the process has earned the
//! right to do so. Receiving a registered global hotkey is one of the ways a
//! process earns it, which is exactly our case - so the bind handler can
//! call `SetForegroundWindow` and have it work, while a plain "show the
//! window" does nothing visible except a flashing task bar button.

use std::sync::{Arc, Mutex};

use windows_sys::Win32::Foundation::{BOOL, HWND, LPARAM, TRUE, FALSE};
use windows_sys::Win32::System::Threading::GetCurrentProcessId;
use windows_sys::Win32::UI::Accessibility::{SetWinEventHook, HWINEVENTHOOK};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, EnumWindows, GetMessageW, GetWindowThreadProcessId, IsIconic,
    IsWindowVisible, SetForegroundWindow, ShowWindow, EVENT_SYSTEM_FOREGROUND, MSG,
    SW_RESTORE, WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS,
};

/// Set once, read from the foreground hook's callback (which Windows calls
/// on our hook thread, with no way to pass state through).
static STATE: Mutex<Option<HookState>> = Mutex::new(None);

struct HookState {
    previous: Option<HWND>,
    on_deactivated: Box<dyn Fn() + Send>,
}

// A window handle is just an opaque id; the hook thread only ever hands it
// back to the window manager.
unsafe impl Send for HookState {}

pub struct WindowFocus;

impl WindowFocus {
    /// Starts watching which window is in the foreground. `on_deactivated`
    /// runs whenever that stops being one of ours.
    pub fn start(on_deactivated: impl Fn() + Send + 'static) -> Option<Arc<Self>> {
        *STATE.lock().ok()? =
            Some(HookState { previous: None, on_deactivated: Box::new(on_deactivated) });

        // The hook needs a thread with a message loop of its own; the UI
        // thread's loop belongs to the window toolkit.
        std::thread::spawn(|| unsafe {
            let hook = SetWinEventHook(
                EVENT_SYSTEM_FOREGROUND,
                EVENT_SYSTEM_FOREGROUND,
                std::ptr::null_mut(),
                Some(foreground_changed),
                0,
                0,
                WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
            );
            if hook.is_null() {
                return;
            }
            let mut message: MSG = std::mem::zeroed();
            while GetMessageW(&mut message, std::ptr::null_mut(), 0, 0) > 0 {
                DispatchMessageW(&message);
            }
        });

        Some(Arc::new(Self))
    }

    /// Brings our window to the front and gives it the keyboard.
    pub fn activate_self(&self, _timestamp: u32) {
        let Some(window) = own_window() else { return };
        unsafe {
            if IsIconic(window) == TRUE {
                ShowWindow(window, SW_RESTORE);
            }
            SetForegroundWindow(window);
        }
    }

    /// Hands the keyboard back to the window that had it before us.
    pub fn activate_previous(&self) {
        let previous = STATE.lock().ok().and_then(|state| {
            state.as_ref().and_then(|state| state.previous)
        });
        if let Some(window) = previous {
            unsafe {
                SetForegroundWindow(window);
            }
        }
    }
}

/// Called by Windows whenever the foreground window changes. The hook is
/// registered with `WINEVENT_SKIPOWNPROCESS`, so every call here means some
/// *other* window took over.
unsafe extern "system" fn foreground_changed(
    _hook: HWINEVENTHOOK,
    _event: u32,
    window: HWND,
    _object_id: i32,
    _child_id: i32,
    _thread: u32,
    _time: u32,
) {
    let Ok(mut state) = STATE.lock() else { return };
    let Some(state) = state.as_mut() else { return };
    if !window.is_null() {
        state.previous = Some(window);
    }
    (state.on_deactivated)();
}

/// Our own top-level window, found by process id - the same approach the X11
/// side uses, and it survives the window being hidden and shown again.
fn own_window() -> Option<HWND> {
    let mut found: HWND = std::ptr::null_mut();
    unsafe {
        EnumWindows(Some(collect_own_window), &mut found as *mut HWND as LPARAM);
    }
    (!found.is_null()).then_some(found)
}

unsafe extern "system" fn collect_own_window(window: HWND, out: LPARAM) -> BOOL {
    unsafe {
        if IsWindowVisible(window) != TRUE {
            return TRUE;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(window, &mut pid);
        if pid != GetCurrentProcessId() {
            return TRUE;
        }
        *(out as *mut HWND) = window;
    }
    // Found it; stop enumerating.
    FALSE
}
