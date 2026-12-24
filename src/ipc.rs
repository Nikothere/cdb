//! A tiny single-instance channel used to raise/focus an already running
//! window from outside the process.
//!
//! The OS-level global hotkey (see `src/keybind/grab.rs`) only works where
//! the platform allows grabbing keys globally: Windows and X11. On Wayland
//! the compositor owns the keyboard, so the reliable route is to let the
//! compositor's own shortcut run `p2p-chat --focus`, which hands the request
//! to the running instance through this channel instead of starting a second
//! copy of the app.

/// Signals a running instance to raise its window. Returns `true` if one
/// answered (and therefore this process has nothing left to do).
#[cfg(unix)]
pub fn signal_existing_instance() -> bool {
    use std::io::Write;
    use std::os::unix::net::UnixStream;

    let Some(path) = socket_path() else { return false };
    match UnixStream::connect(path) {
        Ok(mut stream) => stream.write_all(b"focus\n").is_ok(),
        Err(_) => false,
    }
}

/// Listens for `--focus` requests from other processes and runs `on_focus`
/// (on a background thread) for each one. Silently does nothing if the
/// socket can't be created, so a sandboxed run still starts normally.
///
/// The socket is claimed on that thread rather than here, and claimed with a
/// few retries, because of the one case where it is briefly held by somebody
/// on their way out: a restart - after an update, above all - hands the
/// socket from one copy of the app to the next. Waiting a couple of seconds
/// for it is the difference between the new copy having a working compositor
/// hotkey and silently not having one until the launch after.
#[cfg(unix)]
pub fn start_focus_listener(on_focus: impl Fn() + Send + 'static) {
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixListener;

    let Some(path) = socket_path() else { return };

    std::thread::spawn(move || {
        let mut listener = None;
        for attempt in 0..CLAIM_ATTEMPTS {
            if attempt > 0 {
                std::thread::sleep(CLAIM_RETRY_DELAY);
            }
            // A socket left behind by a crashed instance would block
            // binding. Only remove it once we know nobody is listening on
            // it - and never while somebody still answers, which is what
            // makes a genuine second instance give up instead of stealing
            // the first one's hotkey.
            if signal_existing_instance() {
                continue;
            }
            let _ = std::fs::remove_file(&path);
            if let Ok(bound) = UnixListener::bind(&path) {
                listener = Some(bound);
                break;
            }
        }
        let Some(listener) = listener else { return };
        // Anyone who can connect can pop this window to the foreground and
        // steal the keystrokes that follow, so keep it to this user.
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));

        for stream in listener.incoming() {
            if stream.is_ok() {
                on_focus();
            }
        }
    });
}

/// How many times claiming the socket is attempted, and how long apart. Two
/// and a half seconds in all, which covers the shutdown grace the outgoing
/// instance takes to leave its room (`SHUTDOWN_GRACE` in `src/main.rs`).
#[cfg(unix)]
const CLAIM_ATTEMPTS: u32 = 10;
#[cfg(unix)]
const CLAIM_RETRY_DELAY: std::time::Duration = std::time::Duration::from_millis(250);

/// Where the focus socket lives.
///
/// `XDG_RUNTIME_DIR` is a per-user directory the system already protects.
/// There is deliberately no fall back to the shared temporary directory:
/// there, any local user could pre-create the path, bind it first, or
/// connect to ours and raise the window at will. Without a private directory
/// the feature simply stays off.
#[cfg(unix)]
fn socket_path() -> Option<std::path::PathBuf> {
    let dir = std::path::PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR")?);
    if !dir.is_dir() {
        return None;
    }
    Some(dir.join("p2p-chat-focus.sock"))
}

#[cfg(not(unix))]
pub fn signal_existing_instance() -> bool {
    false
}

#[cfg(not(unix))]
pub fn start_focus_listener(_on_focus: impl Fn() + Send + 'static) {}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn the_socket_never_lands_in_a_shared_directory() {
        // Guards the fallback this module used to have: `std::env::temp_dir()`
        // is world-writable, which makes the path squattable.
        let path = socket_path();
        if let Some(path) = &path {
            let dir = path.parent().expect("socket has a parent");
            assert_ne!(dir, std::env::temp_dir(), "{path:?} is in the shared temp dir");
        }
        // And with no runtime directory at all, there is no socket rather
        // than an unsafe one.
        let saved = std::env::var_os("XDG_RUNTIME_DIR");
        // SAFETY: single-threaded test, and the variable is restored below.
        unsafe { std::env::remove_var("XDG_RUNTIME_DIR") };
        assert!(socket_path().is_none());
        if let Some(saved) = saved {
            unsafe { std::env::set_var("XDG_RUNTIME_DIR", saved) };
        }
    }
}
