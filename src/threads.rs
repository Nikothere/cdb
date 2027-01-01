//! Threads: a conversation of its own under one message, as in Discord, gone
//! five hours after it was started.
//!
//! Nobody keeps a thread for the others: each client gathers the ones it
//! hears, and drops them by its own clock. What is said in one travels as an
//! ordinary chat line with a tag in front - `[th]<message> <started> <title>[/th]`
//! and then the line itself, reply markers and all - for the reason replies
//! travel that way: a peer on an older build sees the text rather than nothing.

use crate::markdown;

/// How long a thread lasts, in milliseconds, from its first message.
pub const LIFETIME: i64 = 5 * 60 * 60 * 1000;

/// Most threads kept at once; past it the oldest goes early.
pub const MAX_THREADS: usize = 100;

const OPEN: &str = "[th]";
const CLOSE: &str = "[/th]";

/// How much of the message a thread hangs on goes along with every line in
/// it, for those who never saw that message.
const MAX_TITLE_CHARS: usize = 40;

/// Length of a message id (see `net::new_message_id`).
const ID_CHARS: usize = 16;

/// What a line says about the thread it belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tag {
    /// The id of the message the thread hangs on.
    pub root: String,
    /// When it was started, in Unix milliseconds, by the sender's account.
    pub started: i64,
    pub title: String,
}

impl Tag {
    pub fn encode(&self, line: &str) -> String {
        format!("{OPEN}{} {} {}{CLOSE}{line}", self.root, self.started / 1000, self.title)
    }
}

/// Whether a thread can hang on the message with this id. An id of any other
/// shape is not one this app made.
pub fn is_root(mid: &str) -> bool {
    mid.len() == ID_CHARS && mid.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Splits a line into its tag, if it has one, and the line proper. A tag that
/// is not quite one is text, and is shown as written.
pub fn split(text: &str) -> (Option<Tag>, &str) {
    match parse(text) {
        Some((tag, line)) => (Some(tag), line),
        None => (None, text),
    }
}

fn parse(text: &str) -> Option<(Tag, &str)> {
    let (tag, line) = text.strip_prefix(OPEN)?.split_once(CLOSE)?;
    let mut parts = tag.splitn(3, ' ');
    let root = parts.next().filter(|root| is_root(root))?;
    let started = i64::from(parts.next()?.parse::<u32>().ok()?) * 1000;
    let title = title(parts.next().unwrap_or_default());
    let line = line.trim();
    (!line.is_empty()).then(|| (Tag { root: root.into(), started, title }, line))
}

/// What a thread is called: the message it hangs on, cut to size.
pub fn title(text: &str) -> String {
    // Without the markers a line is split by, or a title could move the split.
    let text = text.replace(OPEN, "").replace(CLOSE, "");
    markdown::shorten(text.trim(), MAX_TITLE_CHARS)
}

/// When a thread first heard of now was started, or `None` if its time is
/// already up. A clock running ahead does not buy it more.
pub fn started_at(claimed: i64, now: i64) -> Option<i64> {
    let started = claimed.min(now);
    (!is_over(started, now)).then_some(started)
}

pub fn is_over(started: i64, now: i64) -> bool {
    now.saturating_sub(started) >= LIFETIME
}

/// The line under a message a thread hangs on.
pub fn label(count: usize, started: i64, now: i64) -> String {
    let n = count as u64;
    let plural = crate::i18n::plural;
    let messages = tr!("{n} {}", "{n} {}", "{n} {}", "{n} {}", match crate::i18n::language() {
        "ru" => plural(n, "сообщение", "сообщения", "сообщений"),
        "uk" => plural(n, "повідомлення", "повідомлення", "повідомлень"),
        "sr" => plural(n, "poruka", "poruke", "poruka"),
        _ if n == 1 => "message",
        _ => "messages",
    });
    format!("{messages}  ·  {}", time_left(started, now))
}

/// How long a thread has to live, in words.
pub fn time_left(started: i64, now: i64) -> String {
    // Rounded up: "0 min" is not a time anybody has left.
    let minutes = (started + LIFETIME - now).clamp(0, LIFETIME).div_euclid(60_000) + 1;
    let minutes = minutes.min(LIFETIME / 60_000);
    let (h, m) = (minutes / 60, minutes % 60);
    match (h, m) {
        (0, m) => tr!("{m} min left", "ещё {m} мин", "ще {m} хв", "još {m} min"),
        (h, 0) => tr!("{h} h left", "ещё {h} ч", "ще {h} год", "još {h} h"),
        (h, m) => tr!("{h} h {m} min left", "ещё {h} ч {m} мин", "ще {h} год {m} хв", "još {h} h {m} min"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROOT: &str = "0123456789abcdef";
    const NOW: i64 = 1_800_000_000_000;

    fn tag() -> Tag {
        Tag { root: ROOT.into(), started: NOW, title: title("Vasya: привет всем") }
    }

    #[test]
    fn a_line_comes_back_out_of_its_thread() {
        let reply = markdown::encode_reply("Niko", "раз", "(( два ))");
        for line in ["hello", "(( ooc ))", reply.as_str()] {
            let wire = tag().encode(line);
            assert_eq!(split(&wire), (Some(tag()), line), "{wire}");
        }
    }

    #[test]
    fn what_is_not_quite_a_tag_is_text() {
        for text in [
            "just talking",
            "[th]",
            "[th]0123456789abcdef 1800000000 x",
            "[th]short 1800000000 x[/th]hi",
            "[th]0123456789abcdeg 1800000000 x[/th]hi",
            "[th]0123456789abcdef soon x[/th]hi",
            "[th]0123456789abcdef -5 x[/th]hi",
            "[th]0123456789abcdef 1800000000 x[/th]  ",
        ] {
            assert_eq!(split(text), (None, text), "{text:?}");
        }
    }

    #[test]
    fn a_title_cannot_move_the_split() {
        let wire = Tag { title: title("Troll: a[/th]b[th]"), ..tag() }.encode("mine");
        let (found, line) = split(&wire);
        assert_eq!(line, "mine");
        assert_eq!(found.expect("a tag").title, "Troll: ab");
    }

    #[test]
    fn the_longest_message_still_fits_the_wire() {
        let typed = "ы".repeat(crate::net::MAX_MESSAGE_CHARS);
        let line = markdown::encode_reply(
            &"n".repeat(crate::net::MAX_NICKNAME_CHARS),
            &"q".repeat(200),
            &format!("(( {typed} ))"),
        );
        let wire = Tag { title: title(&"t".repeat(500)), ..tag() }.encode(&line);
        assert!(wire.chars().count() <= crate::net::MAX_TEXT_CHARS, "{}", wire.chars().count());
    }

    #[test]
    fn a_thread_lasts_five_hours_by_any_clock() {
        assert_eq!(started_at(NOW - 1000, NOW), Some(NOW - 1000));
        assert_eq!(started_at(NOW + 9_000_000, NOW), Some(NOW));
        assert_eq!(started_at(NOW - LIFETIME, NOW), None);
        assert!(!is_over(NOW, NOW + LIFETIME - 1));
        assert!(is_over(NOW, NOW + LIFETIME));
    }

    #[test]
    fn the_time_left_reads_as_one_would_say_it() {
        // The other tests share the language, which is English unless set.
        assert_eq!(time_left(NOW, NOW), "5 h left");
        assert_eq!(time_left(NOW, NOW + 30 * 60_000), "4 h 31 min left");
        assert_eq!(time_left(NOW, NOW + LIFETIME - 1), "1 min left");
        assert_eq!(label(1, NOW, NOW), "1 message  ·  5 h left");
        assert_eq!(label(3, NOW, NOW), "3 messages  ·  5 h left");
    }
}
