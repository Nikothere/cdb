//! `@nickname` mentions: the completion offered while one is being typed in
//! the message box, and where the finished ones sit in a message that was
//! sent.
//!
//! A mention is plain text on the wire - `@Niko`, nothing around it - so a
//! peer on any build reads it as written, and nothing about the message
//! format has to change.

use std::ops::Range;

use crate::net::MAX_NICKNAME_CHARS;

/// Most names offered at once while typing. Enough to pick from without the
/// list taking over a window this small.
pub const MAX_SUGGESTIONS: usize = 5;

/// One `@nickname` found in a message.
#[derive(Debug, PartialEq, Eq)]
pub struct Mention<'a> {
    /// Byte range of the whole run, `@` included.
    pub range: Range<usize>,
    /// The nickname as written, without the `@`.
    pub nick: &'a str,
}

/// Two nicknames that name the same person. Nicknames are compared without
/// case throughout, so `@niko` pings Niko.
pub fn same_nick(a: &str, b: &str) -> bool {
    let mut a = a.chars().flat_map(char::to_lowercase);
    let mut b = b.chars().flat_map(char::to_lowercase);
    loop {
        match (a.next(), b.next()) {
            (None, None) => return true,
            (x, y) if x != y => return false,
            _ => {}
        }
    }
}

/// Whether a reply's quote (`Nickname: what they said`) is of something `nick`
/// said. A reply counts as a mention of whoever it answers.
pub fn answers(quote: &str, nick: &str) -> bool {
    !nick.is_empty() && starts_with_ci(quote, nick).is_some_and(|len| quote[len..].starts_with(": "))
}

/// The `` the message box is in the middle of, as `(byte offset of the
/// `@`, what has been typed after it)`.
///
/// Only a token at the very end of the input counts: that is where typing
/// happens, and it keeps the offer from jumping to some other mention
/// further back in the line while a word in front of it is being edited.
pub fn trailing_mention(text: &str) -> Option<(usize, &str)> {
    let at = text.rfind('@')?;
    if !opens_word(text, at) {
        return None;
    }
    let query = &text[at + 1..];
    if query.chars().any(char::is_whitespace) || query.chars().count() > MAX_NICKNAME_CHARS {
        return None;
    }
    Some((at, query))
}

/// The names worth offering for what has been typed so far, in the order the
/// participant list has them.
pub fn candidates<'a>(nicks: &'a [String], query: &str, limit: usize) -> Vec<&'a str> {
    nicks
        .iter()
        .filter(|nick| starts_with_ci(nick, query).is_some())
        .map(String::as_str)
        .take(limit)
        .collect()
}

/// The input with the half-typed `@token` replaced by `nick`, ready for the
/// next word. Returns the text unchanged when there is no token to complete.
pub fn complete(text: &str, nick: &str) -> String {
    match trailing_mention(text) {
        Some((at, _)) => format!("{}@{nick} ", &text[..at]),
        None => text.to_string(),
    }
}

/// Every mention in a sent message.
///
/// `known` are the nicknames in the room: a name with a space in it (or any
/// other character a word doesn't normally carry) is only recognisable
/// because it is one of those, so they are matched first and the longest
/// match wins. Anything else falls back to a plain `@word`, which is what
/// keeps a mention of someone who has since left the room highlighted.
pub fn find<'a>(text: &'a str, known: &[String]) -> Vec<Mention<'a>> {
    let mut found = Vec::new();
    let mut from = 0;
    while let Some(offset) = text[from..].find('@') {
        let at = from + offset;
        let rest = &text[at + 1..];
        let len = if opens_word(text, at) {
            known_nick_len(rest, known).or_else(|| plain_nick_len(rest))
        } else {
            None
        };
        match len {
            Some(len) => {
                found.push(Mention { range: at..at + 1 + len, nick: &rest[..len] });
                from = at + 1 + len;
            }
            None => from = at + 1,
        }
    }
    found
}

/// Whether a `@` at `at` starts a word, rather than sitting inside one (an
/// e-mail address being the obvious case).
fn opens_word(text: &str, at: usize) -> bool {
    match text[..at].chars().next_back() {
        None => true,
        Some(previous) => !previous.is_alphanumeric(),
    }
}

/// How much of `rest` the longest nickname from the room covers.
fn known_nick_len(rest: &str, known: &[String]) -> Option<usize> {
    known
        .iter()
        .filter(|nick| !nick.is_empty())
        .filter_map(|nick| starts_with_ci(rest, nick))
        .filter(|len| ends_word(&rest[*len..]))
        .max()
}

/// How much of `rest` a plain `@word` covers, when it is not one of the
/// names the room knows.
fn plain_nick_len(rest: &str) -> Option<usize> {
    let len = rest
        .char_indices()
        .take(MAX_NICKNAME_CHARS)
        .take_while(|(_, c)| c.is_alphanumeric() || *c == '_' || *c == '-')
        .map(|(index, c)| index + c.len_utf8())
        .last()?;
    Some(len)
}

/// The length of `prefix` inside `text` when `text` starts with it, case
/// ignored. A byte length, since the two can differ once case is folded.
fn starts_with_ci(text: &str, prefix: &str) -> Option<usize> {
    let mut chars = text.char_indices();
    let mut wanted = prefix.chars().flat_map(char::to_lowercase);
    let mut len = 0;
    loop {
        let Some(want) = wanted.next() else { return Some(len) };
        let (index, c) = chars.next()?;
        let mut folded = c.to_lowercase();
        if folded.next() != Some(want) || folded.next().is_some() {
            return None;
        }
        len = index + c.len_utf8();
    }
}

/// Whether a matched nickname ends where a word ends, so `@Nik` does not
/// swallow the start of `@Nikolay`.
fn ends_word(after: &str) -> bool {
    !after.chars().next().is_some_and(char::is_alphanumeric)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nicks(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn the_token_being_typed_is_the_one_at_the_end() {
        assert_eq!(trailing_mention("hi @ni"), Some((3, "ni")));
        assert_eq!(trailing_mention("@"), Some((0, "")));
        // Finished words are not offers any more.
        assert_eq!(trailing_mention("hi @niko there"), None);
        assert_eq!(trailing_mention("nothing here"), None);
        // Part of a word (an address, say) is not a mention.
        assert_eq!(trailing_mention("mail me@example"), None);
    }

    #[test]
    fn completion_replaces_the_token_and_leaves_room_for_the_next_word() {
        assert_eq!(complete("hi @ni", "Nikolay"), "hi @Nikolay ");
        assert_eq!(complete("@", "Niko"), "@Niko ");
        // A nickname with a space in it still completes as one name.
        assert_eq!(complete("say @big", "Big Niko"), "say @Big Niko ");
        assert_eq!(complete("nothing to complete", "Niko"), "nothing to complete");
    }

    #[test]
    fn candidates_match_the_start_of_a_name_whatever_the_case() {
        let room = nicks(&["Niko", "Nikolay", "Vasya"]);
        assert_eq!(candidates(&room, "ni", 5), vec!["Niko", "Nikolay"]);
        assert_eq!(candidates(&room, "NIKOL", 5), vec!["Nikolay"]);
        // An empty query (just "@") offers everyone, up to the limit.
        assert_eq!(candidates(&room, "", 2), vec!["Niko", "Nikolay"]);
        assert!(candidates(&room, "zzz", 5).is_empty());
    }

    #[test]
    fn a_mention_is_found_wherever_it_sits_in_the_line() {
        let room = nicks(&["Niko"]);
        let text = "hey @Niko and @vasya!";
        let found = find(text, &room);
        assert_eq!(found.len(), 2);
        assert_eq!(found[0], Mention { range: 4..9, nick: "Niko" });
        // Someone the room does not (or no longer) knows is still a mention.
        assert_eq!(found[1], Mention { range: 14..20, nick: "vasya" });
        assert_eq!(&text[found[1].range.clone()], "@vasya");
    }

    #[test]
    fn a_known_name_wins_over_the_plain_word_before_it() {
        let room = nicks(&["Big Niko", "Big"]);
        let found = find("yo @Big Niko", &room);
        assert_eq!(found, vec![Mention { range: 3..12, nick: "Big Niko" }]);
    }

    #[test]
    fn a_shorter_name_does_not_eat_the_start_of_a_longer_one() {
        let room = nicks(&["Nik"]);
        // "@Nikolay" is not a mention of "Nik": the word runs on.
        assert_eq!(find("@Nikolay", &room), vec![Mention { range: 0..8, nick: "Nikolay" }]);
    }

    #[test]
    fn what_is_not_a_mention_is_left_alone() {
        let room = nicks(&["Niko"]);
        assert!(find("mail me@example.com", &room).is_empty());
        assert!(find("a lone @ sign", &room).is_empty());
        assert!(find("@ ", &room).is_empty());
    }

    #[test]
    fn mentions_are_found_next_to_punctuation_and_in_other_scripts() {
        let room = nicks(&["Ника"]);
        // The OOC wrapper puts a bracket right in front of the mention.
        let found = find("(( @Ника, привет ))", &room);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].nick, "Ника");
    }

    #[test]
    fn a_reply_is_for_whoever_it_quotes() {
        assert!(answers("Niko: привет", "niko"));
        assert!(answers("Вася Пупкин: я: тут", "Вася Пупкин"));
        assert!(!answers("Nikolay: привет", "Niko"));
        assert!(!answers("Аня: Niko: привет", "Niko"));
        assert!(!answers(": привет", ""));
    }

    #[test]
    fn names_are_compared_without_case() {
        assert!(same_nick("Niko", "niko"));
        assert!(same_nick("НИКА", "ника"));
        assert!(!same_nick("Niko", "Nikolay"));
    }
}
