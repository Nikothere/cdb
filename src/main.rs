mod color;
mod config;
mod keybind;
mod ipc;
mod markdown;
mod mentions;
mod net;
#[cfg(test)]
mod netcheck;
mod winfocus;

slint::include_modules!();

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use color::{color_to_u32, u32_to_color};
use net::{NetCommand, NetEvent, PeerSnapshot, Profile, short_id};
use slint::{Model, VecModel};
use tokio::sync::mpsc as tokio_mpsc;

const PEER_ID_COOLDOWN: Duration = Duration::from_secs(60);
const RATE_LIMIT_WINDOW: Duration = Duration::from_secs(3);
const RATE_LIMIT_MAX_MESSAGES: usize = 4;
const RATE_LIMIT_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_HISTORY: usize = 1000;

/// How long to wait, at exit, for the network task to say goodbye to the
/// room before the process goes away.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(2);

const SYSTEM_COLOR: u32 = 0xA0AAC6;

/// The red a blocking system notice is written in - the "you are not in a
/// group" line, above all. Markup carries a fixed colour rather than a
/// palette role, so this one has to read on a light and a dark background
/// alike; the row behind it is tinted too (see `is_alert` in ChatRow).
const ALERT_COLOR: u32 = 0xE5484D;

/// What the chat says while the user is in no group, and why the message box
/// is closed. Shown on startup and again whenever a group is left.
const NO_GROUP_NOTICE: &str =
    "You are not in a group. Open the Groups tab to create one, join one, \
     or paste an invite code - until then you cannot send or receive messages.";

thread_local! {
    /// Populated once in `main`, read back by the network-event notifier
    /// (see `drain_network_events`) every time it is woken up on the UI thread.
    static APP: RefCell<Option<Rc<RefCell<AppState>>>> = RefCell::new(None);
}

/// Set while a drain is already queued on the UI thread.
///
/// In a thirty-person room the network task emits a lot of events, and the
/// old notifier posted a closure to the event loop for every single one even
/// though each drain empties the whole queue. This collapses a burst into one
/// wake-up.
static WAKE_QUEUED: AtomicBool = AtomicBool::new(false);

struct AppState {
    ui: AppWindow,
    messages: Rc<VecModel<MessageRow>>,
    peers_model: Rc<VecModel<PeerRow>>,
    groups_model: Rc<VecModel<GroupRow>>,
    /// The starred subset of `groups_model`, which is what the chat-tab strip
    /// under the main tabs is drawn from.
    bookmarks_model: Rc<VecModel<GroupRow>>,

    groups: Vec<String>,
    /// Groups starred for the chat-tab strip, in the order they were starred.
    /// Always a subset of `groups`: forgetting a group forgets its star too.
    bookmarks: Vec<String>,
    /// Colours the user put on authors from the chat's context menu, keyed by
    /// `mark_key` (the lower-cased nickname). A list rather than a map
    /// because it is small, kept in insertion order, and goes to the config
    /// as pairs (see `config::Config::author_marks`).
    author_marks: Vec<(String, u32)>,
    /// The group the user is in, or `None` when they are in none - which is
    /// where every launch starts, and where leaving a group puts them back.
    /// The UI shows "none" for it and closes the message box.
    room: Option<String>,

    /// Nicknames of everyone else in the room: what `@` offers to complete,
    /// and what tells a mention in a message from an ordinary word.
    peer_nicks: Vec<String>,
    /// The names currently offered under the message box.
    mentions_model: Rc<VecModel<slint::SharedString>>,

    /// Live identity: the key the node runs under, kept so a restart under a
    /// new seed can be persisted.
    identity_key_hex: String,

    cmd_tx: tokio_mpsc::UnboundedSender<NetCommand>,
    evt_rx: mpsc::Receiver<NetEvent>,

    last_identity_change: Option<Instant>,
    recent_sends: Vec<Instant>,
    timeout_until: Option<Instant>,

    /// Coalesces the "scroll to the newest message" request: one timer
    /// restarted per message instead of one timer created per message.
    scroll_timer: slint::Timer,

    binds: keybind::Binds,
    /// `None` if there is no X server to talk to (then window activation
    /// is left to the window manager's own behaviour).
    focus: Option<Arc<winfocus::WindowFocus>>,
}

impl AppState {
    /// The nickname as it goes out on the wire: never empty, and capped to
    /// what a peer is allowed to send, so what the sender sees matches what
    /// everyone else will accept.
    fn effective_nickname(&self) -> String {
        let typed = self.ui.get_nickname().to_string();
        let nick: String = typed.trim().chars().take(net::MAX_NICKNAME_CHARS).collect();
        if nick.trim().is_empty() { "Anonymous".to_string() } else { nick }
    }

    fn profile(&self) -> Profile {
        Profile {
            nickname: self.effective_nickname(),
            nick_color: color_to_u32(self.ui.get_nick_color()),
        }
    }

    fn send_announce(&self) {
        let _ = self.cmd_tx.send(NetCommand::Announce { profile: self.profile() });
    }

    /// Snapshots every Settings-tab field into `config::Config` and writes
    /// it to disk, so the next launch starts from where this one left off.
    fn save_config(&self) {
        config::Config {
            nickname: self.ui.get_nickname().to_string(),
            nick_color: color_to_u32(self.ui.get_nick_color()),
            overlay_opacity: self.ui.get_overlay_opacity(),
            overlay_bg: color_to_u32(self.ui.get_overlay_bg()),
            message_text_size: self.ui.get_message_text_size(),
            hide_timestamps: self.ui.get_hide_timestamps(),
            always_on_top: self.ui.get_always_on_top_setting(),
            x11_overlay_mode: self.ui.get_x11_overlay_mode(),
            dark_theme: self.ui.get_dark_theme(),
            peer_seed: self.ui.get_peer_seed().to_string(),
            identity_key: self.identity_key_hex.clone(),
            groups: self.groups.clone(),
            bookmarks: self.bookmarks.clone(),
            author_marks: self.author_marks.clone(),
            // This build has no built-in room to leave behind.
            dropped_legacy_global: true,
            hotkey_bind: self.ui.get_hotkey_bind().to_string(),
        }
        .save();
    }

    fn push_system(&mut self, text: impl Into<String>) {
        self.push_row("System", SYSTEM_COLOR, &text.into(), true);
    }

    /// A system line the user is meant to act on, in red: it says why
    /// something they tried did not happen.
    fn push_alert(&mut self, text: impl Into<String>) {
        self.push_row("System", ALERT_COLOR, &text.into(), true);
    }

    /// Records which group the user is in (`None` for none at all) and tells
    /// the UI: the room label, whether the message box is open, and which row
    /// in the Groups tab is the current one.
    fn set_room(&mut self, room: Option<String>) {
        self.room = room;
        match &self.room {
            Some(room) => {
                self.ui.set_room(room.clone().into());
                self.ui.set_in_group(true);
            }
            None => {
                // Not a room name anyone can have: `normalize_room` trims,
                // and the Groups tab refuses an empty name.
                self.ui.set_room("none".into());
                self.ui.set_in_group(false);
                self.ui.set_invite_ticket("".into());
            }
        }
        self.rebuild_groups_model();
    }

    /// The name an author mark is filed under: the nickname, folded the same
    /// way `mentions::same_nick` folds it, so a mark put on "Niko" still
    /// finds the lines "niko" writes.
    fn mark_key(author: &str) -> String {
        author.trim().to_lowercase()
    }

    /// The colour the user put on `author`, if they put one on them. System
    /// lines are never marked: the app wrote them, not a person, and their
    /// own colouring (an alert above all) is what they are read by.
    fn author_mark(&self, author: &str, is_system: bool) -> Option<u32> {
        if is_system {
            return None;
        }
        let key = Self::mark_key(author);
        self.author_marks
            .iter()
            .find(|(marked, _)| *marked == key)
            .map(|(_, color)| *color)
    }

    /// Puts a colour on everything `author` writes, replacing whatever colour
    /// they were marked with before, and re-tints the lines already in the
    /// chat so the mark is not only on what they say next.
    fn mark_author(&mut self, author: &str, color: u32) {
        let key = Self::mark_key(author);
        if key.is_empty() {
            return;
        }
        match self.author_marks.iter_mut().find(|(marked, _)| *marked == key) {
            Some(entry) => entry.1 = color,
            None => self.author_marks.push((key, color)),
        }
        self.restyle_marked_rows();
        self.save_config();
    }

    /// Takes the mark off `author` again.
    fn unmark_author(&mut self, author: &str) {
        let key = Self::mark_key(author);
        let before = self.author_marks.len();
        self.author_marks.retain(|(marked, _)| *marked != key);
        if self.author_marks.len() == before {
            return;
        }
        self.restyle_marked_rows();
        self.save_config();
    }

    /// Walks the chat and re-reads every row's mark. Called after a mark is
    /// added or removed: a row carries the colour as a value (the list is
    /// what the UI draws from), so the rows already in it have to be told.
    fn restyle_marked_rows(&mut self) {
        for index in 0..self.messages.row_count() {
            let Some(mut row) = self.messages.row_data(index) else { continue };
            let mark = self.author_mark(&row.author.to_string(), row.is_system);
            let marked = mark.is_some();
            let mark_color = u32_to_color(mark.unwrap_or_default());
            // Only write the row back when something about it actually
            // changed: `set_row_data` makes the list re-lay-out the row.
            if row.marked == marked && (!marked || row.mark_color == mark_color) {
                continue;
            }
            row.marked = marked;
            row.mark_color = mark_color;
            self.messages.set_row_data(index, row);
        }
    }

    fn push_row(&mut self, author: &str, nick_color: u32, text: &str, is_system: bool) {
        // A line longer than anyone is allowed to type is not shown at all.
        // The limit is refused at the message box on the way out, so this
        // only ever catches a peer who worked around it on their side.
        if !is_system && markdown::typed_char_count(text) > net::MAX_MESSAGE_CHARS {
            return;
        }
        // A reply arrives as one line with the quoted message in front of it;
        // the quote is drawn separately, so only the body is rendered here -
        // and only the body is what "Copy" copies or a further reply quotes.
        let (quote, body_text) = markdown::split_reply(text);
        // A line the app wrote itself mentions nobody, so it does not need
        // the room's names worked out for it.
        let me = self.effective_nickname();
        let nicks = if is_system { Vec::new() } else { self.room_nicks() };
        let room = if is_system {
            markdown::Room::NONE
        } else {
            markdown::Room { me: &me, nicks: &nicks }
        };
        let line = markdown::build_line(author, nick_color, body_text, is_system, &room);
        let base_size = self.ui.get_message_text_size();
        let mark = self.author_mark(author, is_system);
        let row = MessageRow {
            timestamp: current_time().into(),
            body: line.body,
            font_size: base_size * line.scale.factor(),
            is_system,
            // The colour is what `push_alert` passes and nothing else uses,
            // so it is also what marks the row as one (the tint behind it is
            // drawn in ChatRow, which cannot read the markup's colours).
            is_alert: is_system && nick_color == ALERT_COLOR,
            author: author.into(),
            text: body_text.into(),
            quote: quote.unwrap_or_default().into(),
            mentions_me: line.mentions_me,
            marked: mark.is_some(),
            mark_color: u32_to_color(mark.unwrap_or_default()),
        };
        // Taken before the row lands, while the list still has the layout the
        // reader is looking at: someone who scrolled up to read something is
        // left where they are instead of being dragged down to the new line.
        self.ui.invoke_chat_note_incoming(line.mentions_me);
        self.messages.push(row);
        while self.messages.row_count() > MAX_HISTORY {
            self.messages.remove(0);
        }
        self.queue_scroll();
    }

    /// Hands the queued scroll to the UI a frame later, once the appended row
    /// has a height. Restarting one timer coalesces a burst of arrivals into a
    /// single scroll, instead of leaving a timer behind per message.
    fn queue_scroll(&self) {
        let ui = self.ui.clone_strong();
        self.scroll_timer.start(
            slint::TimerMode::SingleShot,
            Duration::from_millis(16),
            move || ui.invoke_chat_apply_incoming(),
        );
    }

    /// Updates the "n / 1000" counter beside the message box for `text`.
    ///
    /// Counted here rather than in Slint because the limit is enforced in
    /// characters, while Slint's own `character-count` counts graphemes -
    /// which would leave the counter and the refusal disagreeing. Trailing
    /// whitespace does not count, because it is not sent either.
    fn set_input_length(&self, text: &str) {
        self.ui.set_message_chars(text.trim().chars().count() as i32);
    }

    /// Empties the message box, counter included.
    fn clear_message_input(&self) {
        self.ui.set_message_input("".into());
        self.set_input_length("");
    }

    /// Clears the "replying to" state, so the next message is an ordinary one.
    fn clear_reply(&self) {
        self.ui.set_reply_author("".into());
        self.ui.set_reply_text("".into());
    }

    /// Every nickname in the room, the user's own first: what a `@mention`
    /// in a message is matched against.
    fn room_nicks(&self) -> Vec<String> {
        let mut nicks = vec![self.effective_nickname()];
        for nick in &self.peer_nicks {
            if !nicks.iter().any(|known| mentions::same_nick(known, nick)) {
                nicks.push(nick.clone());
            }
        }
        nicks
    }

    /// Refreshes the names offered under the message box for the `@token`
    /// being typed, if there is one. Only other people are offered: there is
    /// no point in pinging yourself.
    fn update_mention_suggestions(&mut self, text: &str) {
        let suggestions = match mentions::trailing_mention(text) {
            Some((_, query)) => mentions::candidates(
                &self.peer_nicks,
                query,
                mentions::MAX_SUGGESTIONS,
            )
            .into_iter()
            .map(slint::SharedString::from)
            .collect(),
            None => Vec::new(),
        };
        self.ui.set_mention_index(0);
        self.mentions_model.set_vec(suggestions);
    }

    /// Puts the picked name in the message box, in place of the `@token`
    /// that was being typed, and leaves the cursor after it.
    fn apply_mention(&mut self, index: i32) {
        let Ok(index) = usize::try_from(index) else { return };
        let Some(nick) = self.mentions_model.row_data(index) else { return };
        let completed = mentions::complete(&self.ui.get_message_input().to_string(), &nick);
        // A byte offset, which is what Slint's selection offsets are, and
        // the end of the text, which is where the completion leaves off.
        let cursor = completed.len() as i32;
        self.close_mention_suggestions();
        self.set_input_length(&completed);
        self.ui.invoke_set_chat_input(completed.into(), cursor);
    }

    fn close_mention_suggestions(&mut self) {
        self.ui.set_mention_index(0);
        self.mentions_model.set_vec(Vec::new());
    }

    /// Replaces the participant list in one go.
    ///
    /// The network task now sends the whole list whenever it actually
    /// changes, so this no longer runs once per peer event - and, notably,
    /// no longer runs on every incoming message.
    fn set_peers(&mut self, peers: Vec<PeerSnapshot>) {
        // Kept apart from the labels below, which carry the Peer ID too: a
        // mention is written with the nickname alone.
        self.peer_nicks.clear();
        for nick in peers.iter().filter_map(|peer| peer.nickname.as_deref()) {
            let nick = nick.trim();
            // Two people under the same name are one name to mention.
            if !nick.is_empty() && !self.peer_nicks.iter().any(|known| mentions::same_nick(known, nick)) {
                self.peer_nicks.push(nick.to_string());
            }
        }
        self.peers_model.set_vec(
            peers
                .iter()
                .map(|peer| {
                    let label = match &peer.nickname {
                        Some(n) if !n.trim().is_empty() => {
                            format!("{n} ({})", short_id(&peer.node_id))
                        }
                        _ => short_id(&peer.node_id),
                    };
                    PeerRow { label: label.into() }
                })
                .collect::<Vec<_>>(),
        );
        self.ui.set_participant_count(1 + peers.len() as i32);
    }

    fn clear_peers(&mut self) {
        self.set_peers(Vec::new());
    }

    fn rebuild_groups_model(&mut self) {
        let current = self.room.clone().unwrap_or_default();
        let row = |g: &String| GroupRow {
            name: g.clone().into(),
            is_current: !current.is_empty() && net::same_room(g, &current),
            bookmarked: self.is_bookmarked(g),
        };
        self.groups_model.set_vec(self.groups.iter().map(&row).collect::<Vec<_>>());
        // Built from `bookmarks` rather than filtered out of `groups`, so the
        // tabs sit in the order the user starred them.
        self.bookmarks_model.set_vec(self.bookmarks.iter().map(&row).collect::<Vec<_>>());
    }

    fn is_bookmarked(&self, room: &str) -> bool {
        self.bookmarks.iter().any(|b| net::same_room(b, room))
    }

    /// Stars a group for the chat-tab strip, or takes it off again.
    fn toggle_bookmark(&mut self, name: &str) {
        let name = net::normalize_room(name);
        if name.is_empty() {
            return;
        }
        if self.is_bookmarked(&name) {
            self.bookmarks.retain(|b| !net::same_room(b, &name));
        } else {
            // A starred group has to be a group the user has: the strip is a
            // shortcut into the list, not a second list of its own.
            self.remember_group(&name);
            self.bookmarks.push(name);
        }
        self.save_config();
        self.rebuild_groups_model();
    }

    /// Adds a group to the saved list, unless it is already there under some
    /// spelling of the same name.
    fn remember_group(&mut self, room: &str) {
        if !self.groups.iter().any(|g| net::same_room(g, room)) {
            self.groups.push(room.to_string());
            self.save_config();
        }
    }

    /// Drops a group from the user's own list. If it is the one they are in,
    /// they leave it too - the list is what they are in and what they can get
    /// back to, so a row that is gone must not keep them in the room.
    fn forget_group(&mut self, name: &str) {
        self.groups.retain(|g| !net::same_room(g, name));
        // A group that is gone has no tab in the strip either.
        self.bookmarks.retain(|b| !net::same_room(b, name));
        self.save_config();
        // Redrawn now rather than on the way back from the network task, so
        // the row goes the moment it is clicked away.
        self.rebuild_groups_model();
        if self.room.as_deref().is_some_and(|r| net::same_room(r, name)) {
            self.leave_current_room();
        }
    }

    /// Leaves the current group, which puts the user back in no group at all.
    fn leave_current_room(&mut self) {
        if self.room.is_none() {
            return;
        }
        let _ = self.cmd_tx.send(NetCommand::LeaveRoom { profile: self.profile() });
    }

    fn poll_network_events(&mut self) {
        while let Ok(event) = self.evt_rx.try_recv() {
            match event {
                NetEvent::IdentityReady { node_id, invite_ticket, room } => {
                    self.ui.set_peer_id(node_id.clone().into());
                    self.ui.set_invite_ticket(invite_ticket.into());
                    // Empty means the node came up in no room, which is how
                    // every launch starts.
                    self.set_room(net::room_or_none(Some(&room)));
                    self.clear_peers();
                    let short = short_id(&node_id);
                    self.push_system(format!("Your Peer ID: {short}"));
                }
                NetEvent::StatusChanged { online, status_text } => {
                    self.ui.set_online(online);
                    self.ui.set_status_text(status_text.into());
                }
                NetEvent::PeersUpdated { peers } => {
                    self.set_peers(peers);
                }
                NetEvent::MessageReceived { author, text, visual, .. } => {
                    self.push_row(&author, visual.nick_color, &text, false);
                }
                NetEvent::RoomSwitched { room, invite_ticket } => {
                    self.ui.set_invite_ticket(invite_ticket.into());
                    self.clear_peers();
                    // Joined through an invite code as well as from the list,
                    // so a group somebody invited us to is one we can get
                    // back to afterwards.
                    self.remember_group(&room);
                    self.set_room(Some(room.clone()));
                    self.push_system(format!("Joined group '{room}'"));
                }
                NetEvent::RoomLeft => {
                    let left = self.room.clone();
                    self.set_room(None);
                    self.clear_peers();
                    if let Some(room) = left {
                        self.push_system(format!("Left group '{room}'"));
                    }
                    self.push_alert(NO_GROUP_NOTICE);
                }
                NetEvent::SystemMessage(msg) => {
                    self.push_system(msg);
                }
            }
        }
    }

    fn join_room(&mut self, room: String) {
        if room.trim().is_empty() {
            return;
        }
        let _ = self.cmd_tx.send(NetCommand::SwitchRoom { room, profile: self.profile() });
    }

    fn peer_id_cooldown_remaining(&self) -> Option<Duration> {
        let last = self.last_identity_change?;
        let elapsed = last.elapsed();
        if elapsed >= PEER_ID_COOLDOWN { None } else { Some(PEER_ID_COOLDOWN - elapsed) }
    }

    fn restart_identity(&mut self, seed: String) {
        if let Some(remaining) = self.peer_id_cooldown_remaining() {
            self.push_system(format!(
                "You can only change your Peer ID once per minute. Try again in {}s.",
                remaining.as_secs() + 1
            ));
            return;
        }
        self.last_identity_change = Some(Instant::now());

        // An empty seed means "a fresh random identity", so mint one here
        // and write it down: the key has to survive the restart or the user
        // gets a brand-new Peer ID on every launch.
        let (key, generated) = net::resolve_identity(&seed, "");
        self.identity_key_hex = generated.unwrap_or_else(|| net::secret_key_to_hex(&key));
        // Empty when in no group, which the network task reads as "come back
        // up in no room either".
        let room = self.room.clone().unwrap_or_default();
        let _ = self.cmd_tx.send(NetCommand::RestartIdentity {
            secret_key_hex: self.identity_key_hex.clone(),
            room,
            profile: self.profile(),
        });
        self.save_config();
    }

    /// Registers whatever is in `hotkey-bind` with the system, replacing the
    /// previous registration. Called on startup and right after a bind is
    /// recorded, so a saved bind is always live without the user touching
    /// anything.
    fn apply_bind(&mut self) {
        let text = self.ui.get_hotkey_bind().to_string();
        let text = text.trim().to_string();

        let parsed = keybind::Bind::parse(&text);
        if !text.is_empty() && parsed.is_none() {
            // Only reachable from a hand-edited config file; the recorder
            // can't produce an unparseable bind.
            self.ui.set_hotkey_status(format!("'{text}' is not a valid bind.").into());
            return;
        }

        let status = self.binds.apply(parsed).message();
        self.ui.set_hotkey_status(status.into());
        self.save_config();
    }

    /// Handles one key press from the Settings-tab recorder. Returns whether
    /// a bind was actually captured, so the UI knows when to stop recording.
    fn record_bind(&mut self, text: &str, ctrl: bool, alt: bool, shift: bool, meta: bool) -> bool {
        match keybind::Bind::from_key_event(text, ctrl, alt, shift, meta) {
            keybind::Capture::Incomplete => false,
            keybind::Capture::MissingModifier => {
                self.ui
                    .set_hotkey_status("Hold Ctrl, Alt, Shift or Super too - a bare key can't be a global bind.".into());
                false
            }
            keybind::Capture::Bind(bind) => {
                self.ui.set_hotkey_bind(bind.to_string().into());
                self.apply_bind();
                true
            }
        }
    }

    fn clear_bind(&mut self) {
        self.ui.set_hotkey_bind("".into());
        self.apply_bind();
    }

    /// Enforces a simple flood-protection timeout: too many messages in a
    /// short window locks the sender out locally for a short period.
    fn register_send_and_check_rate_limit(&mut self) -> bool {
        let now = Instant::now();
        if let Some(until) = self.timeout_until {
            if now < until {
                let remaining = (until - now).as_secs() + 1;
                self.push_system(format!("You're sending messages too fast. Timeout: {remaining}s."));
                return false;
            } else {
                self.timeout_until = None;
            }
        }

        self.recent_sends.retain(|t| now.duration_since(*t) <= RATE_LIMIT_WINDOW);
        self.recent_sends.push(now);

        if self.recent_sends.len() > RATE_LIMIT_MAX_MESSAGES {
            self.recent_sends.clear();
            self.timeout_until = Some(now + RATE_LIMIT_TIMEOUT);
            self.push_system(format!(
                "You're sending messages too fast. Timeout: {}s.",
                RATE_LIMIT_TIMEOUT.as_secs()
            ));
            return false;
        }

        true
    }

    fn send_current_message(&mut self) {
        // Whatever happens to the message, the half-typed `@name` under the
        // box is done with: the text it belonged to is on its way out.
        self.close_mention_suggestions();

        let raw = self.ui.get_message_input().to_string();
        let raw = raw.trim();
        if raw.is_empty() {
            return;
        }

        if raw == "!/clear" {
            self.messages.set_vec(Vec::new());
            self.clear_message_input();
            self.clear_reply();
            // The notice is the reason the box below is closed, so it has to
            // survive a clear - otherwise the chat ends up empty with no
            // explanation of why nothing can be typed into it.
            if self.room.is_none() {
                self.push_alert(NO_GROUP_NOTICE);
            }
            self.ui.invoke_chat_pin_bottom();
            self.queue_scroll();
            return;
        }

        // The message box is closed while there is no group (see `in-group`
        // in ChatTab), so this catches the other ways in: the Send button,
        // and Enter from a box that was open when the group was left.
        if self.room.is_none() {
            self.push_alert(NO_GROUP_NOTICE);
            return;
        }

        // The typing limit. Refused rather than quietly cut short, and said
        // out loud only here: nothing goes out, so nobody else sees a word of
        // it. The counter beside the box has been showing this number all
        // along, and the text stays in the box to be shortened.
        let typed = raw.chars().count();
        if typed > net::MAX_MESSAGE_CHARS {
            self.push_system(format!(
                "Message is too long ({typed} of {} characters). Nothing was sent.",
                net::MAX_MESSAGE_CHARS
            ));
            return;
        }

        // The OOC wrapper and the quoted message are added after the check:
        // they are the app's own additions, and do not eat into what the user
        // is allowed to type (see markdown::typed_char_count). MAX_TEXT_CHARS
        // leaves room for both, so the cleanup below cannot cut short a
        // message that was within the limit.
        let raw = raw.to_string();
        let text = if self.ui.get_ooc() { format!("(( {raw} ))") } else { raw };
        let reply_author = self.ui.get_reply_author().to_string();
        let text = if reply_author.trim().is_empty() {
            text
        } else {
            markdown::encode_reply(&reply_author, &self.ui.get_reply_text().to_string(), &text)
        };
        // Through the same cleanup the network applies, so the line we show
        // the sender is byte-for-byte the one everyone else receives.
        let text = net::sanitize_line(&text, net::MAX_TEXT_CHARS);

        if !self.register_send_and_check_rate_limit() {
            self.clear_message_input();
            return;
        }

        let author = self.effective_nickname();
        let nick_color = color_to_u32(self.ui.get_nick_color());
        self.push_row(&author, nick_color, &text, false);
        // Whatever the user was reading, their own line is what they want to
        // see now.
        self.ui.invoke_chat_pin_bottom();

        let _ = self.cmd_tx.send(NetCommand::SendMessage { profile: self.profile(), text });
        self.clear_message_input();
        self.clear_reply();
        self.leave_typing_mode();
    }

    /// Sending a message ends typing: the message box lets go of the
    /// keyboard and the window the bind interrupted gets it back, so the
    /// next keystroke goes where the user is actually looking.
    fn leave_typing_mode(&mut self) {
        self.ui.invoke_release_chat_input();
        if let Some(focus) = &self.focus {
            focus.activate_previous();
        }
    }
}

fn current_time() -> String {
    chrono::Local::now().format("%H:%M:%S").to_string()
}

/// Drains whatever `NetEvent`s piled up since the last wake-up. Always runs
/// on the UI thread (scheduled via `slint::invoke_from_event_loop`).
fn drain_network_events() {
    WAKE_QUEUED.store(false, Ordering::SeqCst);
    APP.with(|cell| {
        if let Some(state) = cell.borrow().as_ref() {
            state.borrow_mut().poll_network_events();
        }
    });
}

/// Makes the window an X11 (XWayland) window even inside a Wayland session.
///
/// Wayland has no protocol for "keep this window above the others": winit's
/// `set_window_level` is an empty function there, so the always-on-top
/// setting had no effect at all under a Wayland compositor. X11 does have it
/// (`_NET_WM_STATE_ABOVE`, which KWin and friends honour), and the
/// system-wide hotkey grab is an X11 feature too - so running through
/// XWayland is what makes both actually work. winit picks its backend from
/// the environment, hence the variable dance.
#[cfg(all(unix, not(target_os = "macos")))]
fn use_x11_backend() {
    if std::env::var_os("WAYLAND_DISPLAY").is_none() || std::env::var_os("DISPLAY").is_none() {
        // Already on X11, or no XWayland to fall back to.
        return;
    }
    // SAFETY: called at the very start of `main`, before any window, backend
    // or thread of ours exists, so nothing can read the environment
    // concurrently.
    unsafe {
        std::env::remove_var("WAYLAND_DISPLAY");
    }
}

#[cfg(not(all(unix, not(target_os = "macos"))))]
fn use_x11_backend() {}

/// Re-applies the "always on top" state once, shortly after startup.
///
/// X11 window state is changed by sending a `_NET_WM_STATE` message, which
/// the window manager only honours for a window that's already mapped. The
/// one winit sends while creating the window therefore gets dropped, and
/// Slint doesn't repeat it (it only reacts to the property *changing*), so
/// the window would come up without the state despite the setting being on.
/// Toggling the property off and on again - on two separate event loop
/// iterations, so Slint sees both changes - sends it to the mapped window.
///
/// Deliberately one-shot: re-asserting it on a timer forever (as this app
/// used to) cancels in-progress window moves and breaks dragging.
fn reassert_always_on_top(ui_weak: slint::Weak<AppWindow>) {
    slint::Timer::single_shot(Duration::from_millis(400), move || {
        let Some(ui) = ui_weak.upgrade() else { return };
        ui.set_always_on_top_setting(false);
        let ui_weak = ui.as_weak();
        slint::Timer::single_shot(Duration::from_millis(60), move || {
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_always_on_top_setting(true);
            }
        });
    });
}

/// Brings the window to the front and puts the cursor in the message box.
fn raise_and_focus(ui: &AppWindow, focus: Option<&Arc<winfocus::WindowFocus>>, timestamp: u32) {
    ui.window().set_minimized(false);
    let _ = ui.window().show();
    // Focusing the message box only decides where *our* keystrokes go; the
    // window manager decides whether we get any. Ask it to make us active,
    // or the user keeps typing into whatever was in front.
    if let Some(focus) = focus {
        focus.activate_self(timestamp);
    }
    ui.invoke_focus_chat_input();
}

/// Wraps [`raise_and_focus`] so it can be called from any thread: everything
/// that activates the window (the bind backends, the `--focus` listener)
/// lives outside the UI thread.
fn raise_from_any_thread(
    ui_weak: slint::Weak<AppWindow>,
    focus: Option<Arc<winfocus::WindowFocus>>,
) -> Arc<dyn Fn(u32) + Send + Sync> {
    Arc::new(move |timestamp| {
        let ui_weak = ui_weak.clone();
        let focus = focus.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = ui_weak.upgrade() {
                raise_and_focus(&ui, focus.as_ref(), timestamp);
            }
        });
    })
}

fn main() -> Result<(), slint::PlatformError> {
    // `p2p-chat --focus` is the hook for compositor-level shortcuts (the only
    // way to get a global hotkey on Wayland): hand the request to the running
    // instance, or fall through and start the app if there isn't one.
    if std::env::args().any(|a| a == "--focus") && ipc::signal_existing_instance() {
        return Ok(());
    }

    // Pull every Settings-tab field back from disk before anything (the
    // window, the initial profile, the network identity) reads it.
    let cfg = config::Config::load();

    if cfg.x11_overlay_mode {
        use_x11_backend();
    }
    // Stable app id / WM_CLASS, so compositor-side window rules (e.g. KDE's
    // "Keep above other windows") have something to match on.
    let _ = slint::set_xdg_app_id("p2p-chat");

    let ui = AppWindow::new()?;

    ui.set_nickname(cfg.nickname.clone().into());
    ui.set_nick_color(u32_to_color(cfg.nick_color));
    ui.set_overlay_opacity(cfg.overlay_opacity);
    ui.set_overlay_bg(u32_to_color(cfg.overlay_bg));
    ui.set_message_text_size(cfg.message_text_size);
    ui.set_hide_timestamps(cfg.hide_timestamps);
    ui.set_always_on_top_setting(cfg.always_on_top);
    ui.set_x11_overlay_mode(cfg.x11_overlay_mode);
    ui.set_dark_theme(cfg.dark_theme);
    ui.set_peer_seed(cfg.peer_seed.clone().into());
    ui.set_hotkey_bind(cfg.hotkey_bind.clone().into());
    // The ceiling the counter beside the message box counts up to, so the
    // limit lives in one place (net::MAX_MESSAGE_CHARS) rather than in both
    // the Rust check and the .slint file.
    ui.set_message_char_limit(net::MAX_MESSAGE_CHARS as i32);

    let initial_profile = Profile {
        nickname: ui.get_nickname().to_string(),
        nick_color: color_to_u32(ui.get_nick_color()),
    };
    // Every launch starts in no group at all: there is no room anybody lands
    // in by default, so until the user creates or joins one the chat is read
    // -only and says so.
    ui.set_room("none".into());
    ui.set_in_group(false);

    // Resolve the identity before the network starts. A first run has no key
    // yet, so one is generated from the OS CSPRNG and written back - that is
    // what keeps the Peer ID stable from the second launch onwards.
    let (secret_key, generated) = net::resolve_identity(&cfg.peer_seed, &cfg.identity_key);
    let identity_key_hex = generated
        .clone()
        .unwrap_or_else(|| net::secret_key_to_hex(&secret_key));
    if generated.is_some() {
        let mut stored = cfg.clone();
        stored.identity_key = identity_key_hex.clone();
        stored.save();
    }

    let ui_weak_for_notify = ui.as_weak();
    let notify: net::Notify = Arc::new(move || {
        // One queued drain is enough: it empties the channel. Without this
        // gate a busy room posts a closure to the event loop per event.
        if WAKE_QUEUED.swap(true, Ordering::SeqCst) {
            return;
        }
        let ui_weak = ui_weak_for_notify.clone();
        if slint::invoke_from_event_loop(move || {
            if ui_weak.upgrade().is_some() {
                drain_network_events();
            } else {
                WAKE_QUEUED.store(false, Ordering::SeqCst);
            }
        })
        .is_err()
        {
            WAKE_QUEUED.store(false, Ordering::SeqCst);
        }
    });

    let (cmd_tx, evt_rx, net_done) =
        net::start_network(notify, secret_key, None, initial_profile);

    let messages: Rc<VecModel<MessageRow>> = Rc::new(VecModel::default());
    let peers_model: Rc<VecModel<PeerRow>> = Rc::new(VecModel::default());
    let groups_model: Rc<VecModel<GroupRow>> = Rc::new(VecModel::default());
    let bookmarks_model: Rc<VecModel<GroupRow>> = Rc::new(VecModel::default());
    let mentions_model: Rc<VecModel<slint::SharedString>> = Rc::new(VecModel::default());
    ui.set_messages(slint::ModelRc::from(messages.clone()));
    ui.set_peers(slint::ModelRc::from(peers_model.clone()));
    ui.set_groups(slint::ModelRc::from(groups_model.clone()));
    ui.set_bookmarks(slint::ModelRc::from(bookmarks_model.clone()));
    ui.set_mention_candidates(slint::ModelRc::from(mentions_model.clone()));
    let mentions_model_for_cancel = mentions_model.clone();

    // Leaving the window drops typing mode: the message box must not keep
    // the keyboard once the user is looking at something else, or the bind
    // looks dead the next time it's pressed.
    let focus = winfocus::WindowFocus::start({
        let ui_weak = ui.as_weak();
        move || {
            let ui_weak = ui_weak.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = ui_weak.upgrade() {
                    ui.invoke_release_chat_input();
                }
            });
        }
    });

    // The bind runs on a background thread, wherever it comes from.
    let binds = keybind::Binds::new(raise_from_any_thread(ui.as_weak(), focus.clone()));
    let focus_for_ipc = focus.clone();
    // The groups the user had in their list last time. Nothing is added to
    // it here: the list is theirs, and an empty one is the honest state of a
    // first run.
    let mut groups: Vec<String> = Vec::new();
    for saved in &cfg.groups {
        let saved = net::normalize_room(saved);
        // The old built-in room, written into every config by the builds
        // that had one. It is not a room any more, so it goes - once (see
        // Config::dropped_legacy_global).
        if !cfg.dropped_legacy_global && net::same_room(&saved, "Global") {
            continue;
        }
        if !saved.is_empty() && !groups.iter().any(|g| net::same_room(g, &saved)) {
            groups.push(saved);
        }
    }
    // The starred groups, kept in the order they were starred. Anything that
    // is no longer in the list above is dropped: a tab in the strip has to
    // lead to a group the user actually has.
    let mut bookmarks: Vec<String> = Vec::new();
    for saved in &cfg.bookmarks {
        let saved = net::normalize_room(saved);
        if saved.is_empty()
            || !groups.iter().any(|g| net::same_room(g, &saved))
            || bookmarks.iter().any(|b| net::same_room(b, &saved))
        {
            continue;
        }
        bookmarks.push(saved);
    }
    // The author marks, re-keyed on the way in so a hand-edited config whose
    // nickname is capitalised still matches the lines that author writes.
    let mut author_marks: Vec<(String, u32)> = Vec::new();
    for (author, mark) in &cfg.author_marks {
        let key = AppState::mark_key(author);
        if key.is_empty() || author_marks.iter().any(|(known, _)| *known == key) {
            continue;
        }
        author_marks.push((key, mark & 0xFF_FFFF));
    }

    let state = Rc::new(RefCell::new(AppState {
        ui: ui.clone_strong(),
        messages,
        peers_model,
        groups_model,
        bookmarks_model,
        groups,
        bookmarks,
        author_marks,
        room: None,
        peer_nicks: Vec::new(),
        mentions_model,
        identity_key_hex,
        cmd_tx,
        evt_rx,
        last_identity_change: None,
        recent_sends: Vec::new(),
        timeout_until: None,
        scroll_timer: slint::Timer::default(),
        binds,
        focus,
    }));
    APP.with(|cell| *cell.borrow_mut() = Some(state.clone()));

    state.borrow_mut().push_system("Starting Internet P2P (iroh + relay)...");
    // Said before anything else can scroll it away: it is the reason the
    // message box starts closed.
    state.borrow_mut().push_alert(NO_GROUP_NOTICE);
    state.borrow_mut().rebuild_groups_model();
    state.borrow_mut().apply_bind();

    // A bind that could not be registered is worth saying out loud: the
    // Settings tab shows why, but the user is looking at the chat.
    let bind_note = match state.borrow().binds.status() {
        keybind::Status::Active { .. } | keybind::Status::Cleared => None,
        other => Some(other.message()),
    };
    if let Some(note) = bind_note {
        state.borrow_mut().push_system(note);
    }

    if cfg.always_on_top {
        reassert_always_on_top(ui.as_weak());
    }

    // `--focus` from another process, for binding the window to a shortcut
    // outside the app entirely.
    {
        let raise = raise_from_any_thread(ui.as_weak(), focus_for_ipc);
        ipc::start_focus_listener(move || raise(0));
    }

    {
        let state = state.clone();
        ui.on_send_message(move || state.borrow_mut().send_current_message());
    }
    {
        let state = state.clone();
        ui.on_input_edited(move |text| {
            let mut state = state.borrow_mut();
            state.set_input_length(text.as_str());
            state.update_mention_suggestions(text.as_str());
        });
    }
    {
        let state = state.clone();
        ui.on_mention_picked(move |index| state.borrow_mut().apply_mention(index));
    }
    {
        // Deliberately not through `AppState`: the chat box drops its offer
        // when it loses the keyboard, and that happens from inside
        // `leave_typing_mode`, which already holds the borrow.
        let mentions_model = mentions_model_for_cancel;
        let ui_weak = ui.as_weak();
        ui.on_mention_cancelled(move || {
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_mention_index(0);
            }
            mentions_model.set_vec(Vec::new());
        });
    }
    {
        let state = state.clone();
        ui.on_toggle_ooc(move || {
            let ui = state.borrow().ui.clone_strong();
            ui.set_ooc(!ui.get_ooc());
        });
    }
    {
        let state = state.clone();
        ui.on_add_group(move || {
            let mut state = state.borrow_mut();
            let name = state.ui.get_new_group_input().to_string();
            let name = net::normalize_room(&name);
            if !name.is_empty() {
                state.remember_group(&name);
                state.join_room(name);
                state.ui.set_new_group_input("".into());
            }
        });
    }
    {
        let state = state.clone();
        ui.on_join_group(move |name| state.borrow_mut().join_room(name.to_string()));
    }
    {
        let state = state.clone();
        ui.on_leave_group(move || state.borrow_mut().leave_current_room());
    }
    {
        let state = state.clone();
        ui.on_remove_group(move |name| state.borrow_mut().forget_group(&name));
    }
    {
        let state = state.clone();
        ui.on_toggle_bookmark(move |name| state.borrow_mut().toggle_bookmark(&name));
    }
    {
        let state = state.clone();
        ui.on_mark_author(move |author, c| {
            state.borrow_mut().mark_author(&author, color_to_u32(c));
        });
    }
    {
        let state = state.clone();
        ui.on_unmark_author(move |author| state.borrow_mut().unmark_author(&author));
    }
    {
        let state = state.clone();
        ui.on_copy_invite(move || {
            let mut state = state.borrow_mut();
            // The code is a pure function of the room name, so derive it
            // here. Reading the property right after asking the network task
            // to refresh it returned the previous room's code (or, on the
            // first run, nothing at all).
            let Some(room) = state.room.clone() else {
                state.push_alert("Join a group first - an invite code is a code for one group.");
                return;
            };
            let ticket = net::invite_ticket_for_room(&room);
            state.ui.set_invite_ticket(ticket.clone().into());
            color::copy_to_clipboard(&ticket);
            state.push_system(format!(
                "Invite code for '{room}' copied to clipboard. Send it to a friend."
            ));
        });
    }
    {
        let state = state.clone();
        ui.on_connect_target(move || {
            let state = state.borrow_mut();
            let target = state.ui.get_connect_input().to_string();
            let target = target.trim().to_string();
            if !target.is_empty() {
                let _ = state.cmd_tx.send(NetCommand::ConnectTarget { target, profile: state.profile() });
                state.ui.set_connect_input("".into());
            }
        });
    }
    {
        let state = state.clone();
        ui.on_nickname_edited(move |_| {
            let state = state.borrow();
            state.send_announce();
            state.save_config();
        });
    }
    {
        let state = state.clone();
        ui.on_nick_color_picked(move |c| {
            let state = state.borrow();
            state.ui.set_nick_color(c);
            state.send_announce();
            state.save_config();
        });
    }
    {
        let state = state.clone();
        ui.on_opacity_changed(move |v| {
            let state = state.borrow();
            state.ui.set_overlay_opacity(v);
            state.save_config();
        });
    }
    {
        let state = state.clone();
        ui.on_bg_color_picked(move |c| {
            let state = state.borrow();
            state.ui.set_overlay_bg(c);
            state.save_config();
        });
    }
    {
        let state = state.clone();
        ui.on_text_size_changed(move |v| {
            let state = state.borrow();
            state.ui.set_message_text_size(v);
            state.save_config();
        });
    }
    {
        let state = state.clone();
        ui.on_hide_timestamps_toggled(move |v| {
            let state = state.borrow();
            state.ui.set_hide_timestamps(v);
            state.save_config();
        });
    }
    {
        let state = state.clone();
        ui.on_always_on_top_toggled(move |v| {
            let state = state.borrow();
            state.ui.set_always_on_top_setting(v);
            state.save_config();
        });
    }
    {
        let state = state.clone();
        ui.on_x11_mode_toggled(move |v| {
            let mut state = state.borrow_mut();
            state.ui.set_x11_overlay_mode(v);
            state.save_config();
            state.push_system(if v {
                "X11 overlay mode will be used after a restart."
            } else {
                "Native Wayland mode will be used after a restart."
            });
        });
    }
    {
        let state = state.clone();
        ui.on_dark_theme_toggled(move |v| {
            let state = state.borrow();
            state.ui.set_dark_theme(v);
            state.save_config();
        });
    }
    {
        // Through the system clipboard directly, rather than through the text
        // selection: a drag inside a scrolling list is fiddly to get right,
        // and the selection is gone the moment the chat loses the focus.
        ui.on_copy_message(move |text| color::copy_to_clipboard(&text));
    }
    {
        let state = state.clone();
        ui.on_copy_peer_id(move || {
            let mut state = state.borrow_mut();
            let id = state.ui.get_peer_id().to_string();
            color::copy_to_clipboard(&id);
            state.push_system("Peer ID copied to clipboard.");
        });
    }
    {
        let state = state.clone();
        ui.on_apply_seed(move || {
            let seed = state.borrow().ui.get_peer_seed().to_string();
            state.borrow_mut().restart_identity(seed);
        });
    }
    {
        let state = state.clone();
        ui.on_random_seed(move || {
            state.borrow().ui.set_peer_seed("".into());
            state.borrow_mut().restart_identity(String::new());
        });
    }
    {
        let state = state.clone();
        ui.on_hotkey_captured(move |text, ctrl, alt, shift, meta| {
            state.borrow_mut().record_bind(text.as_str(), ctrl, alt, shift, meta)
        });
    }
    {
        let state = state.clone();
        ui.on_hotkey_cleared(move || state.borrow_mut().clear_bind());
    }
    {
        let ui_weak = ui.as_weak();
        ui.on_close_window(move || {
            if let Some(ui) = ui_weak.upgrade() {
                let _ = ui.hide();
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        ui.on_minimize_window(move || {
            if let Some(ui) = ui_weak.upgrade() {
                ui.window().set_minimized(true);
            }
        });
    }

    let result = ui.run();

    // Say goodbye to the room so everyone drops us straight away instead of
    // waiting out the presence timeout, then give the task a moment to send
    // it before the process goes away.
    APP.with(|cell| {
        if let Some(state) = cell.borrow().as_ref() {
            let _ = state.borrow().cmd_tx.send(NetCommand::Shutdown);
        }
    });
    let _ = net_done.recv_timeout(SHUTDOWN_GRACE);

    result
}
