//! Global binds through GNOME's own custom shortcuts.
//!
//! GNOME has no KGlobalAccel, and on its Wayland session the X11 grab in
//! `grab.rs` only sees keys while an X11 window is focused. What works from
//! anywhere is an entry in Settings > Keyboard > Custom Shortcuts that runs
//! `p2p-chat --focus`, so this backend keeps one there: the press comes back
//! through `src/ipc.rs`, not through an `Activation`.
//!
//! The entry stays when the app exits. The same key then starts it, and a
//! restart cannot have the outgoing copy delete what the new one registered.

use std::process::Command;

use super::Backend;
use super::bind::Bind;

const SCHEMA: &str = "org.gnome.settings-daemon.plugins.media-keys";
const LIST_KEY: &str = "custom-keybindings";
const ENTRY_SCHEMA: &str = "org.gnome.settings-daemon.plugins.media-keys.custom-keybinding";
const ENTRY_PATH: &str =
    "/org/gnome/settings-daemon/plugins/media-keys/custom-keybindings/p2p-chat/";

pub struct GnomeBinds;

impl GnomeBinds {
    /// `None` outside a GNOME session, or without the tool that changes its
    /// settings.
    pub fn connect() -> Option<Self> {
        let desktop = std::env::var("XDG_CURRENT_DESKTOP").ok()?;
        if !desktop.split(':').any(|name| name.eq_ignore_ascii_case("GNOME")) {
            return None;
        }
        entries().ok().map(|_| Self)
    }
}

impl Backend for GnomeBinds {
    fn mechanism(&self) -> &'static str {
        "GNOME shortcut"
    }

    fn bind(&mut self, bind: Bind) -> Result<(), String> {
        let exe = std::env::current_exe().map_err(|err| err.to_string())?;
        // Linux adds the suffix once an update has replaced the running file;
        // the new build is under the old name.
        let exe = exe.to_string_lossy();
        let exe = exe.strip_suffix(" (deleted)").unwrap_or(&exe);
        // The command is split the way a shell would split it.
        let command = format!("'{}' --focus", exe.replace('\'', r"'\''"));
        let entry = format!("{ENTRY_SCHEMA}:{ENTRY_PATH}");
        for (key, value) in
            [("name", "CDB Chat"), ("command", &command), ("binding", &bind.gtk_accelerator())]
        {
            gsettings(&["set", &entry, key, &quoted(value)])?;
        }
        let mut entries = entries()?;
        if !entries.iter().any(|path| path == ENTRY_PATH) {
            entries.push(ENTRY_PATH.to_string());
            set_entries(&entries)?;
        }
        Ok(())
    }

    fn unbind(&mut self) {
        // Left untouched if it cannot be read: this list also holds every
        // shortcut the user made.
        let Ok(mut entries) = entries() else { return };
        let before = entries.len();
        entries.retain(|path| path != ENTRY_PATH);
        if entries.len() != before {
            let _ = set_entries(&entries);
        }
    }
}

fn gsettings(args: &[&str]) -> Result<String, String> {
    let output = Command::new("gsettings").args(args).output().map_err(|err| err.to_string())?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).trim().to_string());
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn entries() -> Result<Vec<String>, String> {
    gsettings(&["get", SCHEMA, LIST_KEY]).map(|text| parse_list(&text))
}

fn set_entries(entries: &[String]) -> Result<(), String> {
    gsettings(&["set", SCHEMA, LIST_KEY, &format_list(entries)]).map(|_| ())
}

/// Reads GVariant's `['/a/', '/b/']`, or `@as []` when there is nothing.
/// The items are settings paths, which have no quotes in them.
fn parse_list(text: &str) -> Vec<String> {
    text.split('\'').skip(1).step_by(2).map(str::to_string).collect()
}

fn format_list(entries: &[String]) -> String {
    let items: Vec<String> = entries.iter().map(|path| quoted(path)).collect();
    format!("[{}]", items.join(", "))
}

/// A string as GVariant writes it.
fn quoted(text: &str) -> String {
    format!("'{}'", text.replace('\\', r"\\").replace('\'', r"\'"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_list_of_shortcuts_survives_a_round_trip() {
        assert!(parse_list("@as []\n").is_empty());
        let two = parse_list("['/custom0/', '/custom1/']\n");
        assert_eq!(two, ["/custom0/", "/custom1/"]);
        assert_eq!(format_list(&two), "['/custom0/', '/custom1/']");
        assert_eq!(format_list(&[]), "[]");
        assert_eq!(quoted(r"'/a b/it'\''s' --focus"), r"'\'/a b/it\'\\\'\'s\' --focus'");
    }
}
