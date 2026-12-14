//! Persists everything on the Settings tab to a TOML file, so it survives
//! between runs instead of resetting to the hardcoded defaults every time.
//!
//! The file also holds this node's private key, which is why it is written
//! with owner-only permissions through a temporary file.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub nickname: String,
    pub nick_color: u32,
    pub overlay_opacity: f32,
    pub overlay_bg: u32,
    pub message_text_size: f32,
    pub hide_timestamps: bool,
    pub always_on_top: bool,
    pub dark_theme: bool,
    pub x11_overlay_mode: bool,
    /// Optional user-chosen seed for the node identity. Empty means "use
    /// [`Config::identity_key`]".
    pub peer_seed: String,
    /// This node's private key, hex-encoded.
    ///
    /// Generated from the OS CSPRNG on first run and kept from then on: it is
    /// what makes a Peer ID stable, so friends' contact entries keep working
    /// across restarts.
    ///
    /// Treat this file as a secret. It is written `0600` on Unix.
    pub identity_key: String,
    pub hotkey_bind: String,
    /// Rooms shown in the Groups tab, so the list is still there next launch.
    pub groups: Vec<String>,
    /// Whether this file has been through the removal of the old built-in
    /// "Global" room.
    ///
    /// Every build that had one wrote it into `groups` as the default, so a
    /// config from one of those carries an entry for a room that no longer
    /// exists. `false` is the cue to drop it - once: a group the user
    /// deliberately names "Global" afterwards is theirs and is left alone.
    pub dropped_legacy_global: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            nickname: "Niko".into(),
            nick_color: 0x64b4ff,
            overlay_opacity: 0.88,
            overlay_bg: 0x000000,
            message_text_size: 15.0,
            hide_timestamps: false,
            always_on_top: true,
            dark_theme: true,
            x11_overlay_mode: true,
            peer_seed: String::new(),
            identity_key: String::new(),
            hotkey_bind: "Alt+C".into(),
            groups: Vec::new(),
            // False, not true: a file written before this field existed has
            // to be read as "not migrated yet", and that is exactly the file
            // the cleanup is for. A fresh config has no groups, so running
            // it there does nothing.
            dropped_legacy_global: false,
        }
    }
}

fn config_path() -> PathBuf {
    #[cfg(target_os = "windows")]
    if let Ok(appdata) = std::env::var("APPDATA") {
        return PathBuf::from(appdata).join("p2p-chat").join("config.toml");
    }
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
        return PathBuf::from(xdg).join("p2p-chat").join("config.toml");
    }
    if let Ok(home) = std::env::var("HOME") {
        return PathBuf::from(home).join(".config").join("p2p-chat").join("config.toml");
    }
    PathBuf::from("p2p-chat-config.toml")
}

/// Restricts a file holding private key material to its owner.
#[cfg(unix)]
fn restrict(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
}

#[cfg(not(unix))]
fn restrict(_path: &Path) {}

#[cfg(unix)]
fn restrict_dir(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700));
}

#[cfg(not(unix))]
fn restrict_dir(_path: &Path) {}

impl Config {
    pub fn load() -> Self {
        std::fs::read_to_string(config_path())
            .ok()
            .and_then(|text| toml::from_str(&text).ok())
            .unwrap_or_default()
    }

    pub fn save(&self) {
        let path = config_path();
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
            restrict_dir(parent);
        }
        let Ok(text) = toml::to_string_pretty(self) else { return };

        // Write to a sibling file and rename it into place, so an interrupted
        // save cannot leave a truncated config - which, now that the file
        // carries the identity key, would mean losing the Peer ID. The
        // permissions are set before the content goes in, so the key is never
        // briefly world-readable.
        let tmp = path.with_extension("toml.tmp");
        if std::fs::write(&tmp, "").is_err() {
            return;
        }
        restrict(&tmp);
        if std::fs::write(&tmp, text).is_err() {
            let _ = std::fs::remove_file(&tmp);
            return;
        }
        if std::fs::rename(&tmp, &path).is_err() {
            let _ = std::fs::remove_file(&tmp);
            return;
        }
        restrict(&path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_and_missing_fields_fall_back_to_defaults() {
        // A config written by an older build (no identity key, no groups)
        // must still load, and a newer one's extra keys must not break it.
        let text = r#"
            nickname = "Niko"
            nick_color = 255
            something_from_the_future = true
        "#;
        let cfg: Config = toml::from_str(text).expect("load partial config");
        assert_eq!(cfg.nickname, "Niko");
        assert_eq!(cfg.nick_color, 255);
        assert!(cfg.identity_key.is_empty());
        assert!(cfg.groups.is_empty());
        // Untouched fields keep their defaults.
        assert_eq!(cfg.hotkey_bind, Config::default().hotkey_bind);
    }

    #[test]
    fn a_round_trip_preserves_the_identity_key() {
        let mut cfg = Config::default();
        cfg.identity_key = "ab".repeat(32);
        cfg.groups = vec!["Dev".into(), "Raid".into()];
        let text = toml::to_string_pretty(&cfg).expect("serialize");
        let back: Config = toml::from_str(&text).expect("deserialize");
        assert_eq!(back.identity_key, cfg.identity_key);
        assert_eq!(back.groups, cfg.groups);
    }

    #[cfg(unix)]
    #[test]
    fn the_saved_config_is_not_readable_by_other_users() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!("p2p-chat-cfg-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("config.toml");

        std::fs::write(&path, "nickname = \"x\"").expect("write");
        restrict(&path);
        let mode = std::fs::metadata(&path).expect("stat").permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "config holds a private key");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
