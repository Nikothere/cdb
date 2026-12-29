//! Global binds through KDE's shortcut service (KGlobalAccel).
//!
//! On a Wayland session the compositor owns the keyboard: an application
//! cannot grab a key for itself, which is why the X11 grab in `grab.rs` only
//! ever fired while an X11 window happened to be focused. KWin does the
//! grabbing instead, and hands the press back over D-Bus - that's what this
//! backend uses, so the bind works no matter which application is in front.
//!
//! The registered bind also shows up in System Settings > Shortcuts, where
//! it can be inspected or changed like any other KDE shortcut.

use zbus::blocking::{Connection, Proxy};
use zbus::names::BusName;
use zbus::zvariant::OwnedObjectPath;

use super::bind::Bind;
use super::{Activation, Backend};

const SERVICE: &str = "org.kde.kglobalaccel";
const ROOT_PATH: &str = "/kglobalaccel";
const ROOT_IFACE: &str = "org.kde.KGlobalAccel";
const COMPONENT_IFACE: &str = "org.kde.kglobalaccel.Component";

/// Our entry in System Settings > Shortcuts.
const COMPONENT: &str = "p2p-chat";
const COMPONENT_FRIENDLY: &str = "CDB Chat";
const ACTION: &str = "focus-chat";
const ACTION_FRIENDLY: &str = "Jump to the chat window";

/// Flags for `setShortcut`, matching `KGlobalAccel::MatchType`:
///
/// - `SetPresent` (2) is what actually arms the shortcut. Without it the
///   service happily stores the key and lists it, but the component stays
///   inactive and the compositor never grabs the key - the bind then only
///   fires when something invokes the action over D-Bus, never from the
///   keyboard.
/// - `NoAutoloading` (4) makes the key we pass win over whatever is stored
///   in kglobalaccelrc, so the app's own setting is the source of truth.
const SET_PRESENT: u32 = 2;
const NO_AUTOLOADING: u32 = 4;
const SET_FLAGS: u32 = SET_PRESENT | NO_AUTOLOADING;

/// Describes one registered global shortcut, as returned by
/// `getGlobalShortcutsByKey`: (action, action friendly, component, component
/// friendly, context, context friendly, keys, default keys).
type ShortcutInfo = (String, String, String, String, String, String, Vec<i32>, Vec<i32>);

pub struct KdeBinds {
    connection: Connection,
    component_path: OwnedObjectPath,
    bound: bool,
}

impl KdeBinds {
    /// Connects to the session bus and registers our action, returning `None`
    /// if KGlobalAccel isn't there (any non-KDE session).
    pub fn connect(on_activate: Activation) -> Option<Self> {
        let connection = Connection::session().ok()?;
        if !service_is_running(&connection) {
            return None;
        }

        let root = root_proxy(&connection).ok()?;
        root.call_method("doRegister", &(action_id(),)).ok()?;

        // The service derives the component's object path from its name, so
        // ask for it rather than guessing.
        let path: OwnedObjectPath =
            root.call_method("getComponent", &(COMPONENT,)).ok()?.body().deserialize().ok()?;
        drop(root);

        spawn_listener(connection.clone(), path.clone(), on_activate)?;

        Some(Self { connection, component_path: path, bound: false })
    }

    /// Whether the service has our component armed, i.e. whether the
    /// compositor is really watching for the key.
    fn component_is_active(&self) -> bool {
        let Ok(component) = Proxy::new_owned(
            self.connection.clone(),
            SERVICE.to_string(),
            self.component_path.clone(),
            COMPONENT_IFACE.to_string(),
        ) else {
            return false;
        };
        component
            .call_method("isActive", &())
            .ok()
            .and_then(|reply| reply.body().deserialize::<bool>().ok())
            .unwrap_or(false)
    }

    fn root(&self) -> Result<Proxy<'static>, String> {
        // Owned (rather than borrowing `self.connection`), so a call can
        // happen while `&mut self` is held.
        root_proxy_owned(self.connection.clone()).map_err(|err| err.to_string())
    }
}

impl Backend for KdeBinds {
    fn mechanism(&self) -> &'static str {
        "KDE global shortcut"
    }

    fn bind(&mut self, bind: Bind) -> Result<(), String> {
        let root = self.root()?;
        let keys = vec![bind.qt_code()];

        let assigned: Vec<i32> = root
            .call_method("setShortcut", &(action_id(), keys.clone(), SET_FLAGS))
            .map_err(|err| err.to_string())?
            .body()
            .deserialize()
            .map_err(|err| err.to_string())?;
        self.bound = true;

        if assigned == keys {
            // The service stores a shortcut even when it refuses to arm it,
            // so confirm the component really went live rather than
            // reporting a bind that will never fire.
            return match self.component_is_active() {
                true => Ok(()),
                false => Err(tr!("the desktop registered the key but did not arm it",
                    "система приняла сочетание, но не включила его",
                    "система прийняла сполучення, але не ввімкнула його",
                    "okruženje je registrovalo taster, ali ga nije uključilo").into()),
            };
        }
        // KGlobalAccel refused the key, which in practice means something
        // else already owns it. Name the culprit if we can.
        Err(match holder_of(&root, bind.qt_code()) {
            Some(owner) => tr!("already used by {owner}", "уже занято: {owner}", "вже зайнято: {owner}", "već koristi {owner}"),
            None => tr!("already used by another application", "уже занято другим приложением", "вже зайнято іншим застосунком", "već koristi druga aplikacija").into(),
        })
    }

    fn unbind(&mut self) {
        if !self.bound {
            return;
        }
        if let Ok(root) = self.root() {
            let _ = root.call_method("setShortcut", &(action_id(), Vec::<i32>::new(), NO_AUTOLOADING));
            let _ = root.call_method("setInactive", &(action_id(),));
        }
        self.bound = false;
    }
}

impl Drop for KdeBinds {
    fn drop(&mut self) {
        self.unbind();
        if let Ok(root) = self.root() {
            let _ = root.call_method("unRegister", &(action_id(),));
        }
    }
}

/// `[component, action, component friendly name, action friendly name]`, the
/// identifier shape every KGlobalAccel call takes.
fn action_id() -> Vec<String> {
    vec![
        COMPONENT.to_string(),
        ACTION.to_string(),
        COMPONENT_FRIENDLY.to_string(),
        ACTION_FRIENDLY.to_string(),
    ]
}

fn root_proxy(connection: &Connection) -> zbus::Result<Proxy<'_>> {
    Proxy::new(connection, SERVICE, ROOT_PATH, ROOT_IFACE)
}

fn root_proxy_owned(connection: Connection) -> zbus::Result<Proxy<'static>> {
    Proxy::new_owned(connection, SERVICE.to_string(), ROOT_PATH.to_string(), ROOT_IFACE.to_string())
}

fn service_is_running(connection: &Connection) -> bool {
    let Ok(dbus) = Proxy::new(
        connection,
        "org.freedesktop.DBus",
        "/org/freedesktop/DBus",
        "org.freedesktop.DBus",
    ) else {
        return false;
    };
    let Ok(name) = BusName::try_from(SERVICE) else {
        return false;
    };
    dbus.call_method("NameHasOwner", &(name,))
        .ok()
        .and_then(|reply| reply.body().deserialize::<bool>().ok())
        .unwrap_or(false)
}

/// Friendly name of whoever currently holds `key`, ignoring our own action.
fn holder_of(root: &Proxy<'_>, key: i32) -> Option<String> {
    let holders: Vec<ShortcutInfo> =
        root.call_method("getGlobalShortcutsByKey", &(key,)).ok()?.body().deserialize().ok()?;
    holders
        .into_iter()
        .find(|info| info.2 != COMPONENT)
        .map(|info| if info.3.is_empty() { info.2 } else { info.3 })
}

/// Listens for the service telling us our bind was pressed. Runs on its own
/// thread for the lifetime of the process.
fn spawn_listener(
    connection: Connection,
    path: OwnedObjectPath,
    on_activate: Activation,
) -> Option<()> {
    let component: Proxy<'static> =
        Proxy::new_owned(connection, SERVICE.to_string(), path, COMPONENT_IFACE.to_string()).ok()?;
    let mut presses = component.receive_signal("globalShortcutPressed").ok()?;

    std::thread::spawn(move || {
        // Keep the proxy alive alongside its signal stream.
        let _component = component;
        while let Some(message) = presses.next() {
            let Ok((_, action, timestamp)) = message.body().deserialize::<(String, String, i64)>()
            else {
                continue;
            };
            if action == ACTION {
                on_activate(timestamp as u32);
            }
        }
    });
    Some(())
}
