//! Global binds by grabbing the key directly: `RegisterHotKey` on Windows,
//! `XGrabKey` on X11.
//!
//! This is the fallback for everything that isn't a KDE session. Note its
//! limit on Linux: the grab lives in the X server, so inside a Wayland
//! session it only ever sees keys while an X11/XWayland window has focus.

use std::time::{Duration, Instant};

use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState, hotkey::HotKey};

use super::bind::Bind;
use super::{Activation, Backend};

/// Minimum gap between two activations, so holding the key down doesn't
/// re-trigger on every auto-repeat (see `repeat` below).
const DEBOUNCE: Duration = Duration::from_millis(400);

pub struct GrabBinds {
    manager: GlobalHotKeyManager,
    current: Option<HotKey>,
}

impl GrabBinds {
    pub fn new(on_activate: Activation) -> Option<Self> {
        let manager = GlobalHotKeyManager::new().ok()?;

        std::thread::spawn(move || {
            let receiver = GlobalHotKeyEvent::receiver();
            let mut last_fired: Option<Instant> = None;
            while let Ok(event) = receiver.recv() {
                if event.state() != HotKeyState::Pressed {
                    continue;
                }
                if last_fired.is_some_and(|t| t.elapsed() < DEBOUNCE) {
                    continue;
                }
                last_fired = Some(Instant::now());
                // This mechanism reports no timestamp of its own.
                on_activate(0);
            }
        });

        Some(Self { manager, current: None })
    }
}

impl Backend for GrabBinds {
    fn mechanism(&self) -> &'static str {
        if cfg!(target_os = "windows") { "system hotkey" } else { "X11 key grab" }
    }

    fn bind(&mut self, bind: Bind) -> Result<(), String> {
        let mut hotkey = bind.to_global_hotkey().ok_or(tr!("this key can't be grabbed", "эту клавишу нельзя перехватить", "цю клавішу не можна перехопити", "ovaj taster nije moguće presresti"))?;
        // Register as repeating: the backend otherwise re-arms the hotkey
        // only when it sees the matching key *release*, and raising our
        // window right after the press means that release is delivered
        // somewhere else - leaving the hotkey stuck as "still held" and dead
        // for the rest of the session. DEBOUNCE handles the repeats.
        hotkey.repeat = true;

        self.unbind();
        self.manager.register(hotkey).map_err(|err| err.to_string())?;
        self.current = Some(hotkey);
        Ok(())
    }

    fn unbind(&mut self) {
        if let Some(old) = self.current.take() {
            let _ = self.manager.unregister(old);
        }
    }
}
