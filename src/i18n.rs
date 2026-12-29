//! The interface language: English, Russian, Ukrainian or Serbian, switched in
//! Settings while the app is running.
//!
//! Two halves. What is written in the `.slint` files goes through `@tr` and
//! the bundled `lang/<code>/LC_MESSAGES/p2p-chat.po`; what Rust writes itself -
//! system lines, statuses, errors - goes through [`tr!`], which carries every
//! version side by side so none can be changed without seeing the others.
//!
//! Only this client's own screen is affected. Nothing translated goes on the
//! wire: peers hear the same messages whatever language either end reads.

use std::sync::atomic::{AtomicU8, Ordering};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Language {
    English,
    Russian,
    Ukrainian,
    Serbian,
}

/// The selected language. Global because the network task and the updater
/// write user-facing lines from threads of their own.
static CURRENT: AtomicU8 = AtomicU8::new(Language::English as u8);

/// The code a fresh config starts with.
pub const ENGLISH: &str = "en";

/// Selects a language by its code. Anything unknown is English.
pub fn set_language(code: &str) {
    let language = match code {
        "ru" => Language::Russian,
        "uk" => Language::Ukrainian,
        "sr" => Language::Serbian,
        _ => Language::English,
    };
    CURRENT.store(language as u8, Ordering::Relaxed);
}

pub fn current() -> Language {
    match CURRENT.load(Ordering::Relaxed) {
        n if n == Language::Russian as u8 => Language::Russian,
        n if n == Language::Ukrainian as u8 => Language::Ukrainian,
        n if n == Language::Serbian as u8 => Language::Serbian,
        _ => Language::English,
    }
}

/// The code of the language in use, as the config and `lang/` spell it.
pub fn language() -> &'static str {
    match current() {
        Language::English => ENGLISH,
        Language::Russian => "ru",
        Language::Ukrainian => "uk",
        Language::Serbian => "sr",
    }
}

/// `format!` in the selected language: the English text, the Russian one,
/// the Ukrainian one, the Serbian one (in Latin script), then the arguments
/// all of them use.
macro_rules! tr {
    ($en:literal, $ru:literal, $uk:literal, $sr:literal $(, $($arg:tt)*)?) => {
        match $crate::i18n::current() {
            $crate::i18n::Language::English => format!($en $(, $($arg)*)?),
            $crate::i18n::Language::Russian => format!($ru $(, $($arg)*)?),
            $crate::i18n::Language::Ukrainian => format!($uk $(, $($arg)*)?),
            $crate::i18n::Language::Serbian => format!($sr $(, $($arg)*)?),
        }
    };
}

/// `anyhow::bail!` in the selected language.
macro_rules! bail_tr {
    ($($arg:tt)*) => {
        anyhow::bail!("{}", tr!($($arg)*))
    };
}

/// The word form that goes with `n`: 1 минута, 2 минуты, 5 минут. Russian,
/// Ukrainian and Serbian choose it by the same rule.
pub fn plural<'a>(n: u64, one: &'a str, few: &'a str, many: &'a str) -> &'a str {
    match (n % 10, n % 100) {
        (_, 11..=14) => many,
        (1, _) => one,
        (2..=4, _) => few,
        _ => many,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn russian_plurals_follow_the_number() {
        let day = |n| plural(n, "день", "дня", "дней");
        assert_eq!(day(1), "день");
        assert_eq!(day(3), "дня");
        assert_eq!(day(7), "дней");
        assert_eq!(day(11), "дней");
        assert_eq!(day(14), "дней");
        assert_eq!(day(21), "день");
        assert_eq!(day(30), "дней");
        assert_eq!(day(112), "дней");
    }

    /// Every `"..."` literal following `marker` in `text`, unescaped the
    /// little these files need.
    fn literals_after(text: &str, marker: &str) -> Vec<String> {
        let mut out = Vec::new();
        for (at, _) in text.match_indices(marker) {
            let rest = &text[at + marker.len()..];
            let mut literal = String::new();
            let mut chars = rest.chars();
            while let Some(c) = chars.next() {
                match c {
                    '"' => break,
                    '\\' => literal.extend(chars.next()),
                    c => literal.push(c),
                }
            }
            out.push(literal);
        }
        out
    }

    #[test]
    fn every_line_of_the_interface_has_a_translation() {
        for po in [
            include_str!("../lang/ru/LC_MESSAGES/p2p-chat.po"),
            include_str!("../lang/uk/LC_MESSAGES/p2p-chat.po"),
            include_str!("../lang/sr/LC_MESSAGES/p2p-chat.po"),
        ] {
            check_catalogue(po);
        }
    }

    fn check_catalogue(po: &str) {
        // The first entry is the header, which translates nothing.
        let (_, po) = po.split_once("\n\n").expect("a header");
        let po = &format!("\n{po}");
        let ids = literals_after(po, "\nmsgid \"");
        let texts = literals_after(po, "\nmsgstr \"");
        assert_eq!(ids.len(), texts.len());
        for (id, text) in ids.iter().zip(&texts) {
            assert!(!text.is_empty(), "no translation for {id:?}");
            assert_eq!(id.matches("{}").count(), text.matches("{}").count(), "{id:?}");
        }
        for ui in [
            include_str!("../ui/app.slint"),
            include_str!("../ui/chat_tab.slint"),
            include_str!("../ui/groups_tab.slint"),
            include_str!("../ui/logs_tab.slint"),
            include_str!("../ui/settings_tab.slint"),
            include_str!("../ui/theme.slint"),
        ] {
            for wanted in literals_after(ui, "@tr(\"") {
                assert!(ids.contains(&wanted), "not in the .po file: {wanted:?}");
            }
        }
    }
}
