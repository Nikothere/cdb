//! What the "What's new" window says the first time a release is run.
//!
//! Written here rather than fetched: it has to be there offline, and in the
//! language the app is in. For a release worth telling about, set [`VERSION`]
//! to it and replace the list; a release that leaves both alone shows nothing
//! to those who have already seen them.

/// The release the list below is about. The config keeps the last one whose
/// window was closed (`Config::seen_news`).
pub const VERSION: &str = "2.2";

/// Each entry: what it is, then a sentence or two about it.
pub fn entries() -> Vec<(String, String)> {
    vec![
        (
            tr!("Threads", "Ветки", "Гілки", "Niti"),
            tr!(
                "Right-click a message and choose \"Create thread\" to talk about it apart from the chat. A thread is \
                 deleted by itself after 5 hours. Those who have not updated see its messages in the chat, with a tag \
                 in front.",
                "Правая кнопка по сообщению, «Создать ветку» - и его можно обсудить отдельно от чата. Через 5 часов \
                 ветка удаляется сама. Кто не обновился, увидит её сообщения в общем чате, с меткой в начале.",
                "Права кнопка на повідомленні, «Створити гілку» - і його можна обговорити окремо від чату. Через \
                 5 годин гілка видаляється сама. Хто не оновився, побачить її повідомлення в загальному чаті, \
                 з позначкою на початку.",
                "Desni klik na poruku, „Napravi nit”, i o njoj možete da pričate odvojeno od četa. Nit se sama briše \
                 posle 5 sati. Ko nije ažurirao aplikaciju, vidi njene poruke u četu, sa oznakom na početku."
            ),
        ),
        (
            tr!("Wallpaper", "Обои", "Шпалери", "Pozadina"),
            tr!(
                "Settings, Appearance: any picture of yours behind the window, as bright as you like. Only you see it.",
                "Настройки, «Внешний вид»: любая ваша картинка на фоне окна, яркость настраивается. Видите её только вы.",
                "Налаштування, «Вигляд»: будь-яка ваша картинка на тлі вікна, яскравість налаштовується. \
                 Бачите її лише ви.",
                "Podešavanja, „Izgled”: bilo koja vaša slika u pozadini prozora, osvetljenost se podešava. Vidite je samo vi."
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
