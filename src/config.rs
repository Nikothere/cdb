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
    /// The tag of the role an administrator put on this client, or empty for
    /// none (see `admin::ROLES`).
    ///
    /// Kept so a role outlives a restart, the way a nickname does. Worth
    /// nothing by itself: it is a label this client announces about itself,
    /// and a tag no build knows is drawn as no role at all.
    pub role: String,
    /// What the nickname turns into while somebody points at it. Empty for
    /// nothing.
    pub hidden_nick: String,
    /// What the root allows in each group, as last heard: the topic and the
    /// signed policy (see `admin::Policy`), checked again when read.
    pub group_policies: Vec<(String, String)>,
    pub overlay_opacity: f32,
    pub overlay_bg: u32,
    /// How much of the wallpaper shows through what is laid over it, from 0
    /// to 1. The picture itself is a file beside this one (see
    /// `src/wallpaper.rs`).
    pub wallpaper_visibility: f32,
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
    /// The subset of [`Config::groups`] starred for the chat-tab strip under
    /// the main tabs, in the order the user starred them.
    pub bookmarks: Vec<String>,
    /// Colours the user put on individual authors from the chat's context
    /// menu ("Mark author"), keyed by the lower-cased nickname so the mark
    /// survives the author capitalising their own name differently.
    ///
    /// A list of pairs rather than a map: TOML can only key a table with a
    /// string, and a nickname is user-typed text that may hold anything
    /// (dots above all, which TOML reads as nesting).
    pub author_marks: Vec<(String, u32)>,
    /// Timeouts an administrator has put on people, as last heard: the
    /// node id, when it runs out (Unix milliseconds, `0` meaning "until an
    /// admin lifts it"), and the reason given.
    ///
    /// Written down so that closing the app is not a way out of one, for the
    /// person under it or for the clients enforcing it on everyone else.
    /// A deadline in the past is dropped on the way in.
    ///
    /// A list of triples rather than a map for the same reason
    /// [`Config::author_marks`] is a list of pairs.
    pub admin_timeouts: Vec<(String, i64, String)>,
    /// The certificate appointing this client an administrator, as issued
    /// by the root (see `admin::encode_cert`). Empty for the overwhelming
    /// majority of clients, which are not administrators.
    ///
    /// Opaque, and worth nothing on its own: it is re-checked against the
    /// root's public key every time it is read, so writing one in by hand
    /// appoints nobody.
    pub admin_cert: String,
    /// Administrators heard to have been removed, by hex node id. Kept so a
    /// revocation outlives the restart of the client enforcing it, and
    /// still applies while the revoked certificate would otherwise be valid.
    pub revoked_admins: Vec<String>,
    /// Whether this file has been through the removal of the old built-in
    /// "Global" room.
    ///
    /// Every build that had one wrote it into `groups` as the default, so a
    /// config from one of those carries an entry for a room that no longer
    /// exists. `false` is the cue to drop it - once: a group the user
    /// deliberately names "Global" afterwards is theirs and is left alone.
    pub dropped_legacy_global: bool,
    /// Whether to ask GitHub for a newer build when the app starts (see
    /// `src/update.rs`).
    ///
    /// On by default: a chat client that cannot be updated is one everybody
    /// stays on an old protocol version with. It asks, and says what it
    /// found; it does not install anything unless
    /// [`Config::auto_update_install`] is on too.
    pub auto_update_check: bool,
    /// Whether a newer build found that way is fetched and put in place
    /// without being asked.
    ///
    /// Off by default. It only ever installs a build the root signed (the
    /// signature is checked against the key compiled into this binary), and
    /// it still takes a restart to run it - but replacing the program
    /// somebody is in the middle of using is their decision to make, not a
    /// default.
    pub auto_update_install: bool,
    /// Whether release candidates count as updates. Off by default: a
    /// pre-release is published to be tried deliberately.
    pub update_prerelease: bool,
    /// The interface language: `en`, `ru`, `uk` or `sr` (see `src/i18n.rs`).
    pub language: String,
    /// The release whose "What's new" window has been closed (see
    /// `src/news.rs`). Empty until the first one is.
    pub seen_news: String,
    /// Whether a sound is played when somebody is pinged (see
    /// `src/sound.rs`).
    pub sound_enabled: bool,
    /// Whether anybody's ping is heard, rather than only those naming this
    /// user. 1.7.1 kept the opposite as `sound_only_me` and wrote its default,
    /// `false`, into every config; under a new name that is not read back as
    /// a choice somebody made.
    pub sound_every_ping: bool,
    /// How loud, from 0 to 1.
    pub sound_volume: f32,
    /// Which sound, by its id (see `sound::Sound`).
    pub sound_id: String,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            nickname: "Niko".into(),
            nick_color: 0x64b4ff,
            role: String::new(),
            hidden_nick: String::new(),
            group_policies: Vec::new(),
            overlay_opacity: 0.88,
            overlay_bg: 0x000000,
            wallpaper_visibility: 0.3,
            message_text_size: 15.0,
            hide_timestamps: false,
            always_on_top: true,
            dark_theme: true,
            x11_overlay_mode: true,
            peer_seed: String::new(),
            identity_key: String::new(),
            hotkey_bind: "Alt+C".into(),
            groups: Vec::new(),
            bookmarks: Vec::new(),
            author_marks: Vec::new(),
            admin_timeouts: Vec::new(),
            admin_cert: String::new(),
            revoked_admins: Vec::new(),
            // False, not true: a file written before this field existed has
            // to be read as "not migrated yet", and that is exactly the file
            // the cleanup is for. A fresh config has no groups, so running
            // it there does nothing.
            dropped_legacy_global: false,
            // The honest default for a program that talks to other
            // copies of itself: it asks whether there is a newer one,
            // and installs nothing unless told to.
            auto_update_check: true,
            auto_update_install: false,
            update_prerelease: false,
            language: crate::i18n::ENGLISH.into(),
            seen_news: String::new(),
            sound_enabled: true,
            sound_every_ping: false,
            sound_volume: 0.8,
            sound_id: crate::sound::DEFAULT_ID.into(),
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

/// The folder the config is in, which is also where added sounds go.
pub fn config_dir() -> PathBuf {
    config_path().parent().map(Path::to_path_buf).unwrap_or_default()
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
            sound_only_me = false
        "#;
        let cfg: Config = toml::from_str(text).expect("load partial config");
        assert_eq!(cfg.nickname, "Niko");
        assert_eq!(cfg.nick_color, 255);
        assert!(cfg.identity_key.is_empty());
        assert!(cfg.groups.is_empty());
        assert!(cfg.bookmarks.is_empty());
        assert!(cfg.author_marks.is_empty());
        // Untouched fields keep their defaults.
        assert_eq!(cfg.hotkey_bind, Config::default().hotkey_bind);
        // Including the ones added since that file was written: a config
        // from an older build has no update settings in it, and the point of
        // the updater is that those clients above all start checking.
        assert!(cfg.auto_update_check);
        assert!(!cfg.auto_update_install);
        assert_eq!(cfg.language, "en");
        assert!(cfg.sound_enabled);
        assert!(!cfg.sound_every_ping);
        assert_eq!(cfg.sound_id, crate::sound::DEFAULT_ID);
    }

    #[test]
    fn a_round_trip_preserves_the_identity_key() {
        let mut cfg = Config::default();
        cfg.identity_key = "ab".repeat(32);
        cfg.groups = vec!["Dev".into(), "Raid".into()];
        cfg.bookmarks = vec!["Raid".into()];
        // A nickname TOML would otherwise read as a nested table, which is
        // why the marks are pairs and not a map.
        cfg.author_marks = vec![("mr. x".into(), 0xe57373), ("niko".into(), 0x64b5f6)];
        let text = toml::to_string_pretty(&cfg).expect("serialize");
        let back: Config = toml::from_str(&text).expect("deserialize");
        assert_eq!(back.identity_key, cfg.identity_key);
        assert_eq!(back.groups, cfg.groups);
        assert_eq!(back.bookmarks, cfg.bookmarks);
        assert_eq!(back.author_marks, cfg.author_marks);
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

