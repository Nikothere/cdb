//! The bind itself: a set of modifiers plus one key, independent of any
//! platform API.
//!
//! One model, four representations:
//! - what the user sees and what's stored in the config (`Display` / `parse`),
//! - Qt key codes, for KDE's global-shortcut service (`qt_code`),
//! - GTK accelerators, for GNOME's custom shortcuts (`gtk_accelerator`),
//! - W3C key codes, for the X11/Windows key grab (`w3c_code`).

use std::fmt;

/// Qt key encoding, read by the KDE backend. Compiled everywhere so the
/// tests cover it on any host.
mod qt {
    #![cfg_attr(not(target_os = "linux"), allow(dead_code))]

    /// `Qt::KeyboardModifier` bits.
    pub const SHIFT: i32 = 0x0200_0000;
    pub const CONTROL: i32 = 0x0400_0000;
    pub const ALT: i32 = 0x0800_0000;
    pub const META: i32 = 0x1000_0000;
    /// Qt's non-character keys all live in this block (`Qt::Key_Escape`
    /// and up).
    pub const SPECIAL: i32 = 0x0100_0000;
}

/// Punctuation keys we accept, with their W3C code names. Characters are
/// matched as produced on a US layout.
const PUNCTUATION: &[(char, &str)] = &[
    ('`', "Backquote"),
    ('-', "Minus"),
    ('=', "Equal"),
    ('[', "BracketLeft"),
    (']', "BracketRight"),
    ('\\', "Backslash"),
    (';', "Semicolon"),
    ('\'', "Quote"),
    (',', "Comma"),
    ('.', "Period"),
    ('/', "Slash"),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Key {
    /// Uppercase `A`-`Z`.
    Letter(char),
    /// `0`-`9`.
    Digit(char),
    /// One of [`PUNCTUATION`].
    Punct(char),
    /// `F1` - `F24`.
    Function(u8),
    Space,
    Enter,
    Tab,
    Escape,
    Backspace,
    Delete,
    Insert,
    Home,
    End,
    PageUp,
    PageDown,
    Up,
    Down,
    Left,
    Right,
}

impl Key {
    /// Name used in the UI, in the config file and in `parse`.
    pub fn name(self) -> String {
        match self {
            Key::Letter(c) | Key::Digit(c) | Key::Punct(c) => c.to_string(),
            Key::Function(n) => format!("F{n}"),
            Key::Space => "Space".into(),
            Key::Enter => "Enter".into(),
            Key::Tab => "Tab".into(),
            Key::Escape => "Escape".into(),
            Key::Backspace => "Backspace".into(),
            Key::Delete => "Delete".into(),
            Key::Insert => "Insert".into(),
            Key::Home => "Home".into(),
            Key::End => "End".into(),
            Key::PageUp => "PageUp".into(),
            Key::PageDown => "PageDown".into(),
            Key::Up => "Up".into(),
            Key::Down => "Down".into(),
            Key::Left => "Left".into(),
            Key::Right => "Right".into(),
        }
    }

    fn parse(token: &str) -> Option<Self> {
        let token = token.trim();
        if token.is_empty() {
            return None;
        }
        let upper = token.to_ascii_uppercase();

        if let Some(digits) = upper.strip_prefix('F') {
            if let Ok(n) = digits.parse::<u8>() {
                return (1..=24).contains(&n).then_some(Key::Function(n));
            }
        }

        let named = match upper.as_str() {
            "SPACE" => Some(Key::Space),
            "ENTER" | "RETURN" => Some(Key::Enter),
            "TAB" => Some(Key::Tab),
            "ESCAPE" | "ESC" => Some(Key::Escape),
            "BACKSPACE" => Some(Key::Backspace),
            "DELETE" | "DEL" => Some(Key::Delete),
            "INSERT" | "INS" => Some(Key::Insert),
            "HOME" => Some(Key::Home),
            "END" => Some(Key::End),
            "PAGEUP" => Some(Key::PageUp),
            "PAGEDOWN" => Some(Key::PageDown),
            "UP" | "ARROWUP" => Some(Key::Up),
            "DOWN" | "ARROWDOWN" => Some(Key::Down),
            "LEFT" | "ARROWLEFT" => Some(Key::Left),
            "RIGHT" | "ARROWRIGHT" => Some(Key::Right),
            _ => None,
        };
        if named.is_some() {
            return named;
        }

        let mut chars = upper.chars();
        let (first, rest) = (chars.next()?, chars.next());
        if rest.is_some() {
            return None;
        }
        Self::from_char(first)
    }

    /// Builds a key from the character a key produces (already unshifted and
    /// mapped to the latin layout by [`Bind::from_key_event`]).
    fn from_char(c: char) -> Option<Self> {
        if c.is_ascii_alphabetic() {
            return Some(Key::Letter(c.to_ascii_uppercase()));
        }
        if c.is_ascii_digit() {
            return Some(Key::Digit(c));
        }
        PUNCTUATION.iter().find(|(p, _)| *p == c).map(|(p, _)| Key::Punct(*p))
    }

    /// `Qt::Key_*` value, for KDE's global-shortcut service.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    fn qt_code(self) -> i32 {
        match self {
            Key::Letter(c) | Key::Digit(c) | Key::Punct(c) => c as i32,
            // Qt::Key_F1 is the start of a contiguous F-key block.
            Key::Function(n) => qt::SPECIAL + 0x30 + (n as i32 - 1),
            Key::Space => 0x20,
            Key::Escape => qt::SPECIAL,
            Key::Tab => qt::SPECIAL + 0x01,
            Key::Backspace => qt::SPECIAL + 0x03,
            Key::Enter => qt::SPECIAL + 0x04,
            Key::Insert => qt::SPECIAL + 0x06,
            Key::Delete => qt::SPECIAL + 0x07,
            Key::Home => qt::SPECIAL + 0x10,
            Key::End => qt::SPECIAL + 0x11,
            Key::Left => qt::SPECIAL + 0x12,
            Key::Up => qt::SPECIAL + 0x13,
            Key::Right => qt::SPECIAL + 0x14,
            Key::Down => qt::SPECIAL + 0x15,
            Key::PageUp => qt::SPECIAL + 0x16,
            Key::PageDown => qt::SPECIAL + 0x17,
        }
    }

    /// X keysym name, the way a GTK accelerator spells the key.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    fn keysym_name(self) -> String {
        match self {
            Key::Letter(c) => c.to_ascii_lowercase().to_string(),
            Key::Punct(c) => match c {
                '`' => "grave",
                '-' => "minus",
                '=' => "equal",
                '[' => "bracketleft",
                ']' => "bracketright",
                '\\' => "backslash",
                ';' => "semicolon",
                '\'' => "apostrophe",
                ',' => "comma",
                '.' => "period",
                _ => "slash",
            }
            .into(),
            Key::Space => "space".into(),
            Key::Enter => "Return".into(),
            Key::Backspace => "BackSpace".into(),
            Key::PageUp => "Page_Up".into(),
            Key::PageDown => "Page_Down".into(),
            other => other.name(),
        }
    }

    /// W3C `KeyboardEvent.code` name, which is what the X11/Windows grab
    /// (the `global-hotkey` crate, via `keyboard_types::Code`) speaks.
    fn w3c_code(self) -> String {
        match self {
            Key::Letter(c) => format!("Key{c}"),
            Key::Digit(c) => format!("Digit{c}"),
            Key::Punct(c) => PUNCTUATION
                .iter()
                .find(|(p, _)| *p == c)
                .map(|(_, name)| (*name).to_string())
                .unwrap_or_default(),
            Key::Function(n) => format!("F{n}"),
            Key::Up => "ArrowUp".into(),
            Key::Down => "ArrowDown".into(),
            Key::Left => "ArrowLeft".into(),
            Key::Right => "ArrowRight".into(),
            other => other.name(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Bind {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub meta: bool,
    pub key: Key,
}

/// What a single key press during recording amounted to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Capture {
    /// Only modifiers so far (or a key that can't be bound): keep recording.
    Incomplete,
    /// A key without any modifier: refused, since a bare key would swallow
    /// that key in every other application.
    MissingModifier,
    Bind(Bind),
}

impl Bind {
    /// Interprets one key press captured in the UI.
    ///
    /// `text` is Slint's key text: a character for printable keys, or one of
    /// the private-use characters Slint maps non-printable keys to (see
    /// `i-slint-common/key_codes.rs`). `physical` is what the same key types
    /// on a US layout, where that is known.
    pub fn from_key_event(
        text: &str,
        physical: Option<char>,
        ctrl: bool,
        alt: bool,
        shift: bool,
        meta: bool,
    ) -> Capture {
        let Some(c) = text.chars().next() else {
            return Capture::Incomplete;
        };

        let key = match special_key(c) {
            Some(key) => Some(key),
            None => {
                // Printable key: normalize what the layout produced back to
                // the physical key, so Shift+1 and a cyrillic layout both
                // bind the key the user actually pressed. A Latin letter is
                // taken as typed, wherever its layout keeps it. Everything
                // else goes by the key: which character Shift+2 or the key
                // beside it types differs from one layout to the next.
                let physical = physical
                    .filter(|p| !c.is_ascii_alphabetic() && !(c.is_ascii() && p.is_ascii_alphabetic()));
                Key::from_char(physical.unwrap_or_else(|| latin_equivalent(unshift(c))))
            }
        };

        let Some(key) = key else {
            return Capture::Incomplete;
        };

        // F-keys are safe to bind on their own; anything else would hijack
        // ordinary typing system-wide.
        let needs_modifier = !matches!(key, Key::Function(_));
        if needs_modifier && !(ctrl || alt || shift || meta) {
            return Capture::MissingModifier;
        }

        Capture::Bind(Bind { ctrl, alt, shift, meta, key })
    }

    /// Parses the stored/displayed form, e.g. `"Ctrl+Shift+F5"`.
    pub fn parse(text: &str) -> Option<Self> {
        let text = text.trim();
        if text.is_empty() {
            return None;
        }
        let mut bind = Bind { ctrl: false, alt: false, shift: false, meta: false, key: Key::Space };
        let mut key = None;

        for token in text.split('+') {
            let token = token.trim();
            match token.to_ascii_uppercase().as_str() {
                "CTRL" | "CONTROL" => bind.ctrl = true,
                "ALT" | "OPTION" => bind.alt = true,
                "SHIFT" => bind.shift = true,
                "SUPER" | "META" | "WIN" | "CMD" | "COMMAND" => bind.meta = true,
                _ => {
                    if key.is_some() {
                        return None;
                    }
                    key = Some(Key::parse(token)?);
                }
            }
        }

        bind.key = key?;
        Some(bind)
    }

    /// Single integer combining modifiers and key, the way KGlobalAccel
    /// (and Qt) encode a shortcut.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub fn qt_code(self) -> i32 {
        let mut code = self.key.qt_code();
        if self.shift {
            code |= qt::SHIFT;
        }
        if self.ctrl {
            code |= qt::CONTROL;
        }
        if self.alt {
            code |= qt::ALT;
        }
        if self.meta {
            code |= qt::META;
        }
        code
    }

    /// The bind as GNOME's settings write it, e.g. `<Control><Shift>F5`.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub fn gtk_accelerator(self) -> String {
        let mut out = String::new();
        for (active, name) in [
            (self.ctrl, "<Control>"),
            (self.alt, "<Alt>"),
            (self.shift, "<Shift>"),
            (self.meta, "<Super>"),
        ] {
            if active {
                out.push_str(name);
            }
        }
        out + &self.key.keysym_name()
    }

    /// The same bind as a `global-hotkey` hotkey, for the X11/Windows grab.
    pub fn to_global_hotkey(self) -> Option<global_hotkey::hotkey::HotKey> {
        use global_hotkey::hotkey::{Code, HotKey, Modifiers};
        use std::str::FromStr;

        let mut mods = Modifiers::empty();
        if self.ctrl {
            mods |= Modifiers::CONTROL;
        }
        if self.alt {
            mods |= Modifiers::ALT;
        }
        if self.shift {
            mods |= Modifiers::SHIFT;
        }
        if self.meta {
            mods |= Modifiers::META;
        }
        let code = Code::from_str(&self.key.w3c_code()).ok()?;
        Some(HotKey::new(Some(mods), code))
    }
}

impl fmt::Display for Bind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (active, name) in
            [(self.ctrl, "Ctrl"), (self.alt, "Alt"), (self.shift, "Shift"), (self.meta, "Super")]
        {
            if active {
                write!(f, "{name}+")?;
            }
        }
        write!(f, "{}", self.key.name())
    }
}

/// Slint's private-use character for a non-printable key, if it's one we can
/// bind. Bare modifier presses deliberately map to `None`, so holding Ctrl
/// doesn't end a recording.
fn special_key(c: char) -> Option<Key> {
    // F1 - F24 occupy one contiguous block.
    if ('\u{F704}'..='\u{F71B}').contains(&c) {
        return Some(Key::Function((c as u32 - 0xF704) as u8 + 1));
    }
    match c {
        '\u{0008}' => Some(Key::Backspace),
        // The second is what Shift makes of it (Backtab).
        '\u{0009}' | '\u{0019}' => Some(Key::Tab),
        '\u{000a}' | '\r' => Some(Key::Enter),
        '\u{001b}' => Some(Key::Escape),
        '\u{007f}' => Some(Key::Delete),
        ' ' => Some(Key::Space),
        '\u{F700}' => Some(Key::Up),
        '\u{F701}' => Some(Key::Down),
        '\u{F702}' => Some(Key::Left),
        '\u{F703}' => Some(Key::Right),
        '\u{F727}' => Some(Key::Insert),
        '\u{F729}' => Some(Key::Home),
        '\u{F72B}' => Some(Key::End),
        '\u{F72C}' => Some(Key::PageUp),
        '\u{F72D}' => Some(Key::PageDown),
        _ => None,
    }
}

/// Maps a shifted character back to the key it sits on (US layout), so
/// Ctrl+Shift+1 binds the `1` key rather than failing on `!`.
fn unshift(c: char) -> char {
    match c {
        '!' => '1',
        '@' => '2',
        '#' => '3',
        '$' => '4',
        '%' => '5',
        '^' => '6',
        '&' => '7',
        '*' => '8',
        '(' => '9',
        ')' => '0',
        '_' => '-',
        '+' => '=',
        '{' => '[',
        '}' => ']',
        '|' => '\\',
        ':' => ';',
        '"' => '\'',
        '<' => ',',
        '>' => '.',
        '?' => '/',
        '~' => '`',
        other => other,
    }
}

/// Maps a cyrillic character to the latin one on the same physical key of a
/// standard ЙЦУКЕН / QWERTY keyboard, Russian or Ukrainian. Both backends bind physical keys, so
/// the active layout must not change which key gets bound.
fn latin_equivalent(c: char) -> char {
    const CYRILLIC: [char; 37] = [
        'й', 'ц', 'у', 'к', 'е', 'н', 'г', 'ш', 'щ', 'з', 'х', 'ъ', 'ф', 'ы', 'в', 'а', 'п', 'р',
        'о', 'л', 'д', 'ж', 'э', 'я', 'ч', 'с', 'м', 'и', 'т', 'ь', 'б', 'ю', 'ё',
        'і', 'ї', 'є', 'ґ',
    ];
    const LATIN: [char; 37] = [
        'q', 'w', 'e', 'r', 't', 'y', 'u', 'i', 'o', 'p', '[', ']', 'a', 's', 'd', 'f', 'g', 'h',
        'j', 'k', 'l', ';', '\'', 'z', 'x', 'c', 'v', 'b', 'n', 'm', ',', '.', '`',
        's', ']', '\'', '\\',
    ];
    let lower = c.to_lowercase().next().unwrap_or(c);
    match CYRILLIC.iter().position(|k| *k == lower) {
        Some(i) => LATIN[i],
        None => c,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bind(text: &str, ctrl: bool, alt: bool, shift: bool, meta: bool) -> Bind {
        match Bind::from_key_event(text, None, ctrl, alt, shift, meta) {
            Capture::Bind(b) => b,
            other => panic!("expected a bind, got {other:?}"),
        }
    }

    #[test]
    fn captures_a_letter_with_modifiers() {
        assert_eq!(bind("c", false, true, false, false).to_string(), "Alt+C");
        assert_eq!(bind("k", true, false, true, false).to_string(), "Ctrl+Shift+K");
    }

    #[test]
    fn bare_modifiers_keep_recording() {
        // Slint's character for the Alt key itself.
        assert_eq!(
            Bind::from_key_event("\u{0012}", None, false, true, false, false),
            Capture::Incomplete
        );
    }

    #[test]
    fn a_key_without_modifiers_is_refused_but_f_keys_are_not() {
        assert_eq!(Bind::from_key_event("c", None, false, false, false, false), Capture::MissingModifier);
        assert_eq!(bind("\u{F708}", false, false, false, false).to_string(), "F5");
    }

    #[test]
    fn layout_and_shift_do_not_change_the_bound_key() {
        // Alt + cyrillic "с" is the key where Alt+C is on a QWERTY keyboard.
        assert_eq!(bind("с", false, true, false, false).to_string(), "Alt+C");
        assert_eq!(bind("!", true, false, true, false).to_string(), "Ctrl+Shift+1");
        assert_eq!(bind("і", false, true, false, false).to_string(), "Alt+S");
        assert_eq!(bind("\u{0019}", false, false, true, false).to_string(), "Shift+Tab");
    }

    #[test]
    fn the_key_itself_decides_where_layouts_disagree() {
        let bound = |text, physical| match Bind::from_key_event(text, Some(physical), true, false, true, false) {
            Capture::Bind(b) => b.to_string(),
            other => panic!("expected a bind, got {other:?}"),
        };
        // Shift+2, Shift+3 and Shift+7 of the Russian layout.
        assert_eq!(bound("\"", '2'), "Ctrl+Shift+2");
        assert_eq!(bound("№", '3'), "Ctrl+Shift+3");
        assert_eq!(bound("?", '7'), "Ctrl+Shift+7");
        assert_eq!(bound("І", 's'), "Ctrl+Shift+S");
        // AZERTY has A on the key marked Q, Dvorak an apostrophe.
        assert_eq!(bound("a", 'q'), "Ctrl+Shift+A");
        assert_eq!(bound("'", 'q'), "Ctrl+Shift+'");
    }

    #[test]
    fn gtk_accelerators_are_spelled_the_way_gnome_does() {
        for (text, accelerator) in [
            ("Alt+C", "<Alt>c"),
            ("Ctrl+Shift+F5", "<Control><Shift>F5"),
            ("Super+PageUp", "<Super>Page_Up"),
            ("Ctrl+`", "<Control>grave"),
            ("Ctrl+1", "<Control>1"),
        ] {
            assert_eq!(Bind::parse(text).unwrap().gtk_accelerator(), accelerator);
        }
    }

    #[test]
    fn display_and_parse_round_trip() {
        for text in ["Alt+C", "Ctrl+Shift+F5", "Super+Space", "Ctrl+Alt+Delete", "Shift+Up", "F12"]
        {
            let parsed = Bind::parse(text).unwrap_or_else(|| panic!("parse {text}"));
            assert_eq!(parsed.to_string(), text);
        }
    }

    #[test]
    fn parse_accepts_aliases_and_rejects_nonsense() {
        assert_eq!(Bind::parse("control+esc").map(|b| b.to_string()).as_deref(), Some("Ctrl+Escape"));
        assert_eq!(Bind::parse("win+a").map(|b| b.to_string()).as_deref(), Some("Super+A"));
        assert!(Bind::parse("Ctrl+A+B").is_none());
        assert!(Bind::parse("Ctrl+").is_none());
        assert!(Bind::parse("Ctrl+F99").is_none());
        assert!(Bind::parse("").is_none());
    }

    #[test]
    fn qt_codes_match_the_values_kde_uses() {
        // Cross-checked against shortcuts registered by KWin itself:
        // Meta+G = 268435527, Meta+Ctrl+Right = 352321556, Meta+F1 = 285212720.
        assert_eq!(Bind::parse("Super+G").unwrap().qt_code(), 268_435_527);
        assert_eq!(Bind::parse("Super+Ctrl+Right").unwrap().qt_code(), 352_321_556);
        assert_eq!(Bind::parse("Super+F1").unwrap().qt_code(), 285_212_720);
        assert_eq!(Bind::parse("Ctrl+F1").unwrap().qt_code(), 83_886_128);
    }

    #[test]
    fn every_bindable_key_converts_to_both_backends() {
        let keys = [
            Key::Letter('A'),
            Key::Letter('Z'),
            Key::Digit('0'),
            Key::Digit('9'),
            Key::Function(1),
            Key::Function(24),
            Key::Space,
            Key::Enter,
            Key::Tab,
            Key::Escape,
            Key::Backspace,
            Key::Delete,
            Key::Insert,
            Key::Home,
            Key::End,
            Key::PageUp,
            Key::PageDown,
            Key::Up,
            Key::Down,
            Key::Left,
            Key::Right,
        ];
        let punctuation = PUNCTUATION.iter().map(|(c, _)| Key::Punct(*c));

        for key in keys.into_iter().chain(punctuation) {
            let bind = Bind { ctrl: true, alt: false, shift: false, meta: false, key };
            assert!(bind.to_global_hotkey().is_some(), "no W3C code for {key:?}");
            assert_ne!(bind.qt_code(), 0, "no Qt code for {key:?}");
            // And the displayed form is parseable again.
            assert_eq!(Bind::parse(&bind.to_string()), Some(bind), "round trip for {key:?}");
        }
    }
}
