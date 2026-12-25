//! The interface language: English or Russian, switched in Settings while
//! the app is running.
//!
//! Two halves. What is written in the `.slint` files goes through `@tr` and
//! the bundled `lang/ru/LC_MESSAGES/p2p-chat.po`; what Rust writes itself -
//! system lines, statuses, errors - goes through [`tr!`], which carries both
//! versions side by side so neither can be changed without seeing the other.
//!
//! Only this client's own screen is affected. Nothing translated goes on the
//! wire: peers hear the same messages whatever language either end reads.

use std::sync::atomic::{AtomicBool, Ordering};

/// Whether Russian is selected. Global because the network task and the
/// updater write user-facing lines from threads of their own.
static RUSSIAN: AtomicBool = AtomicBool::new(false);

/// The language codes, as the config stores them.
pub const ENGLISH: &str = "en";
pub const RUSSIAN_CODE: &str = "ru";

/// Selects a language by its code. Anything unknown is English.
pub fn set_language(code: &str) {
    RUSSIAN.store(code == RUSSIAN_CODE, Ordering::Relaxed);
}

pub fn is_russian() -> bool {
    RUSSIAN.load(Ordering::Relaxed)
}

/// The code of the language in use.
pub fn language() -> &'static str {
    if is_russian() { RUSSIAN_CODE } else { ENGLISH }
}

/// `format!` in the selected language: the English text, the Russian one,
/// then the arguments both of them use.
macro_rules! tr {
    ($en:literal, $ru:literal $(, $($arg:tt)*)?) => {
        if $crate::i18n::is_russian() {
            format!($ru $(, $($arg)*)?)
        } else {
            format!($en $(, $($arg)*)?)
        }
    };
}

/// `anyhow::bail!` in the selected language.
macro_rules! bail_tr {
    ($($arg:tt)*) => {
        anyhow::bail!("{}", tr!($($arg)*))
    };
}

/// The Russian word form that goes with `n`: 1 минута, 2 минуты, 5 минут.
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
        // The first entry is the header, which translates nothing.
        let po = include_str!("../lang/ru/LC_MESSAGES/p2p-chat.po");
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
