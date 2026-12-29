//! What the "What's new" window says the first time a release is run.
//!
//! Written here rather than fetched: it has to be there offline, and in the
//! language the app is in. For a release worth telling about, set [`VERSION`]
//! to it and replace the list; a release that leaves both alone shows nothing
//! to those who have already seen them.

/// The release the list below is about. The config keeps the last one whose
/// window was closed (`Config::seen_news`).
pub const VERSION: &str = "2.0";

/// Each entry: what it is, then a sentence or two about it.
pub fn entries() -> Vec<(String, String)> {
    vec![
        (
            tr!("Photos", "Фото", "Фото", "Fotografije"),
            tr!(
                "Paste one with Ctrl+V, or pick a file with the button beside the message box. The button is \
                 there once the root administrator has allowed photos in the group.",
                "Вставьте фото через Ctrl+V или выберите файл кнопкой рядом с полем ввода. Кнопка появляется, \
                 когда главный администратор разрешит фото в группе.",
                "Вставте фото через Ctrl+V або виберіть файл кнопкою біля поля введення. Кнопка з'являється, \
                 коли головний адміністратор дозволить фото в групі.",
                "Nalepite je pomoću Ctrl+V ili izaberite datoteku dugmetom pored polja za poruku. Dugme se \
                 pojavljuje kad glavni administrator dozvoli fotografije u grupi."
            ),
        ),
        (
            tr!("Hidden nickname", "Скрытый ник", "Прихований нік", "Skriveni nadimak"),
            tr!(
                "Set at the top of Settings. Your nickname turns into it while somebody points at it.",
                "Задаётся в самом верху настроек. Ваш ник меняется на него, пока на ник наведён курсор.",
                "Задається на самому верху налаштувань. Ваш нік змінюється на нього, поки на нік наведено курсор.",
                "Podešava se na samom vrhu podešavanja. Vaš nadimak se pretvara u njega dok je pokazivač na njemu."
            ),
        ),
        (
            tr!("Serbian", "Сербский язык", "Сербська мова", "Srpski jezik"),
            tr!(
                "The language is chosen near the top of Settings.",
                "Язык выбирается вверху настроек.",
                "Мова вибирається вгорі налаштувань.",
                "Jezik se bira pri vrhu podešavanja."
            ),
        ),
        (
            tr!("Updates for everybody", "Обновление для всех", "Оновлення для всіх", "Ažuriranje za sve"),
            tr!(
                "The root administrator can now have everybody updated at once. The chat counts down ten \
                 seconds first, and the app comes back to the same group.",
                "Главный администратор теперь может обновить всех сразу. Сначала в чате идёт отсчёт десяти \
                 секунд, а после обновления вы вернётесь в ту же группу.",
                "Головний адміністратор тепер може оновити всіх одразу. Спершу в чаті йде відлік десяти \
                 секунд, а після оновлення ви повернетеся до тієї самої групи.",
                "Glavni administrator sada može da ažurira sve odjednom. U četu prvo ide odbrojavanje od deset \
                 sekundi, a posle ažuriranja se vraćate u istu grupu."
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
