//! Window activation through X11.
//!
//! Our window is an X11/XWayland client (see `use_x11_backend` in main.rs),
//! which is also what lets this see the previously active window. A Wayland
//! neighbour has no X11 window to point at, so for that case there is a
//! KDE-specific fallback asking the compositor to activate whatever sits
//! right below us.

use std::sync::{Arc, Mutex};

use x11rb::connection::Connection;
use x11rb::protocol::Event;
use x11rb::protocol::xproto::{
    self, Atom, AtomEnum, ClientMessageEvent, ConnectionExt, EventMask, Window,
};
use x11rb::rust_connection::RustConnection;

/// `_NET_ACTIVE_WINDOW` source indication: "pager", i.e. acting on behalf of
/// the user. Window managers trust it over "application", which is what
/// focus-stealing prevention is there to block.
const SOURCE_PAGER: u32 = 2;

pub struct WindowFocus {
    connection: RustConnection,
    root: Window,
    net_active_window: Atom,
    net_client_list: Atom,
    net_wm_pid: Atom,
    /// Last active window that wasn't ours, so the keyboard can go back
    /// where it came from. `None` when that window isn't an X11 client.
    previous: Mutex<Option<Window>>,
}

impl WindowFocus {
    /// Connects to the X server and starts watching which window is active.
    /// `on_deactivated` runs (on the watcher thread) whenever we stop being
    /// the active window.
    pub fn start(on_deactivated: impl Fn() + Send + 'static) -> Option<Arc<Self>> {
        let (connection, screen) = RustConnection::connect(None).ok()?;
        let root = connection.setup().roots.get(screen)?.root;

        let focus = Arc::new(Self {
            net_active_window: intern(&connection, b"_NET_ACTIVE_WINDOW")?,
            net_client_list: intern(&connection, b"_NET_CLIENT_LIST")?,
            net_wm_pid: intern(&connection, b"_NET_WM_PID")?,
            connection,
            root,
            previous: Mutex::new(None),
        });

        spawn_watcher(focus.clone(), Box::new(on_deactivated))?;
        Some(focus)
    }

    /// Asks the window manager to make our window the active one.
    ///
    /// `timestamp` should be the X timestamp of the user action that led
    /// here (the global shortcut carries one); a stale or missing timestamp
    /// is what makes a window manager flash the task bar entry instead of
    /// raising the window.
    pub fn activate_self(&self, timestamp: u32) {
        if let Some(window) = self.own_window() {
            self.activate(window, timestamp);
        }
    }

    /// Hands the keyboard back to the window that had it before us.
    pub fn activate_previous(&self) {
        let previous = *self.previous.lock().expect("focus lock");
        match previous {
            Some(window) => self.activate(window, x11rb::CURRENT_TIME),
            // The neighbour is a Wayland client, invisible from X11. The
            // fallback talks D-Bus, so keep it off the UI thread.
            None => {
                std::thread::spawn(activate_window_below_via_kwin);
            }
        }
    }

    fn activate(&self, window: Window, timestamp: u32) {
        let event = ClientMessageEvent::new(
            32,
            window,
            self.net_active_window,
            [SOURCE_PAGER, timestamp, 0, 0, 0],
        );
        let _ = self.connection.send_event(
            false,
            self.root,
            EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
            event,
        );
        let _ = self.connection.flush();
    }

    /// Our own top-level window, looked up fresh every time: hiding and
    /// re-showing the window gives us a new one.
    fn own_window(&self) -> Option<Window> {
        let pid = std::process::id();
        for window in self.client_list() {
            if self.window_pid(window) == Some(pid) {
                return Some(window);
            }
        }
        None
    }

    fn client_list(&self) -> Vec<Window> {
        let Ok(cookie) = self.connection.get_property(
            false,
            self.root,
            self.net_client_list,
            AtomEnum::WINDOW,
            0,
            u32::MAX,
        ) else {
            return Vec::new();
        };
        cookie
            .reply()
            .ok()
            .and_then(|reply| reply.value32().map(|values| values.collect()))
            .unwrap_or_default()
    }

    fn window_pid(&self, window: Window) -> Option<u32> {
        self.connection
            .get_property(false, window, self.net_wm_pid, AtomEnum::CARDINAL, 0, 1)
            .ok()?
            .reply()
            .ok()?
            .value32()?
            .next()
    }

    fn active_window(&self) -> Option<Window> {
        let active = self
            .connection
            .get_property(false, self.root, self.net_active_window, AtomEnum::WINDOW, 0, 1)
            .ok()?
            .reply()
            .ok()?
            .value32()?
            .next()?;
        (active != x11rb::NONE).then_some(active)
    }
}

fn intern(connection: &RustConnection, name: &[u8]) -> Option<Atom> {
    Some(connection.intern_atom(false, name).ok()?.reply().ok()?.atom)
}

/// Watches `_NET_ACTIVE_WINDOW` on the root window: that's the window
/// manager's own notion of who has the keyboard, and it changes for Wayland
/// neighbours too (to "nothing", since they have no X11 window).
fn spawn_watcher(focus: Arc<WindowFocus>, on_deactivated: Box<dyn Fn() + Send>) -> Option<()> {
    let (connection, screen) = RustConnection::connect(None).ok()?;
    let root = connection.setup().roots.get(screen)?.root;
    let net_active_window = intern(&connection, b"_NET_ACTIVE_WINDOW")?;

    connection
        .change_window_attributes(
            root,
            &xproto::ChangeWindowAttributesAux::new().event_mask(EventMask::PROPERTY_CHANGE),
        )
        .ok()?
        .check()
        .ok()?;

    std::thread::spawn(move || {
        let mut we_were_active = false;
        while let Ok(event) = connection.wait_for_event() {
            let Event::PropertyNotify(event) = event else {
                continue;
            };
            if event.atom != net_active_window {
                continue;
            }

            let active = focus.active_window();
            let ours = focus.own_window();
            let we_are_active = active.is_some() && active == ours;

            if !we_are_active {
                // Only a managed client is worth remembering. When a
                // Wayland neighbour takes over, the window manager points
                // this at an internal placeholder that is not in the client
                // list and must never be activated - treat that as "no X11
                // window to come back to".
                let previous = active.filter(|window| focus.client_list().contains(window));
                *focus.previous.lock().expect("focus lock") = previous;
                if we_were_active {
                    on_deactivated();
                }
            }
            we_were_active = we_are_active;
        }
    });
    Some(())
}

/// KDE fallback for giving the keyboard to a Wayland neighbour: ask the
/// compositor to activate the topmost window that isn't ours. Does nothing
/// outside KDE, which is fine - there the X11 path above covers it.
#[cfg(target_os = "linux")]
fn activate_window_below_via_kwin() {
    use zbus::blocking::{Connection, Proxy};

    const SCRIPT: &str = r#"
var windows = workspace.stackingOrder;
for (var i = windows.length - 1; i >= 0; i--) {
    var window = windows[i];
    if (!window.normalWindow || window.minimized) continue;
    if (window.resourceClass === "p2p-chat") continue;
    workspace.activeWindow = window;
    break;
}
"#;
    const SCRIPT_NAME: &str = "p2p-chat-return-focus";

    let Some(path) = script_path() else { return };
    if std::fs::write(&path, SCRIPT).is_err() {
        return;
    }
    let Ok(connection) = Connection::session() else { return };
    let Ok(scripting) =
        Proxy::new(&connection, "org.kde.KWin", "/Scripting", "org.kde.kwin.Scripting")
    else {
        return;
    };

    // A script keeps running until unloaded, so replace the previous run
    // rather than piling up copies of it.
    let _ = scripting.call_method("unloadScript", &(SCRIPT_NAME,));
    let path = path.to_string_lossy().to_string();
    if scripting.call_method("loadScript", &(path, SCRIPT_NAME)).is_ok() {
        let _ = scripting.call_method("start", &());
    }
}

#[cfg(target_os = "linux")]
fn script_path() -> Option<std::path::PathBuf> {
    let dir = std::env::var("XDG_RUNTIME_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| std::env::temp_dir());
    Some(dir.join("p2p-chat-return-focus.js"))
}

#[cfg(not(target_os = "linux"))]
fn activate_window_below_via_kwin() {}
