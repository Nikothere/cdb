//! Converts the app's small chat-markdown dialect into the CommonMark+HTML
//! subset `slint::StyledText::from_markdown` understands, and builds the
//! single styled-text run rendered for one chat line (nickname + body
//! together, so they wrap as one unit).

use crate::color::{hex, shift};

/// OOC messages are always shown in this fixed blue, whatever the chat's
/// own text color is (matches the original app's behavior).
const OOC_COLOR: u32 = 0x5A96F0;

/// A `@nickname` naming someone else: amber, so it stands apart from both
/// the OOC blue and whatever colour a nickname happens to have, and reads
/// on a light and a dark background alike.
const MENTION_COLOR: u32 = 0xE6A23C;
/// A `@nickname` naming the reader. Brighter than a mention of anyone else,
/// and the row it sits on is tinted too (see ChatRow in chat_tab.slint).
const PING_COLOR: u32 = 0xFFC46B;

pub fn is_ooc_text(text: &str) -> bool {
    let t = text.trim();
    t.len() >= 4 && t.starts_with("((") && t.ends_with("))")
}

/// Markers a reply carries the quoted message in.
///
/// A reply travels as one ordinary chat line - `[re]Nick: quoted[/re]my
/// answer` - rather than as a new `WireKind`: serde drops an envelope whose
/// kind it cannot parse, so a peer on an older build would see nothing at all
/// where a reply was sent. This way they see the whole thing, markers and all.
const REPLY_OPEN: &str = "[re]";
const REPLY_CLOSE: &str = "[/re]";

/// How much of the quoted message a reply carries along.
const MAX_QUOTE_CHARS: usize = 100;

/// Markers that draw a whole line large: `$$like this$$`. The counterpart of
/// the `-#` small-text prefix, and written as a wrapper rather than a prefix
/// so the end of the big text is visible in the message box too.
const LARGE_OPEN: &str = "$$";
const LARGE_CLOSE: &str = "$$";

/// Markers a log line forwarded from the Logs tab travels in.
///
/// An ordinary chat line with a wrapper around it, exactly as a reply is and
/// for the same reason: a peer on an older build sees the text with the
/// markers around it rather than nothing at all, since serde drops an
/// envelope whose `WireKind` it cannot parse.
///
/// Worth no more than the nickname beside it: anyone can type these markers
/// by hand, so the tick says "this was forwarded as a log line", not "this
/// is a log line nobody touched".
const LOG_OPEN: &str = "[log]";
const LOG_CLOSE: &str = "[/log]";

/// The tick drawn before a forwarded log line, and the green it is drawn in.
/// A plain check character rather than an emoji: it has to render in the
/// chat's own font wherever the app runs, and the colour is what carries the
/// meaning anyway.
const LOG_CHECK: &str = "✓";
const LOG_CHECK_COLOR: u32 = 0x3FB950;

/// The line a forwarded log entry goes out as.
pub fn encode_log(text: &str) -> String {
    format!("{LOG_OPEN}{}{LOG_CLOSE}", clean_log(text))
}

/// The log entry a line carries, if it is a forwarded one at all.
///
/// A line that only looks like one - someone typing the opening marker by
/// hand without closing it - is left alone and shown as written, the same way
/// a half-written reply marker is.
pub fn split_log(text: &str) -> Option<&str> {
    let rest = text.trim().strip_prefix(LOG_OPEN)?;
    let inner = rest.strip_suffix(LOG_CLOSE)?.trim();
    (!inner.is_empty()).then_some(inner)
}

/// One log entry drawn the way the chat draws a forwarded one: a code span,
/// which is what puts it in the monospace font.
///
/// Used for the rows of the Logs tab, so an entry looks the same there as it
/// will once it has been sent - and so there is one place that decides what
/// "the code font" means.
pub fn code_line(text: &str) -> slint::StyledText {
    let entry = clean_log(text);
    slint::StyledText::from_markdown(&format!("`{entry}`"))
        .unwrap_or_else(|_| slint::StyledText::from_plain_text(&entry))
}

/// A log entry as it can sit inside a code span: no backtick (which would
/// end the span early and leave the rest of the line as markup), no marker
/// of our own (which would let a forwarded line be passed off as holding
/// another one), and nothing that spans two lines.
fn clean_log(text: &str) -> String {
    strip_markers(text)
        .replace(LOG_OPEN, "")
        .replace(LOG_CLOSE, "")
        .chars()
        .map(|c| if c == '`' { '\'' } else if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .trim()
        .to_string()
}

/// Builds the line a reply goes out as.
pub fn encode_reply(quote_author: &str, quote_text: &str, body: &str) -> String {
    // The markers are stripped from the quote, so the first `[/re]` in the
    // line is always the one this function wrote: a quoted message cannot
    // move the split and pass its own text off as the reply's.
    let author = strip_markers(quote_author.trim());
    let text = strip_markers(quote_text.trim());
    let quote = shorten(&format!("{author}: {text}"), MAX_QUOTE_CHARS);
    format!("{REPLY_OPEN}{quote}{REPLY_CLOSE}{body}")
}

/// `text`, or its beginning with an ellipsis if it is over `max` characters.
pub fn shorten(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let kept: String = text.chars().take(max - 1).collect();
    format!("{kept}…")
}

/// How much of a chat line its author actually typed, in characters.
///
/// The quoted message and the OOC wrapper are the app's own additions, so
/// they do not count against the typing limit ([`crate::net::MAX_MESSAGE_CHARS`]):
/// this is what the counter beside the message box shows, and what decides
/// whether a line is over the limit, wherever it came from.
pub fn typed_char_count(text: &str) -> usize {
    let (_, body) = split_reply(text);
    let body = body.trim();
    // The log wrapper is the app's own doing, exactly as the quote and the
    // OOC parentheses are, so only the entry inside it is counted.
    if let Some(entry) = split_log(body) {
        return entry.chars().count();
    }
    let typed = if is_ooc_text(body) {
        body[2..body.len() - 2].trim()
    } else {
        body
    };
    typed.chars().count()
}

/// Splits a chat line into the message it quotes, if any, and its own body.
///
/// A line that only looks like a reply (someone typing the opening marker by
/// hand, say) is left alone and shown as written.
pub fn split_reply(text: &str) -> (Option<&str>, &str) {
    let Some(rest) = text.strip_prefix(REPLY_OPEN) else {
        return (None, text);
    };
    match rest.split_once(REPLY_CLOSE) {
        Some((quote, body)) if !quote.trim().is_empty() => (Some(quote.trim()), body.trim_start()),
        _ => (None, text),
    }
}

fn strip_markers(s: &str) -> String {
    s.replace(REPLY_OPEN, "").replace(REPLY_CLOSE, "")
}

/// Makes a run of untrusted text render exactly as written.
///
/// `&`, `<` and `>` would otherwise be read as HTML. `[` and `]` are escaped
/// too, for two reasons: `[text](url)` renders as a link whose visible text
/// need not match where it points, which is a free phishing primitive in a
/// room anyone can join; and `![alt](url)` is rejected outright by the
/// parser, which drops the whole line - nickname colour and all - to plain
/// text. Escaped, both show the URL to the reader as typed.
fn escape_literal(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('[', "\\[")
        .replace(']', "\\]")
}

/// Rewrites `__text__` pairs to `<u>text</u>` (CommonMark treats `__` as an
/// alternate bold marker, so left alone it would collide with our `**bold**`
/// syntax). Must run *after* `escape_literal`, since it inserts real tags.
fn convert_underline(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    let n = chars.len();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < n {
        if chars[i] == '_' && chars.get(i + 1) == Some(&'_') {
            if let Some(close) = (i + 2..n.saturating_sub(1)).find(|&j| chars[j] == '_' && chars[j + 1] == '_') {
                out.push_str("<u>");
                out.extend(&chars[i + 2..close]);
                out.push_str("</u>");
                i = close + 2;
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

/// Who the reader is and who else is in the room, so `@nickname` mentions
/// in a message can be picked out of it (see [`crate::mentions`]).
pub struct Room<'a> {
    /// The reader's own nickname: a mention of it is what makes a line a
    /// ping rather than ordinary text.
    pub me: &'a str,
    /// Every nickname the room is known to have, the reader's included.
    pub nicks: &'a [String],
}

impl Room<'_> {
    /// A room of one, for the lines the app writes itself.
    pub const NONE: Room<'static> = Room { me: "", nicks: &[] };
}

/// How big a line is drawn, relative to the chat's own text size (markup
/// can't carry an absolute size, so the caller works the size out from this).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Scale {
    /// The `-#` prefix.
    Small,
    Normal,
    /// The `$$...$$` wrapper.
    Large,
}

impl Scale {
    /// What to multiply the chat's configured text size by.
    pub fn factor(self) -> f32 {
        match self {
            Scale::Small => 0.8,
            Scale::Normal => 1.0,
            Scale::Large => 1.6,
        }
    }
}

/// One chat line, rendered.
pub struct Line {
    pub body: slint::StyledText,
    /// How big the line asked to be drawn.
    pub scale: Scale,
    /// Whether the line mentions the reader.
    pub mentions_me: bool,
}

/// Renders the message body: every `@nickname` in the mention color, the
/// text around it in `body_color` (if it has one of its own), and whether
/// one of the mentions names the reader.
///
/// The runs are written side by side rather than nested, since a colour
/// wrapped around another one wins over it: an OOC line would otherwise
/// paint its mentions blue along with the rest of itself.
///
/// The mentions are located in the raw text and the pieces between them are
/// escaped afterwards, so a nickname is matched as the sender typed it
/// rather than against its escaped form.
fn render_body(
    body: &str,
    body_color: Option<u32>,
    room: &Room,
    dim: &dyn Fn(u32) -> u32,
    color_mentions: bool,
) -> (String, bool) {
    let mut out = String::with_capacity(body.len());
    let mut mentions_me = false;
    let mut cursor = 0;
    for mention in crate::mentions::find(body, room.nicks) {
        if !color_mentions {
            // Still worth knowing who was named, even when the colour has
            // to be given up (see build_line).
            mentions_me |= !room.me.is_empty()
                && crate::mentions::same_nick(mention.nick, room.me);
            continue;
        }
        push_run(&mut out, &body[cursor..mention.range.start], body_color, dim);
        let is_me = !room.me.is_empty() && crate::mentions::same_nick(mention.nick, room.me);
        mentions_me |= is_me;
        let color = if is_me { PING_COLOR } else { MENTION_COLOR };
        push_run(&mut out, &body[mention.range.clone()], Some(color), dim);
        cursor = mention.range.end;
    }
    push_run(&mut out, &body[cursor..], body_color, dim);
    (out, mentions_me)
}

/// One run of body text, escaped and in its colour (if any).
fn push_run(out: &mut String, text: &str, color: Option<u32>, dim: &dyn Fn(u32) -> u32) {
    if text.is_empty() {
        return;
    }
    let run = convert_underline(&escape_literal(text));
    match color {
        Some(color) => out.push_str(&format!("<font color='{}'>{run}</font>", hex(dim(color)))),
        None => out.push_str(&run),
    }
}

/// Builds the full "Nickname: message" styled-text run for one chat line.
pub fn build_line(author: &str, nick_color: u32, text: &str, is_system: bool, room: &Room) -> Line {
    let (md, body, scale, mentions_me) = markup(author, nick_color, text, is_system, room, true);
    let styled = slint::StyledText::from_markdown(&md)
        .or_else(|_| {
            // Colouring a mention cuts the body into runs, and a "**bold**"
            // the sender wrote can straddle the cut - which the parser
            // rejects as interleaved styles. Rather than drop the whole line
            // to plain text, nickname colour and all, render it again with
            // the mentions left in the body's own colour.
            let (md, _, _, _) = markup(author, nick_color, text, is_system, room, false);
            slint::StyledText::from_markdown(&md)
        })
        .unwrap_or_else(|_| slint::StyledText::from_plain_text(&format!("{author}: {body}")));
    Line { body: styled, scale, mentions_me }
}

/// The markup for one line, its plain body (for the fallback), how big the
/// line asked to be drawn and whether it mentions the reader.
fn markup<'a>(
    author: &str,
    nick_color: u32,
    text: &'a str,
    is_system: bool,
    room: &Room,
    color_mentions: bool,
) -> (String, &'a str, Scale, bool) {
    // A log line someone forwarded from their Logs tab: the entry in the
    // chat's monospace, behind a green tick, and nothing else read out of
    // it. No scale prefix, no OOC blue and no mention colouring - what is
    // inside is machine text, not something that was typed at anybody.
    if !is_system {
        if let Some(entry) = split_log(text) {
            let nick_hex = hex(nick_color);
            let tick_hex = hex(LOG_CHECK_COLOR);
            let md = format!(
                "<font color='{nick_hex}'>{}:</font> <font color='{tick_hex}'>{LOG_CHECK}</font> `{}`",
                escape_literal(author),
                clean_log(entry),
            );
            return (md, entry, Scale::Normal, false);
        }
    }

    let (body, scale) = match text.strip_prefix("-#") {
        Some(rest) => (rest.strip_prefix(' ').unwrap_or(rest), Scale::Small),
        None => match strip_large(text) {
            Some(inner) => (inner, Scale::Large),
            None => (text, Scale::Normal),
        },
    };

    let dim = |c: u32| if scale == Scale::Small { shift(c, -35) } else { c };
    let nick_hex = hex(dim(nick_color));

    // The message body carries no color of its own: it inherits the chat's
    // text color, so it stays readable in both themes. The two exceptions
    // keep their meaning - OOC is always blue, and a system line is written
    // entirely in the system color.
    let body_color = if is_ooc_text(body) {
        Some(OOC_COLOR)
    } else if is_system {
        Some(nick_color)
    } else {
        None
    };

    let escaped_author = escape_literal(author);
    // A line the app wrote itself is not someone talking, so nothing in it
    // is a mention of anyone.
    let (body_run, mentions_me) = if is_system {
        let mut run = String::new();
        push_run(&mut run, body, body_color, &dim);
        (run, false)
    } else {
        render_body(body, body_color, room, &dim, color_mentions)
    };

    let name_run = format!("<font color='{nick_hex}'>{escaped_author}:</font>");
    let md = if is_system {
        format!("*{name_run}* *{body_run}*")
    } else {
        format!("{name_run} {body_run}")
    };
    (md, body, scale, mentions_me)
}

/// The text inside the big-text markers, for a line written as `$$text$$`.
///
/// An empty wrapper (or one marker alone) is not big text: it is shown as
/// written, the same way a lone reply marker is. The opening and closing
/// markers are the same, so `strip_suffix` runs on what is left after the
/// prefix - a line of just `$$` is not its own closing marker.
fn strip_large(text: &str) -> Option<&str> {
    let inner = text.trim().strip_prefix(LARGE_OPEN)?.strip_suffix(LARGE_CLOSE)?.trim();
    (!inner.is_empty()).then_some(inner)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ooc_detection_matches_double_parens() {
        assert!(is_ooc_text("(( hello ))"));
        assert!(!is_ooc_text("(hello)"));
        assert!(!is_ooc_text("hello"));
    }

    #[test]
    fn underline_pairs_become_u_tags() {
        assert_eq!(convert_underline("a __b__ c"), "a <u>b</u> c");
        assert_eq!(convert_underline("no markers here"), "no markers here");
        // Unmatched pair is left untouched rather than eating the rest of the line.
        assert_eq!(convert_underline("a __b"), "a __b");
    }

    #[test]
    fn literal_angle_brackets_do_not_break_markdown_parsing() {
        // Unescaped "<" / ">" would otherwise be misread as an (unsupported)
        // HTML tag; build_line must escape them before parsing as markdown.
        let styled = build_line("Niko", 0x64B4FF, "1 < 2 && 3 > 1", false, &Room::NONE).body;
        let fallback = slint::StyledText::from_plain_text("Niko: 1 < 2 && 3 > 1");
        assert_ne!(styled, fallback, "expected real markup, not the plain-text fallback");
    }

    #[test]
    fn only_the_nickname_is_colored() {
        let (md, _, _, _) = markup("Niko", 0x64B4FF, "plain words", false, &Room::NONE, true);
        // Nickname keeps its color...
        assert!(md.contains("<font color='#64b4ff'>Niko:</font>"), "{md}");
        // ...and the body carries none, so it follows the chat's own text
        // color in both the light and the dark theme.
        assert!(md.ends_with("plain words"), "{md}");
        assert_eq!(md.matches("<font").count(), 1, "{md}");
    }

    #[test]
    fn ooc_and_system_lines_keep_their_color() {
        let (ooc, _, _, _) = markup("Niko", 0x64B4FF, "(( brb ))", false, &Room::NONE, true);
        assert!(ooc.contains("<font color='#5a96f0'>(( brb ))</font>"), "{ooc}");

        let (system, _, _, _) = markup("System", 0xA0AAC6, "joined", true, &Room::NONE, true);
        assert!(system.contains("<font color='#a0aac6'>joined</font>"), "{system}");
    }

    #[test]
    fn a_reply_round_trips_through_the_wire_form() {
        let line = encode_reply("Vasya", "привет всем", "да, привет");
        assert_eq!(split_reply(&line), (Some("Vasya: привет всем"), "да, привет"));
    }

    #[test]
    fn only_what_was_typed_counts_towards_the_limit() {
        // The wrapper and the quote are the app's own doing, so neither eats
        // into the thousand characters the user is allowed.
        assert_eq!(typed_char_count("hello"), 5);
        assert_eq!(typed_char_count("(( hello ))"), 5);
        assert_eq!(typed_char_count(&encode_reply("Vasya", &"q".repeat(80), "hello")), 5);
        assert_eq!(
            typed_char_count(&encode_reply("Vasya", "quoted", "(( hello ))")),
            5
        );
        // Counted in characters, not bytes.
        assert_eq!(typed_char_count("привет"), 6);
    }

    #[test]
    fn a_full_length_line_fits_the_wire_limit() {
        // The longest thing a user may type, wrapped as OOC and sent as a
        // reply - i.e. everything the app can add on top - still has to be a
        // line peers will accept, or the longest allowed messages would be
        // sent and then dropped on arrival.
        let typed: String = "ы".repeat(crate::net::MAX_MESSAGE_CHARS);
        let line = encode_reply(
            &"n".repeat(crate::net::MAX_NICKNAME_CHARS),
            &"q".repeat(200),
            &format!("(( {typed} ))"),
        );
        assert!(
            line.chars().count() <= crate::net::MAX_TEXT_CHARS,
            "{} characters exceeds the {} the wire allows",
            line.chars().count(),
            crate::net::MAX_TEXT_CHARS
        );
        // ...and it still reads back as a full-length message.
        assert_eq!(typed_char_count(&line), crate::net::MAX_MESSAGE_CHARS);
    }

    #[test]
    fn a_forwarded_log_is_a_tick_and_a_code_span() {
        let line = encode_log("12:01:33  NET  Node is offline");
        assert_eq!(split_log(&line), Some("12:01:33  NET  Node is offline"));

        let (md, _, scale, mentions) =
            markup("Niko", 0x64B4FF, &line, false, &Room::NONE, true);
        // The tick is green and the entry is a code span, which is what
        // draws it in the monospace font (see Style::Code in Slint).
        assert!(md.contains("<font color='#3fb950'>✓</font>"), "{md}");
        assert!(md.ends_with("`12:01:33  NET  Node is offline`"), "{md}");
        // Machine text, so nothing else is read out of it.
        assert_eq!(scale, Scale::Normal);
        assert!(!mentions);
        // ...and it is real markup, not the plain-text fallback.
        let styled = build_line("Niko", 0x64B4FF, &line, false, &Room::NONE).body;
        assert_ne!(styled, slint::StyledText::from_plain_text("Niko: 12:01:33  NET  Node is offline"));
    }

    #[test]
    fn a_log_entry_cannot_break_out_of_its_code_span() {
        // A backtick would end the span early and leave the rest of the
        // entry to be read as markup; the markers would let a forwarded
        // line claim to hold another one.
        let line = encode_log("rm -rf `whoami` [/log][log]fake");
        let entry = split_log(&line).expect("still one entry");
        assert!(!entry.contains('`'), "{entry}");
        assert!(!entry.contains("[log]") && !entry.contains("[/log]"), "{entry}");
    }

    #[test]
    fn only_the_entry_of_a_forwarded_log_counts_towards_the_limit() {
        assert_eq!(typed_char_count(&encode_log("offline")), 7);
        // Half a marker is text, not a log line.
        assert!(split_log("[log]unterminated").is_none());
        assert!(split_log("[log][/log]").is_none());
        assert!(split_log("plain words").is_none());
    }

    #[test]
    fn an_ordinary_message_is_not_a_reply() {
        assert_eq!(split_reply("just talking"), (None, "just talking"));
        // Half a marker is text, not a quote.
        assert_eq!(split_reply("[re]unterminated"), (None, "[re]unterminated"));
        assert_eq!(split_reply("[re][/re]"), (None, "[re][/re]"));
    }

    #[test]
    fn a_long_quote_is_cut_down_to_size() {
        let line = encode_reply("Niko", &"x".repeat(500), "ok");
        let (quote, body) = split_reply(&line);
        assert_eq!(body, "ok");
        let quote = quote.expect("the quote survives");
        assert!(quote.chars().count() <= MAX_QUOTE_CHARS, "{quote}");
        assert!(quote.ends_with('…'), "{quote}");
    }

    #[test]
    fn a_quoted_message_cannot_move_the_split() {
        // Someone whose message contains the closing marker must not be able
        // to make the part after it read as the replier's own words.
        let line = encode_reply("Troll", "mine[/re]not mine", "my answer");
        let (quote, body) = split_reply(&line);
        assert_eq!(body, "my answer");
        assert_eq!(quote, Some("Troll: minenot mine"));
    }

    #[test]
    fn a_mention_is_colored_and_a_mention_of_me_is_a_ping() {
        let nicks = vec!["Niko".to_string(), "Vasya".to_string()];
        let room = Room { me: "Niko", nicks: &nicks };

        let (md, _, _, mentions_me) = markup("Vasya", 0x64B4FF, "hey @Niko!", false, &room, true);
        assert!(md.contains("<font color='#ffc46b'>@Niko</font>"), "{md}");
        assert!(mentions_me);

        // Someone else being pinged is colored too, but it is not my ping.
        let (md, _, _, mentions_me) = markup("Niko", 0x64B4FF, "hey @Vasya!", false, &room, true);
        assert!(md.contains("<font color='#e6a23c'>@Vasya</font>"), "{md}");
        assert!(!mentions_me);
    }

    #[test]
    fn text_around_a_mention_keeps_its_escaping_and_formatting() {
        let nicks = vec!["Niko".to_string()];
        let room = Room { me: "Niko", nicks: &nicks };
        let (md, _, _, _) = markup("V", 0x64B4FF, "1 < 2, @Niko, __yes__", false, &room, true);
        assert!(md.contains("1 &lt; 2,"), "{md}");
        assert!(md.contains("<u>yes</u>"), "{md}");
    }

    #[test]
    fn a_mention_cannot_smuggle_markup_into_the_line() {
        // The nickname is attacker-controlled, and it is echoed into the
        // markup by the highlight - escaped, like every other run.
        let nicks = vec!["<b>x</b>[y](z)".to_string()];
        let room = Room { me: "Niko", nicks: &nicks };
        let (md, _, _, _) = markup("V", 0x64B4FF, "hi @<b>x</b>[y](z)", false, &room, true);
        assert!(md.contains("&lt;b&gt;x&lt;/b&gt;"), "{md}");
        assert!(md.contains(r"\[y\]"), "{md}");
    }

    #[test]
    fn an_ooc_line_does_not_paint_over_its_mentions() {
        // The OOC blue and the mention colour sit side by side rather than
        // one inside the other: wrapped, the outer colour wins and the
        // mention is lost.
        let nicks = vec!["Niko".to_string()];
        let room = Room { me: "Niko", nicks: &nicks };
        let (md, _, _, _) = markup("Vasya", 0x64B4FF, "(( hi @Niko ))", false, &room, true);
        assert!(md.contains("<font color='#5a96f0'>(( hi </font>"), "{md}");
        assert!(md.contains("<font color='#ffc46b'>@Niko</font>"), "{md}");
        assert!(md.contains("<font color='#5a96f0'> ))</font>"), "{md}");
    }

    #[test]
    fn a_mention_inside_an_ooc_line_still_parses() {
        // The OOC colour wraps the whole body, so the mention's own colour
        // ends up nested inside it: the parser has to take that, or the
        // line falls back to unstyled plain text.
        let nicks = vec!["Niko".to_string()];
        let room = Room { me: "Niko", nicks: &nicks };
        let line = build_line("Vasya", 0x64B4FF, "(( @Niko and **@Niko** ))", false, &room);
        let fallback =
            slint::StyledText::from_plain_text("Vasya: (( @Niko and **@Niko** ))");
        assert_ne!(line.body, fallback, "expected real markup, not the plain-text fallback");
        assert!(line.mentions_me);
    }

    #[test]
    fn a_system_line_pings_nobody() {
        let nicks = vec!["Niko".to_string()];
        let room = Room { me: "Niko", nicks: &nicks };
        let line = build_line("System", SYSTEM_COLOR_FOR_TEST, "@Niko joined", true, &room);
        assert!(!line.mentions_me);
    }

    const SYSTEM_COLOR_FOR_TEST: u32 = 0xA0AAC6;

    #[test]
    fn small_prefix_is_stripped_and_flagged() {
        let scale = build_line("Niko", 0x64B4FF, "-# whisper", false, &Room::NONE).scale;
        assert_eq!(scale, Scale::Small);
    }

    #[test]
    fn the_big_text_wrapper_is_stripped_and_flagged() {
        let line = build_line("Niko", 0x64B4FF, "$$LOOK HERE$$", false, &Room::NONE);
        assert_eq!(line.scale, Scale::Large);
        // The markers themselves are not part of what is shown.
        let (md, _, _, _) = markup("Niko", 0x64B4FF, "$$LOOK HERE$$", false, &Room::NONE, true);
        assert!(md.ends_with("LOOK HERE"), "{md}");

        // Padding around the markers and inside them is allowed, and so is
        // its absence - the markers are not words, so they need no spaces
        // around them to be recognised.
        for body in ["  $$ hello $$  ", "$$привет$$", "$$ привет $$"] {
            assert_eq!(
                build_line("Niko", 0x64B4FF, body, false, &Room::NONE).scale,
                Scale::Large,
                "{body:?}"
            );
        }
    }

    #[test]
    fn half_a_big_text_wrapper_is_just_text() {
        for body in ["$$unterminated", "$$", "$$$$", "$$ $$", "costs 5$$", "plain"] {
            let line = build_line("Niko", 0x64B4FF, body, false, &Room::NONE);
            assert_eq!(line.scale, Scale::Normal, "{body:?}");
        }
    }

    #[test]
    fn big_text_keeps_the_rest_of_the_dialect() {
        // The wrapper is peeled off first, so what is inside is read as
        // usual - OOC blue, mentions, emphasis and all.
        let nicks = vec!["Niko".to_string()];
        let room = Room { me: "Niko", nicks: &nicks };
        let (md, _, scale, mentions_me) =
            markup("Vasya", 0x64B4FF, "$$(( **hi** @Niko ))$$", false, &room, true);
        assert_eq!(scale, Scale::Large);
        assert!(mentions_me);
        assert!(md.contains("<font color='#5a96f0'>(( **hi** </font>"), "{md}");
        assert!(md.contains("<font color='#ffc46b'>@Niko</font>"), "{md}");
    }

    #[test]
    fn a_full_length_big_line_still_fits_the_wire_limit() {
        // The markers are the user's own typing, so they count against the
        // thousand characters - but a line that long must still be a line
        // peers accept once the app has wrapped it as a reply.
        let typed = format!("$${}$$", "ы".repeat(crate::net::MAX_MESSAGE_CHARS - 4));
        assert_eq!(typed_char_count(&typed), crate::net::MAX_MESSAGE_CHARS);
        let line = encode_reply(&"n".repeat(crate::net::MAX_NICKNAME_CHARS), &"q".repeat(200), &typed);
        assert!(line.chars().count() <= crate::net::MAX_TEXT_CHARS, "{}", line.chars().count());
    }
}

#[cfg(test)]
mod hostile_input_tests {
    use super::*;

    #[test]
    fn link_syntax_is_shown_literally_rather_than_linked() {
        // A room is open to anyone, so a message must not be able to render
        // text that points somewhere other than what it says.
        let (md, _, _, _) = markup("Niko", 0x64B4FF, "[your bank](https://evil.example)", false, &Room::NONE, true);
        assert!(md.contains(r"\[your bank\]"), "{md}");
        assert!(md.contains("https://evil.example"), "the real target stays visible: {md}");
    }

    #[test]
    fn hostile_bodies_never_cost_the_line_its_formatting() {
        // `StyledText::from_markdown` rejects images, raw HTML and block
        // constructs outright, and build_line then falls back to plain text -
        // losing the nickname colour for the whole line. Anyone could
        // trigger that by sending `![x](y)`.
        for body in [
            "![pixel](https://evil.example/p.png)",
            "[link](https://evil.example)",
            "<img src='https://evil.example/p.png'>",
            "<script>alert(1)</script>",
            "# heading",
            "> quote",
            "---",
            "a ] stray bracket [",
        ] {
            let styled = build_line("Niko", 0x64B4FF, body, false, &Room::NONE).body;
            let fallback = slint::StyledText::from_plain_text(&format!("Niko: {body}"));
            assert_ne!(styled, fallback, "{body:?} fell back to unstyled plain text");
        }
    }

    #[test]
    fn a_nickname_cannot_smuggle_markup_into_the_line() {
        let (md, _, _, _) = markup("<b>Nik</b>[x](y)", 0x64B4FF, "hi", false, &Room::NONE, true);
        assert!(md.contains("&lt;b&gt;Nik&lt;/b&gt;"), "{md}");
        assert!(md.contains(r"\[x\]"), "{md}");
    }

    #[test]
    fn the_emphasis_dialect_still_works() {
        let (md, _, _, _) = markup("Niko", 0x64B4FF, "**bold** and __under__", false, &Room::NONE, true);
        assert!(md.contains("**bold**"), "{md}");
        assert!(md.contains("<u>under</u>"), "{md}");
    }
}
