//! What the "What's new" window says the first time a release is run.
//!
//! Written here rather than fetched: it has to be there offline, and in the
//! language the app is in. For a release worth telling about, set [`VERSION`]
//! to it and replace the list; a release that leaves both alone shows nothing
//! to those who have already seen them.

/// The release the list below is about. The config keeps the last one whose
/// window was closed (`Config::seen_news`).
pub const VERSION: &str = "2.1";

/// Each entry: what it is, then a sentence or two about it.
pub fn entries() -> Vec<(String, String)> {
    vec![
        (
            tr!("Any colour you like", "Любой цвет", "Будь-який колір", "Bilo koja boja"),
            tr!(
                "\"Custom colour...\" under the ready-made ones in Settings opens a palette, with the colour's \
                 HEX code at the bottom. The code can be typed in as well.",
                "Кнопка «Свой цвет...» под готовыми цветами в настройках открывает палитру. Внизу стоит HEX-код \
                 цвета, его можно и вписать.",
                "Кнопка «Свій колір...» під готовими кольорами в налаштуваннях відкриває палітру. Унизу стоїть \
                 HEX-код кольору, його можна й вписати.",
                "Dugme „Druga boja...” ispod gotovih boja u podešavanjima otvara paletu. Na dnu je HEX kod boje, \
                 koji možete i da upišete."
            ),
        ),
        (
            tr!("Replies are mentions", "Ответы как упоминания", "Відповіді як згадки", "Odgovori kao pominjanja"),
            tr!(
                "When somebody replies to you, the line is highlighted and the ping sound plays, with no \"@\" needed.",
                "Когда вам отвечают, строка подсвечивается и играет звук упоминания, писать «@» не нужно.",
                "Коли вам відповідають, рядок підсвічується і грає звук згадки, писати «@» не потрібно.",
                "Kad vam neko odgovori, red se ističe i čuje se zvuk pominjanja, bez „@”."
            ),
        ),
    ]
}

#[cfg(test)]
mod tests {
    use crate::update::{CURRENT_VERSION, Version};

    #[test]
    fn the_news_is_not_about_a_release_that_is_not_out() {
        let news = Version::parse(super::VERSION).expect("a version");
        assert!(news <= Version::parse(CURRENT_VERSION).expect("a version"));
        assert!(!super::entries().is_empty());
    }
}
