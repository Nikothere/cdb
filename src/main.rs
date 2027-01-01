// First, for the `tr!` macro every module after it uses.
#[macro_use]
mod i18n;
mod admin;
mod color;
mod config;
mod keybind;
mod ipc;
mod ledger;
mod link;
mod markdown;
mod mentions;
mod net;
mod news;
mod photos;
mod picture;
mod shortcuts;
mod sound;
mod threads;
mod update;
mod wallpaper;
#[cfg(test)]
mod netcheck;
mod winfocus;

slint::include_modules!();

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use admin::{AdminAction, AdminCert};
use color::{color_to_u32, u32_to_color};
use net::{NetCommand, NetEvent, PeerSnapshot, Profile, short_id};
use photos::PhotoRef;
use slint::{Model, VecModel};
use tokio::sync::mpsc as tokio_mpsc;

const PEER_ID_COOLDOWN: Duration = Duration::from_secs(60);
const RATE_LIMIT_WINDOW: Duration = Duration::from_secs(3);
const RATE_LIMIT_MAX_MESSAGES: usize = 4;
const RATE_LIMIT_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_HISTORY: usize = 1000;

/// How long after startup the updater asks GitHub whether there is a newer
/// build: late enough not to compete with the window coming up and the
/// network connecting, and soon enough to be the answer to "why is everyone
/// else on a protocol version I cannot speak".
const STARTUP_UPDATE_CHECK_DELAY: Duration = Duration::from_secs(5);

/// How often it asks again after that. This app is an overlay that stays open
/// for days, so the launch is not the only moment a release can appear - but
/// GitHub counts requests from clients nobody has signed in for, and one a
/// quarter-day is nothing against that allowance.
const UPDATE_CHECK_INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);

/// How long to wait, at exit, for the network task to say goodbye to the
/// room before the process goes away.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(2);

const SYSTEM_COLOR: u32 = 0xA0AAC6;

/// How long the chat counts down before a forced update.
const FORCED_UPDATE_SECONDS: u32 = 10;

/// Longest side of a photo as the chat keeps it, in pixels; the full one is
/// read again when it is opened.
const THUMBNAIL_SIDE: u32 = 480;
/// How many photos the chat keeps drawn. Older ones turn into a line to click.
const MAX_SHOWN_PHOTOS: usize = 60;

/// `MessageRow::photo_state`, as chat_tab.slint reads it.
const PHOTO_NONE: i32 = 0;
const PHOTO_LOADING: i32 = 1;
const PHOTO_SHOWN: i32 = 2;
const PHOTO_MISSING: i32 = 3;

/// How often threads are checked for being over, and the time each has left is
/// written anew.
const THREAD_TICK: Duration = Duration::from_secs(20);

/// Which tab the Logs one is, counting from the Chat tab at zero (see the
/// tab bar in ui/app.slint). Only an administrator has it.
const LOGS_TAB: i32 = 3;

/// How many log entries the Logs tab keeps. Everything in it is already on
/// this client's screen or has just left it, so the list is a short memory
/// rather than a record: the oldest go as new ones arrive.
const MAX_LOG_ENTRIES: usize = 400;

/// What kind of event a log entry is: the tag on its row, and the colour
/// that tag is drawn in. The list is read by scanning down that column, so
/// there are deliberately few of them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LogKind {
    /// Something the app did or was told, worth no action.
    Info,
    /// Something that did not happen, or did not go as asked.
    Warn,
    /// The network: coming up, going down, reconnecting.
    Net,
    /// An administrative order, given or carried out.
    Admin,
}

impl LogKind {
    fn tag(self) -> &'static str {
        match self {
            LogKind::Info => "INFO",
            LogKind::Warn => "WARN",
            LogKind::Net => "NET",
            LogKind::Admin => "ADMIN",
        }
    }

    fn color(self) -> u32 {
        match self {
            LogKind::Info => 0xA0AAC6,
            LogKind::Warn => ALERT_COLOR,
            LogKind::Net => 0x5A96F0,
            LogKind::Admin => 0x9C27B0,
        }
    }
}

/// The red a blocking system notice is written in - the "you are not in a
/// group" line, above all. Markup carries a fixed colour rather than a
/// palette role, so this one has to read on a light and a dark background
/// alike; the row behind it is tinted too (see `is_alert` in ChatRow).
const ALERT_COLOR: u32 = 0xE5484D;

/// What the chat says while the user is in no group, and why the message box
/// is closed. Shown on startup and again whenever a group is left.
fn no_group_notice() -> String {
    tr!(
        "You are not in a group. Open the Groups tab to create one, join one, \
         or paste an invite code - until then you cannot send or receive messages.",
        "Вы не в группе. Откройте вкладку «Группы», чтобы создать группу, войти в неё \
         или вставить код приглашения. До этого нельзя ни писать, ни получать сообщения.",
        "Ви не в групі. Відкрийте вкладку «Групи», щоб створити групу, увійти до неї або вставити код запрошення. До цього не можна ні писати, ні отримувати повідомлення.",
        "Niste u grupi. Otvorite karticu „Grupe” da napravite grupu, uđete u neku ili nalepite kod pozivnice. Do tada ne možete ni da pišete ni da primate poruke."
    )
}

/// Whom one line in the chat pinged, as far as the sound is concerned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ping {
    Nobody,
    Somebody,
    Me,
}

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

/// An order the Admin panel has started but cannot send until the user has
/// typed the missing part of it.
#[derive(Debug, Clone)]
enum PendingAdmin {
    Rename { target: String },
    HiddenNick { target: String },
    Timeout { target: String, seconds: u64 },
    Untimeout { target: String },
    Unadmin { target: String },
}

/// A timeout this client is under.
#[derive(Debug, Clone)]
struct AdminTimeout {
    /// When it runs out, `None` for "until an admin lifts it".
    until: Option<Instant>,
    reason: String,
}

impl AdminTimeout {
    /// What to say when a message is refused because of it, or `None` once
    /// it has run out.
    fn refusal(&self) -> Option<String> {
        let mut notice = match self.until {
            None => tr!("You are timed out by an administrator until it is lifted.",
                "Администратор выдал вам тайм-аут до его снятия.",
                "Адміністратор видав вам тайм-аут до його зняття.",
                "Administrator vam je dao tajm-aut dok ga ne skine.").to_string(),
            Some(until) => {
                let left = until.checked_duration_since(Instant::now())?;
                if left.is_zero() {
                    return None;
                }
                tr!(
                    "You are timed out by an administrator for another {}.",
                        "Администратор выдал вам тайм-аут, осталось: {}.",
                        "Адміністратор видав вам тайм-аут, залишилося: {}.",
                        "Administrator vam je dao tajm-aut, preostalo: {}.",
                    approx_duration(left)
                )
            }
        };
        if !self.reason.is_empty() {
            notice.push_str(&tr!(" Reason: {}", " Причина: {}", " Причина: {}", " Razlog: {}", self.reason));
        }
        Some(notice)
    }
}

/// A duration in round words, for the line above.
fn approx_duration(left: Duration) -> String {
    let secs = left.as_secs() + 1;
    match secs {
        0..=90 => tr!("{secs}s", "{secs} с", "{secs} с", "{secs} s"),
        91..=5400 => tr!("{} min", "{} мин", "{} хв", "{} min", secs.div_ceil(60)),
        _ => tr!("{} h", "{} ч", "{} год", "{} h", secs.div_ceil(3600)),
    }
}

/// A photo in the full-window view, which is either one about to be sent or
/// one from the chat.
enum Viewed {
    Outgoing(picture::Prepared),
    /// The bytes come a moment after the view opens.
    Sent(PhotoRef, Option<Arc<Vec<u8>>>),
}

/// A conversation under one message (see `src/threads.rs`).
struct Thread {
    /// The id of that message.
    root: String,
    /// The group it is in.
    room: String,
    /// "Nickname: what they said", cut short.
    title: String,
    /// When its first message came, in Unix milliseconds. Of no meaning while
    /// `count` is zero: a thread somebody has only opened is not one yet, and
    /// nobody else knows of it.
    started: i64,
    count: usize,
    /// What its view shows: the message it hangs on, if this client has it,
    /// and then what was said.
    rows: Rc<VecModel<MessageRow>>,
    /// Something was said there since it was last looked at...
    unread: bool,
    /// ...to this user.
    pinged: bool,
    /// What was being typed there when it was closed.
    draft: String,
}

struct AppState {
    ui: AppWindow,
    messages: Rc<VecModel<MessageRow>>,
    threads: Vec<Thread>,
    /// The thread the Chat tab shows instead of the group's chat, by its root.
    open_thread: Option<String>,
    /// What was being typed in the group's chat when a thread was opened.
    chat_draft: String,
    /// Runs while there are threads (see `tick_threads`).
    thread_timer: slint::Timer,
    peers_model: Rc<VecModel<PeerRow>>,
    groups_model: Rc<VecModel<GroupRow>>,
    /// The starred subset of `groups_model`, which is what the chat-tab strip
    /// under the main tabs is drawn from.
    bookmarks_model: Rc<VecModel<GroupRow>>,
    /// What the Logs tab shows, newest first - which is why entries go in at
    /// the front and the oldest fall off the back. Kept in memory only: it
    /// is a window on what this run has done, not a file anybody has to
    /// clean up.
    logs_model: Rc<VecModel<LogRow>>,
    /// The number the next log entry gets. Monotonic, so "forward this one"
    /// still names the same entry after the list has been trimmed, and never
    /// reused within a run.
    next_log_id: i32,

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

    /// The administrative order waiting on the dialog, if one is open: the
    /// Admin panel's entries that need something typed (a nickname, a
    /// reason) ask first and send afterwards.
    pending_admin: Option<PendingAdmin>,
    /// The timeout an admin put on this client, if any. Kept so the message
    /// box can say why it is refusing, and for how much longer.
    ///
    /// Only half of the enforcement, and the polite half: the network task
    /// refuses to send while it stands, and every other client drops what
    /// this one says anyway (see `Session::mutes`).
    admin_timeout: Option<AdminTimeout>,
    /// Every timeout currently in force, as last heard: node id, when it
    /// runs out (Unix milliseconds, `0` for "until an admin lifts it") and
    /// the reason. Mirrored into the config so a restart does not wipe them
    /// (see `Config::admin_timeouts`).
    admin_timeouts: Vec<(String, i64, String)>,
    /// The tag of the role an administrator put on this client, empty for
    /// none (see `admin::ROLES`). Announced with everything this client
    /// sends, which is how everyone else draws the pill before its
    /// nickname, and written to the config so it outlives a restart.
    own_role: String,
    /// This client's own node id, known before the network comes up, so a
    /// timeout restored from the config can be recognised as ours.
    own_id: String,
    /// The certificate appointing this client an administrator, if the root
    /// appointed it. `None` in the root's own build, which needs no
    /// certificate and never loses the panel.
    admin_cert: Option<AdminCert>,
    /// Administrators this client has heard removed, by node id, mirrored
    /// into the config (see `Config::revoked_admins`).
    revoked_admins: Vec<String>,
    /// Watches an appointment's expiry, so the panel goes away when the
    /// certificate does rather than at the next restart. Only runs while
    /// there is a certificate to watch.
    admin_expiry_timer: slint::Timer,

    /// Drives the standing check for a newer build, while the switch in
    /// Settings says to (see `arm_update_checks`).
    update_check_timer: slint::Timer,
    /// The newer build the last check found, if there is one: what the
    /// Install button fetches, and where to point somebody whose copy cannot
    /// replace itself. Dropped once it is installed.
    pending_update: Option<update::Update>,
    /// Where the build that was just installed is, once one has been. The
    /// restart runs this file, and its presence is what puts the "restart to
    /// run it" line in Settings.
    installed_update: Option<PathBuf>,
    /// Whether the user asked to restart into it. Read back by `main` after
    /// the window has gone and the room has been said goodbye to.
    restart_requested: bool,

    /// Coalesces the "scroll to the newest message" request: one timer
    /// restarted per message instead of one timer created per message.
    scroll_timer: slint::Timer,

    /// What people's nicknames turn into while they are pointed at, by node id.
    /// Heard from them; this client's own is in Settings.
    hidden_nicks: HashMap<String, String>,
    /// Waits for the typing to stop before announcing a new one.
    hidden_nick_timer: slint::Timer,
    /// What the root was last heard to allow, by group (see `admin::Policy`):
    /// the topic and the policy, both encoded.
    group_policies: Vec<(String, String)>,
    viewed: Option<Viewed>,
    /// The administration site waiting for an answer (see `src/link.rs`).
    link_site: Option<iroh::PublicKey>,
    /// Seconds left before a forced update, while it is being counted down.
    countdown: Option<u32>,
    countdown_timer: slint::Timer,
    /// The root ordered an update: whatever is found is installed and run
    /// without asking.
    update_forced: bool,

    /// The release whose "What's new" window was closed last.
    seen_news: String,
    /// Plays the ping sound, and which one it is (see `sound::Sound::id`).
    player: sound::Player,
    sound_id: String,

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
            role: self.own_role.clone(),
            hidden_nick: self.own_hidden_nick(),
        }
    }

    fn own_hidden_nick(&self) -> String {
        net::sanitize_line(&self.ui.get_hidden_nick(), net::MAX_NICKNAME_CHARS)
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
            role: self.own_role.clone(),
            hidden_nick: self.ui.get_hidden_nick().to_string(),
            group_policies: self.group_policies.clone(),
            overlay_opacity: self.ui.get_overlay_opacity(),
            overlay_bg: color_to_u32(self.ui.get_overlay_bg()),
            wallpaper_visibility: self.ui.get_wallpaper_visibility(),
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
            admin_timeouts: self.admin_timeouts.clone(),
            admin_cert: self
                .admin_cert
                .as_ref()
                .map(admin::encode_cert)
                .unwrap_or_default(),
            revoked_admins: self.revoked_admins.clone(),
            // This build has no built-in room to leave behind.
            dropped_legacy_global: true,
            auto_update_check: self.ui.get_auto_update_check(),
            auto_update_install: self.ui.get_auto_update_install(),
            update_prerelease: self.ui.get_update_prerelease(),
            language: i18n::language().into(),
            seen_news: self.seen_news.clone(),
            sound_enabled: self.ui.get_sound_enabled(),
            sound_every_ping: !self.ui.get_sound_only_me(),
            sound_volume: self.ui.get_sound_volume(),
            sound_id: self.sound_id.clone(),
            hotkey_bind: self.ui.get_hotkey_bind().to_string(),
        }
        .save();
    }

    fn push_system(&mut self, text: impl Into<String>) {
        let text = text.into();
        self.log(LogKind::Info, &text);
        self.push_row(&tr!("System", "Система", "Система", "Sistem"), SYSTEM_COLOR, "", &text, true, "", "");
    }

    /// A system line the user is meant to act on, in red: it says why
    /// something they tried did not happen.
    fn push_alert(&mut self, text: impl Into<String>) {
        self.push_here(ALERT_COLOR, &text.into());
    }

    /// A system line that answers what the user has just done, so it has to
    /// be where they are looking: in the open thread too, if there is one.
    fn push_here(&mut self, color: u32, text: &str) {
        self.log(if color == ALERT_COLOR { LogKind::Warn } else { LogKind::Info }, text);
        let system = tr!("System", "Система", "Система", "Sistem");
        if let Some(at) = self.open_thread_index()
            && let Some((row, _)) = self.make_row(&system, color, "", text, true, "", "")
        {
            self.add_row(Some(at), row);
        }
        self.push_row(&system, color, "", text, true, "", "");
    }

    /// Writes one line into the Logs tab.
    ///
    /// Every system notice goes through here on its way to the chat, so the
    /// tab holds what the chat said even after a `!/clear` - and so does
    /// everything that never reached the chat at all (the network coming and
    /// going, orders given).
    fn log(&mut self, kind: LogKind, text: &str) {
        let text = net::sanitize_line(text, net::MAX_MESSAGE_CHARS);
        if text.is_empty() {
            return;
        }
        let row = LogRow {
            id: self.next_log_id,
            time: current_time().into(),
            kind: kind.tag().into(),
            kind_color: u32_to_color(kind.color()),
            body: markdown::code_line(&text),
            text: text.into(),
            sent: false,
        };
        self.next_log_id = self.next_log_id.wrapping_add(1);
        // Newest first: the tab is read from the top, and nothing has to be
        // scrolled to see what just happened.
        self.logs_model.insert(0, row);
        while self.logs_model.row_count() > MAX_LOG_ENTRIES {
            self.logs_model.remove(self.logs_model.row_count() - 1);
        }
    }

    /// Puts one log entry in front of the whole group, as an ordinary chat
    /// message wrapped in the log markers (see `markdown::encode_log`): it
    /// arrives on everyone's screen in the code font, behind a green tick.
    ///
    /// The entry is named by its number rather than by its row, since the
    /// list is trimmed from the back while the user is looking at it.
    fn forward_log(&mut self, id: i32) {
        let Some(row) = self.log_row(id) else { return };
        // Held to the length a person may type, time and tag included: a
        // line over it is one this client would refuse to draw even though
        // everyone else accepted it.
        let entry = net::sanitize_line(
            &format!("{} {} {}", row.time, row.kind, row.text),
            net::MAX_MESSAGE_CHARS,
        );
        let line = markdown::encode_log(&entry);
        if !self.send_line(line, false) {
            return;
        }
        // Looked up again rather than kept from above: a refusal would have
        // written a line of its own into the list, and moved every row in
        // it along by one.
        let Some((index, mut row)) = self
            .logs_model
            .iter()
            .enumerate()
            .find(|(_, row)| row.id == id)
        else {
            return;
        };
        // The tick on the row is the one the chat line carries: this entry
        // is in front of the group now.
        row.sent = true;
        self.logs_model.set_row_data(index, row);
    }

    /// The log entry numbered `id`, if it is still in the list.
    fn log_row(&self, id: i32) -> Option<LogRow> {
        self.logs_model.iter().find(|row| row.id == id)
    }

    /// Empties the Logs tab. The chat keeps whatever of it was said there:
    /// this is the list, not the conversation.
    fn clear_logs(&mut self) {
        self.logs_model.set_vec(Vec::new());
    }

    /// Records which group the user is in (`None` for none at all) and tells
    /// the UI: the room label, whether the message box is open, and which row
    /// in the Groups tab is the current one.
    fn set_room(&mut self, room: Option<String>) {
        if self.room != room {
            // Nothing can be said in a thread of a group one is not in.
            self.show_view(None);
        }
        self.room = room;
        match &self.room {
            Some(room) => {
                self.ui.set_room(room.clone().into());
                self.ui.set_in_group(true);
            }
            None => {
                // Not a room name anyone can have: `normalize_room` trims,
                // and the Groups tab refuses an empty name.
                self.ui.set_room(tr!("none", "нет", "немає", "nema").into());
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
        for (rows, index) in self.all_rows() {
            let Some(mut row) = rows.row_data(index) else { continue };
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
            rows.set_row_data(index, row);
        }
    }

    /// Every line on this client's screen or a click away from it: the chat's
    /// and every thread's.
    fn all_rows(&self) -> Vec<(Rc<VecModel<MessageRow>>, usize)> {
        std::iter::once(&self.messages)
            .chain(self.threads.iter().map(|thread| &thread.rows))
            .flat_map(|rows| (0..rows.row_count()).map(|index| (rows.clone(), index)))
            .collect()
    }

    /// Appends one line to the group's chat.
    ///
    /// `author_id` and `mid` are what the Admin panel acts on - the author's
    /// node id and the message's own id - and are empty on a line the app
    /// wrote itself, which is what leaves the panel closed on it.
    ///
    /// Says whom the line pinged, which is what the sound is played by.
    fn push_row(
        &mut self,
        author: &str,
        nick_color: u32,
        role: &str,
        text: &str,
        is_system: bool,
        author_id: &str,
        mid: &str,
    ) -> Ping {
        match self.make_row(author, nick_color, role, text, is_system, author_id, mid) {
            Some((row, ping)) => {
                self.add_row(None, row);
                ping
            }
            None => Ping::Nobody,
        }
    }

    /// The line [`AppState::push_row`] appends, and whom it pings. `None` for
    /// one that is not to be shown.
    fn make_row(
        &self,
        author: &str,
        nick_color: u32,
        role: &str,
        text: &str,
        is_system: bool,
        author_id: &str,
        mid: &str,
    ) -> Option<(MessageRow, Ping)> {
        // A line longer than anyone is allowed to type is not shown at all.
        // The limit is refused at the message box on the way out, so this
        // only ever catches a peer who worked around it on their side.
        if !is_system && markdown::typed_char_count(text) > net::MAX_MESSAGE_CHARS {
            return None;
        }
        // A reply arrives as one line with the quoted message in front of it;
        // the quote is drawn separately, so only the body is rendered here -
        // and only the body is what "Copy" copies or a further reply quotes.
        let (quote, body_text) = markdown::split_reply(text);
        // A photo travels as a line naming it, which is not for reading.
        let photo = if is_system { None } else { PhotoRef::parse(body_text) };
        let body_text = if photo.is_some() { "" } else { body_text };
        // A line the app wrote itself mentions nobody, so it does not need
        // the room's names worked out for it.
        let me = self.effective_nickname();
        let nicks = if is_system { Vec::new() } else { self.room_nicks() };
        let room = if is_system {
            markdown::Room::NONE
        } else {
            markdown::Room { me: &me, nicks: &nicks }
        };
        let mut line = markdown::build_line(author, nick_color, body_text, is_system, &room);
        // An answer to somebody is meant for them as much as an "@" would be.
        // Answering oneself is not.
        let answers = |nick: &str| {
            !mentions::same_nick(nick, author) && quote.is_some_and(|quote| mentions::answers(quote, nick))
        };
        line.mentions_me |= !is_system && answers(&me);
        // Only names that are really in the room count: `@everyone` or an
        // e-mail address pings nobody.
        let ping = if line.mentions_me {
            Ping::Me
        } else if mentions::find(body_text, &nicks)
            .iter()
            .any(|found| nicks.iter().any(|nick| mentions::same_nick(nick, found.nick)))
            || nicks.iter().any(|nick| answers(nick))
        {
            Ping::Somebody
        } else {
            Ping::Nobody
        };
        let base_size = self.ui.get_message_text_size();
        let mark = self.author_mark(author, is_system);
        // An unknown tag draws nothing rather than a blank pill, which is
        // also what a line the app wrote itself gets.
        let role = admin::role(role).filter(|_| !is_system);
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
            author_id: author_id.into(),
            mid: mid.into(),
            // A forwarded log entry is kept here without its markers: what
            // "Copy" puts on the clipboard, and what a reply quotes, is the
            // entry as it is read, not the wrapper it travelled in.
            text: match photo {
                Some(_) => "\u{1f4f7}".into(),
                None => markdown::split_log(body_text).unwrap_or(body_text).into(),
            },
            raw: body_text.into(),
            nick_color: u32_to_color(nick_color),
            has_hidden: false,
            hidden_nick: "".into(),
            body_hidden: slint::StyledText::default(),
            photo: slint::Image::default(),
            photo_line: photo.map(|photo| photo.encode()).unwrap_or_default().into(),
            photo_state: if photo.is_some() { PHOTO_LOADING } else { PHOTO_NONE },
            photo_width: photo.map_or(0, |photo| photo.width as i32),
            photo_height: photo.map_or(0, |photo| photo.height as i32),
            quote: quote.unwrap_or_default().into(),
            mentions_me: line.mentions_me,
            marked: mark.is_some(),
            mark_color: u32_to_color(mark.unwrap_or_default()),
            role: role.map(|role| role.tag).unwrap_or_default().into(),
            role_color: u32_to_color(role.map(|role| role.color).unwrap_or_default()),
            room: self.room.clone().unwrap_or_default().into(),
            can_thread: !is_system && threads::is_root(mid),
            thread: "".into(),
            thread_label: "".into(),
            thread_unread: false,
            thread_pinged: false,
        };
        Some((self.with_hidden_nick(row), ping))
    }

    /// Puts a line at the end of the group's chat, or of a thread.
    fn add_row(&mut self, thread: Option<usize>, row: MessageRow) {
        let open = self.open_thread_index();
        let shown = thread == open;
        let rows = match thread {
            Some(at) => self.threads[at].rows.clone(),
            None => self.messages.clone(),
        };
        if shown {
            // Taken before the row lands, while the list still has the layout
            // the reader is looking at: someone who scrolled up to read
            // something is left where they are instead of being dragged down to
            // the new line.
            self.ui.invoke_chat_note_incoming(row.mentions_me);
        } else if thread.is_none() {
            // Said on the way back to the chat, which a thread is covering.
            if row.mentions_me {
                self.ui.set_chat_missed(2);
            } else if !row.is_system {
                self.ui.set_chat_missed(self.ui.get_chat_missed().max(1));
            }
        }
        rows.push(row);
        while rows.row_count() > MAX_HISTORY {
            rows.remove(0);
        }
        if shown {
            self.queue_scroll();
        }
    }

    /// The row with what its author's nickname turns into under the pointer,
    /// as last heard.
    fn with_hidden_nick(&self, mut row: MessageRow) -> MessageRow {
        let hidden = if row.is_system || row.author_id.is_empty() {
            String::new()
        } else if row.author_id == self.ui.get_peer_id() {
            self.own_hidden_nick()
        } else {
            self.hidden_nicks.get(row.author_id.as_str()).cloned().unwrap_or_default()
        };
        row.has_hidden = !hidden.is_empty();
        if row.has_hidden {
            let me = self.effective_nickname();
            let nicks = self.room_nicks();
            let room = markdown::Room { me: &me, nicks: &nicks };
            row.body_hidden = markdown::build_line(&hidden, color_to_u32(row.nick_color), &row.raw, false, &room).body;
        }
        row.hidden_nick = hidden.into();
        row
    }

    /// Brings the lines `author_id` has already written up to date with their
    /// hidden nickname.
    fn refresh_hidden_nick(&self, author_id: &str) {
        for (rows, index) in self.all_rows() {
            let Some(row) = rows.row_data(index) else { continue };
            if row.author_id == author_id && !row.is_system {
                rows.set_row_data(index, self.with_hidden_nick(row));
            }
        }
    }

    fn hidden_nick_edited(&mut self) {
        self.refresh_hidden_nick(&self.ui.get_peer_id());
        self.hidden_nick_timer.start(slint::TimerMode::SingleShot, Duration::from_millis(700), || {
            with_state(|state| {
                state.send_announce();
                state.save_config();
            });
        });
    }

    // ---------------------------------------------------------------
    // Photos
    // ---------------------------------------------------------------

    /// Whether a photo can go out now. Says why where it cannot.
    fn may_send_photo(&mut self) -> bool {
        if self.room.is_none() {
            self.push_alert(no_group_notice());
            return false;
        }
        if !self.ui.get_photos_allowed() {
            self.push_alert(tr!("Photos are not allowed in this group.",
                "В этой группе фото отправлять нельзя.",
                "У цій групі фото надсилати не можна.",
                "U ovoj grupi slanje fotografija nije dozvoljeno."));
            return false;
        }
        !self.ui.get_photo_busy()
    }

    /// Asks for a picture and shows it before it is sent.
    fn attach_photo(&mut self) {
        if !self.may_send_photo() {
            return;
        }
        let title = tr!("Choose a photo", "Выберите фото", "Виберіть фото", "Izaberite fotografiju");
        self.prepare_photo(move || {
            let path = pick_picture(title)?;
            Some(picture::read_file(&path).and_then(|bytes| picture::prepare_file(&bytes)))
        });
    }

    /// Ctrl+V in the message box. Says whether the clipboard held a picture,
    /// which is then not pasted as text.
    fn paste_photo(&mut self) -> bool {
        let Some(found) = color::clipboard_picture() else { return false };
        if self.may_send_photo() {
            self.prepare_photo(move || {
                Some(match found {
                    color::Picture::File(path) => {
                        picture::read_file(&path).and_then(|bytes| picture::prepare_file(&bytes))
                    }
                    color::Picture::Pixels { width, height, rgba } => picture::prepare_pixels(width, height, rgba),
                })
            });
        }
        true
    }

    /// Gets a picture ready off the UI thread and shows what will be sent.
    /// `None` is a dialog closed without choosing.
    fn prepare_photo(&mut self, work: impl FnOnce() -> Option<anyhow::Result<picture::Prepared>> + Send + 'static) {
        self.ui.set_photo_busy(true);
        in_background(
            move || work().map(|made| made.map(|photo| (picture::decode(&photo.bytes), photo))),
            |state, made| {
                state.ui.set_photo_busy(false);
                match made {
                    None => {}
                    Some(Ok((pixels, photo))) => {
                        state.ui.set_viewed_photo(pixels.map(slint::Image::from_rgba8).unwrap_or_default());
                        state.ui.set_viewed_outgoing(true);
                        state.ui.set_viewer_open(true);
                        state.viewed = Some(Viewed::Outgoing(photo));
                    }
                    Some(Err(err)) => state.push_alert(tr!("Could not open the photo: {err:#}",
                        "Не удалось открыть фото: {err:#}",
                        "Не вдалося відкрити фото: {err:#}",
                        "Fotografiju nije moguće otvoriti: {err:#}")),
                }
            },
        );
    }

    fn send_viewed_photo(&mut self) {
        let Some(Viewed::Outgoing(photo)) = self.viewed.take() else { return };
        self.close_viewer();
        if !self.may_send_photo() {
            return;
        }
        let line = PhotoRef { hash: photos::hash(&photo.bytes), width: photo.width, height: photo.height };
        // Before the line: somebody quick may ask for it straight away.
        let _ = self.cmd_tx.send(NetCommand::OfferPhoto { bytes: photo.bytes });
        self.send_line(line.encode(), self.open_thread.is_some());
        let _ = self.cmd_tx.send(NetCommand::FetchPhoto { photo: line });
    }

    fn close_viewer(&mut self) {
        self.viewed = None;
        self.ui.set_viewer_open(false);
        self.ui.set_viewed_photo(slint::Image::default());
    }

    /// Opens a photo from the chat, or asks for it again where nobody had it.
    fn photo_clicked(&mut self, line: &str) {
        let Some(photo) = PhotoRef::parse(line) else { return };
        let mut shown = slint::Image::default();
        for (rows, index) in self.all_rows() {
            let Some(mut row) = rows.row_data(index) else { continue };
            if row.photo_line != line {
                continue;
            }
            if row.photo_state == PHOTO_SHOWN {
                shown = row.photo.clone();
            } else {
                row.photo_state = PHOTO_LOADING;
                rows.set_row_data(index, row);
            }
        }
        if shown.size().width > 0 {
            // The small one until the full one has been read.
            self.ui.set_viewed_photo(shown);
            self.ui.set_viewed_outgoing(false);
            self.ui.set_viewer_open(true);
            self.viewed = Some(Viewed::Sent(photo, None));
        }
        let _ = self.cmd_tx.send(NetCommand::FetchPhoto { photo });
    }

    /// A photo has come, or nobody had it.
    fn photo_fetched(&mut self, hash: photos::Hash, bytes: Option<Arc<Vec<u8>>>) {
        if let Some(bytes) = &bytes
            && let Some(Viewed::Sent(photo, kept)) = &mut self.viewed
            && photo.hash == hash
        {
            *kept = Some(bytes.clone());
            let full = bytes.clone();
            in_background(
                move || picture::decode(&full),
                move |state, pixels| {
                    let open = matches!(&state.viewed, Some(Viewed::Sent(photo, _)) if photo.hash == hash);
                    if let Some(pixels) = pixels.filter(|_| open) {
                        state.ui.set_viewed_photo(slint::Image::from_rgba8(pixels));
                    }
                },
            );
        }
        in_background(
            move || bytes.and_then(|bytes| picture::thumbnail(&bytes, THUMBNAIL_SIDE)),
            move |state, pixels| {
                let image = pixels.map(slint::Image::from_rgba8);
                let mut shown = 0;
                // Newest first, so that it is the old ones that are let go.
                for (rows, index) in state.all_rows().into_iter().rev() {
                    let Some(mut row) = rows.row_data(index) else { continue };
                    if row.photo_state == PHOTO_NONE {
                        continue;
                    }
                    let ours = PhotoRef::parse(&row.photo_line).is_some_and(|photo| photo.hash == hash);
                    let had = row.photo_state == PHOTO_SHOWN;
                    if ours && !had {
                        row.photo_state = if image.is_some() { PHOTO_SHOWN } else { PHOTO_MISSING };
                        row.photo = image.clone().unwrap_or_default();
                    }
                    if row.photo_state == PHOTO_SHOWN {
                        shown += 1;
                        if shown > MAX_SHOWN_PHOTOS {
                            row.photo_state = PHOTO_MISSING;
                            row.photo = slint::Image::default();
                        }
                    }
                    if had != (row.photo_state == PHOTO_SHOWN) || ours {
                        rows.set_row_data(index, row);
                    }
                }
                state.queue_scroll();
            },
        );
    }

    fn save_viewed_photo(&mut self) {
        let Some(Viewed::Sent(photo, Some(bytes))) = &self.viewed else { return };
        let name = format!("cdb-{}.jpg", &photo.encode()[7..15]);
        let bytes = bytes.clone();
        in_background(
            move || {
                let path = rfd::FileDialog::new().set_file_name(name).save_file()?;
                Some(std::fs::write(path, bytes.as_slice()))
            },
            |state, saved| {
                if let Some(Err(err)) = saved {
                    state.push_alert(tr!("Could not save the photo: {err}",
                        "Не удалось сохранить фото: {err}",
                        "Не вдалося зберегти фото: {err}",
                        "Fotografiju nije moguće sačuvati: {err}"));
                }
            },
        );
    }

    /// The root has said something new about a group.
    fn policy_heard(&mut self, topic: String, policy: String) {
        let photos = serde_json::from_str::<admin::Policy>(&policy).is_ok_and(|policy| policy.photos);
        self.group_policies.retain(|(known, _)| *known != topic);
        self.group_policies.push((topic, policy));
        self.save_config();
        if photos != self.ui.get_photos_allowed() {
            self.push_system(if photos {
                tr!("Photos are allowed in this group now.", "В этой группе теперь можно отправлять фото.", "У цій групі тепер можна надсилати фото.", "U ovoj grupi je sada dozvoljeno slanje fotografija.")
            } else {
                tr!("Photos are no longer allowed in this group.", "В этой группе больше нельзя отправлять фото.", "У цій групі більше не можна надсилати фото.", "U ovoj grupi više nije dozvoljeno slanje fotografija.")
            });
        }
    }

    // ---------------------------------------------------------------
    // Registering an administration site (see src/link.rs)
    // ---------------------------------------------------------------

    fn link_requested(&mut self, asked: Option<(iroh::PublicKey, bool)>) {
        let Some((site, appointed)) = asked else {
            self.link_site = None;
            self.ui.set_link_dialog_open(false);
            return;
        };
        // Somebody who is no administrator has no use for one, and is not to
        // be bothered by strangers either.
        if !self.is_admin() && !appointed {
            let _ = self.cmd_tx.send(NetCommand::RefuseLink { not_admin: true });
            return;
        }
        let code = short_id(&site.to_string());
        self.ui.set_link_dialog_text(tr!(
            "CSAP {code} says it is yours. Allow it only if you have just entered your Peer ID there and it shows the same code.",
            "CSAP {code} хочет зарегистрироваться на вас. Подтвердите, только если вы сейчас сами ввели там свой Peer ID и код на странице такой же.",
            "CSAP {code} хоче зареєструватися на вас. Підтвердьте, лише якщо ви щойно самі ввели там свій Peer ID і код на сторінці такий самий.",
            "CSAP {code} želi da se registruje na vas. Potvrdite samo ako ste upravo sami uneli svoj Peer ID tamo i kod na stranici je isti."
        ).into());
        self.link_site = Some(site);
        self.ui.set_link_dialog_open(true);
        raise_and_focus(&self.ui, self.focus.as_ref(), 0);
    }

    fn answer_link(&mut self, yes: bool) {
        self.ui.set_link_dialog_open(false);
        let Some(site) = self.link_site.take() else { return };
        let _ = self.cmd_tx.send(if yes {
            NetCommand::AcceptLink { site }
        } else {
            NetCommand::RefuseLink { not_admin: false }
        });
        if yes {
            let code = short_id(&site.to_string());
            self.push_system(tr!("CSAP {code} is registered to you.", "CSAP {code} зарегистрирован на вас.", "CSAP {code} зареєстровано на вас.", "CSAP {code} je registrovan na vas."));
        }
    }

    // ---------------------------------------------------------------
    // Updating on the root's order
    // ---------------------------------------------------------------

    fn countdown_text(left: u32) -> String {
        if left == 0 {
            return tr!("An administrator is updating everybody.", "Администратор обновляет всех.", "Адміністратор оновлює всіх.", "Administrator ažurira sve.");
        }
        tr!("An administrator is updating everybody. Restarting in {left}...",
            "Администратор обновляет всех. Обновление начнётся через {left}...",
            "Адміністратор оновлює всіх. Оновлення почнеться через {left}...",
            "Administrator ažurira sve. Ažuriranje počinje za {left}...")
    }

    fn start_countdown(&mut self) {
        if self.countdown.is_some() {
            return;
        }
        self.countdown = Some(FORCED_UPDATE_SECONDS);
        // The window is about to go, so it says so wherever the user is.
        self.ui.set_active_tab(0);
        self.show_view(None);
        self.ui.invoke_chat_pin_bottom();
        self.push_alert(Self::countdown_text(FORCED_UPDATE_SECONDS));
        self.countdown_timer.start(slint::TimerMode::Repeated, Duration::from_secs(1), || {
            with_state(AppState::count_down);
        });
    }

    /// One second less, on the line that is already there.
    fn count_down(&mut self) {
        let Some(left) = self.countdown else { return };
        let old = Self::countdown_text(left);
        let left = left.saturating_sub(1);
        let text = Self::countdown_text(left);
        let row = (0..self.messages.row_count())
            .rev()
            .find_map(|index| self.messages.row_data(index).filter(|row| row.raw == old.as_str()).map(|row| (index, row)));
        if let Some((index, mut row)) = row {
            row.body = markdown::build_line(&row.author, ALERT_COLOR, &text, true, &markdown::Room::NONE).body;
            row.text = text.clone().into();
            row.raw = text.into();
            self.messages.set_row_data(index, row);
        }
        if left > 0 {
            self.countdown = Some(left);
            return;
        }
        self.countdown = None;
        self.countdown_timer.stop();
        self.forced_update();
    }

    fn forced_update(&mut self) {
        // A release would take the key's place, and there is no other copy.
        if admin::is_root() {
            self.push_system(tr!("This is the root build: it is not updated by order.",
                "Это root-сборка: по команде она не обновляется.",
                "Це root-збірка: за командою вона не оновлюється.",
                "Ovo je root verzija: ne ažurira se po komandi."));
            return;
        }
        self.update_forced = true;
        if self.ui.get_update_ready() {
            self.restart_into_update();
        } else {
            // Does nothing if a check or a download is already running, which
            // then ends the way this one would.
            self.start_update_check(true);
        }
    }

    /// Plays the ping sound for a line somebody else wrote, if it pinged
    /// anyone the settings say to listen for.
    fn sound_ping(&self, ping: Ping) {
        let wanted = match ping {
            Ping::Nobody => false,
            Ping::Somebody => !self.ui.get_sound_only_me(),
            Ping::Me => true,
        };
        if wanted && self.ui.get_sound_enabled() {
            self.player.play(&self.sound_id, self.ui.get_sound_volume());
        }
    }

    /// Redraws the list of sounds in Settings from what is on disk.
    fn refresh_sounds(&mut self) {
        self.sound_id = sound::known_or_default(&self.sound_id);
        let rows: Vec<SoundRow> = sound::list()
            .into_iter()
            .map(|sound| SoundRow {
                selected: sound.id == self.sound_id,
                id: sound.id.into(),
                name: sound.name.into(),
                builtin: sound.builtin,
            })
            .collect();
        self.ui.set_sounds(Rc::new(VecModel::from(rows)).into());
    }

    fn pick_sound(&mut self, id: String) {
        self.sound_id = id;
        self.ui.set_sound_status("".into());
        self.refresh_sounds();
        self.save_config();
    }

    /// Plays the chosen sound now, whether or not pings are switched on, and
    /// says why if it could not be.
    fn test_sound(&self) {
        self.ui.set_sound_status("".into());
        self.player.test(&self.sound_id, self.ui.get_sound_volume(), |why| {
            let _ = slint::invoke_from_event_loop(move || {
                let state = APP.with(|cell| cell.borrow().clone());
                if let Some(state) = state {
                    let text = tr!("Could not play the sound: {why}", "Не удалось воспроизвести звук: {why}", "Не вдалося відтворити звук: {why}", "Zvuk nije moguće pustiti: {why}");
                    state.borrow().ui.set_sound_status(text.into());
                }
            });
        });
    }

    /// Asks for a file and adds it to the sounds. The dialog blocks until it
    /// is answered, so it is opened from a thread of its own.
    fn add_sound(&mut self) {
        if self.ui.get_sound_busy() {
            return;
        }
        self.ui.set_sound_busy(true);
        self.ui.set_sound_status("".into());
        let title = tr!("Choose a sound", "Выберите звук", "Виберіть звук", "Izaberite zvuk");
        let filter = tr!("Sounds", "Звуки", "Звуки", "Zvukovi");
        in_background(
            move || {
                // Upper case too: the filter is matched exactly on Linux.
                let extensions: Vec<String> = sound::EXTENSIONS
                    .iter()
                    .flat_map(|ext| [ext.to_string(), ext.to_uppercase()])
                    .collect();
                rfd::FileDialog::new()
                    .set_title(title)
                    .add_filter(filter, &extensions)
                    .pick_file()
                    .map(|path| sound::add(&path))
            },
            |state, added| {
                state.ui.set_sound_busy(false);
                match added {
                    // Closed without choosing anything.
                    None => {}
                    Some(Ok(id)) => state.pick_sound(id),
                    Some(Err(err)) => {
                        let text = tr!("Could not add the sound: {err:#}", "Не удалось добавить звук: {err:#}", "Не вдалося додати звук: {err:#}", "Zvuk nije moguće dodati: {err:#}");
                        state.ui.set_sound_status(text.into());
                    }
                }
            },
        );
    }

    fn remove_sound(&mut self, id: &str) {
        self.ui.set_sound_status("".into());
        if let Err(err) = sound::remove(id) {
            self.ui.set_sound_status(format!("{err:#}").into());
        }
        // Falls back to the default sound if it was the chosen one.
        self.refresh_sounds();
        self.save_config();
    }

    /// Switches the interface language, and rewrites what Rust has already
    /// put on screen. The chat keeps its lines as they were written.
    fn set_language(&mut self, code: &str) {
        i18n::set_language(code);
        self.show_language();
        if self.room.is_none() {
            self.ui.set_room(tr!("none", "нет", "немає", "nema").into());
        }
        self.tick_threads();
        self.ui.set_hotkey_status(self.binds.status().message().into());
        self.ui.set_sound_status("".into());
        if !self.ui.get_update_busy() {
            self.ui.set_update_status("".into());
        }
        if let Some(found) = &self.pending_update {
            self.ui.set_update_version(tr!("version {}", "версию {}", "версію {}", "verziju {}", found.version).into());
        }
        // The connection line belongs to the network task, which rewrites it
        // in the new language the next time it looks (a second or so).
        self.save_config();
    }

    /// Puts up the "What's new" window, unless this release's has been closed
    /// before.
    fn show_news(&self) {
        if self.seen_news == news::VERSION {
            return;
        }
        let rows: Vec<NewsRow> = news::entries()
            .into_iter()
            .map(|(title, text)| NewsRow { title: title.into(), text: text.into() })
            .collect();
        self.ui.set_news(Rc::new(VecModel::from(rows)).into());
        self.ui.set_news_version(news::VERSION.into());
        self.ui.set_news_open(true);
    }

    /// Only once it is closed does it count as seen.
    fn news_closed(&mut self) {
        self.seen_news = news::VERSION.into();
        self.save_config();
    }

    /// Hands the UI the selected language: the bundled translation, and the
    /// lists that are built here.
    fn show_language(&self) {
        if let Err(err) = slint::select_bundled_translation(i18n::language()) {
            eprintln!("could not select the language: {err}");
        }
        self.ui.set_language(i18n::language().into());
        // The tag goes on the wire, so there has to be one list of roles:
        // `admin::ROLES`, rather than a second one in the .slint file.
        let roles: Vec<RoleChoice> = admin::ROLES
            .iter()
            .map(|role| RoleChoice {
                tag: role.tag.into(),
                name: role.label().into(),
                color: u32_to_color(role.color),
            })
            .collect();
        self.ui.set_role_choices(Rc::new(VecModel::from(roles)).into());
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
                    self.push_system(tr!("Your Peer ID: {short}", "Ваш Peer ID: {short}", "Ваш Peer ID: {short}", "Vaš Peer ID: {short}"));
                }
                NetEvent::StatusChanged { online, status_text } => {
                    self.ui.set_online(online);
                    self.ui.set_status_text(status_text.clone().into());
                    // Not said in the chat - the strip at the top already
                    // shows it - but worth having in the list with a time
                    // against it, which is what makes a drop-out readable
                    // after the fact.
                    self.log(
                        LogKind::Net,
                        &format!("{} - {status_text}", if online { tr!("online", "в сети", "у мережі", "na mreži") } else { tr!("offline", "не в сети", "не в мережі", "van mreže") }),
                    );
                }
                NetEvent::PeersUpdated { peers } => {
                    self.set_peers(peers);
                }
                NetEvent::MessageReceived { author, author_id, mid, text, visual } => {
                    let (tag, line) = threads::split(&text);
                    let ping = match tag {
                        Some(tag) => self.thread_heard(tag, &author, visual, line, &author_id, &mid),
                        None => self.push_row(
                            &author,
                            visual.nick_color,
                            &visual.role,
                            line,
                            false,
                            &author_id,
                            &mid,
                        ),
                    };
                    self.sound_ping(ping);
                }
                NetEvent::RoomSwitched { room, invite_ticket } => {
                    self.ui.set_invite_ticket(invite_ticket.into());
                    self.clear_peers();
                    // Joined through an invite code as well as from the list,
                    // so a group somebody invited us to is one we can get
                    // back to afterwards.
                    self.remember_group(&room);
                    self.set_room(Some(room.clone()));
                    self.push_system(tr!("Joined group '{room}'", "Вы вошли в группу «{room}»", "Ви увійшли до групи «{room}»", "Ušli ste u grupu „{room}”"));
                }
                NetEvent::RoomLeft => {
                    let left = self.room.clone();
                    self.set_room(None);
                    self.clear_peers();
                    if let Some(room) = left {
                        self.push_system(tr!("Left group '{room}'", "Вы вышли из группы «{room}»", "Ви вийшли з групи «{room}»", "Izašli ste iz grupe „{room}”"));
                    }
                    self.push_alert(no_group_notice());
                }
                NetEvent::AdminRightsChanged { is_admin, cert } => {
                    // The network task is the one that saw the order; this
                    // is the config's copy and the panel catching up. The
                    // chat line for it is written where the order is
                    // applied, so nothing is said twice.
                    let _ = is_admin;
                    self.admin_cert = cert;
                    self.refresh_admin_rights();
                    self.save_config();
                }
                NetEvent::AdminApplied { action, targets_me, target_label } => {
                    self.apply_admin(action, targets_me, &target_label);
                }
                NetEvent::SystemMessage(msg) => {
                    self.push_system(msg);
                }
                NetEvent::HiddenNick { author_id, nickname } => {
                    if nickname.is_empty() {
                        self.hidden_nicks.remove(&author_id);
                    } else {
                        self.hidden_nicks.insert(author_id.clone(), nickname);
                    }
                    self.refresh_hidden_nick(&author_id);
                }
                NetEvent::PhotosAllowed(allowed) => self.ui.set_photos_allowed(allowed),
                NetEvent::PolicyHeard { topic, policy } => self.policy_heard(topic, policy),
                NetEvent::PhotoFetched { hash, bytes } => self.photo_fetched(hash, bytes),
                NetEvent::LinkRequested(asked) => self.link_requested(asked),
            }
        }
    }

    // ---------------------------------------------------------------
    // Admin panel
    // ---------------------------------------------------------------

    /// Whether this client may give orders at all: the root always may, and
    /// an appointed administrator may while their certificate lasts.
    fn is_admin(&self) -> bool {
        admin::is_root() || self.admin_cert.is_some()
    }

    /// Tells the UI whether to offer the Admin panel, and keeps the expiry
    /// watch in step with the certificate.
    ///
    /// The root's build takes the first branch for good: there is no
    /// certificate to run out, and nothing on the wire that can take the
    /// panel away.
    fn refresh_admin_rights(&mut self) {
        let is_admin = self.is_admin();
        self.ui.set_is_admin(is_admin);
        self.ui.set_is_root(admin::is_root());
        // The Logs tab goes with the panel. Somebody looking at it when
        // their appointment ends would otherwise be left on a tab that is
        // no longer drawn, with nothing on screen at all.
        if !is_admin && self.ui.get_active_tab() == LOGS_TAB {
            self.ui.set_active_tab(0);
        }

        let Some(cert) = self.admin_cert.clone() else {
            self.admin_expiry_timer.stop();
            return;
        };
        if cert.expires == admin::CERT_UNTIL_REVOKED {
            self.admin_expiry_timer.stop();
            return;
        }
        // Checked on a timer rather than computed once: an appointment that
        // runs out while the app is open has to close the panel then, not
        // at the next launch. A minute's granularity is plenty for
        // something measured in days.
        let ui = self.ui.clone_strong();
        let expires = cert.expires;
        self.admin_expiry_timer.start(
            slint::TimerMode::Repeated,
            Duration::from_secs(60),
            move || {
                if now_millis() as u64 >= expires {
                    ui.set_is_admin(admin::is_root());
                    if !admin::is_root() && ui.get_active_tab() == LOGS_TAB {
                        ui.set_active_tab(0);
                    }
                }
            },
        );
    }

    /// Puts an order on the wire, where this client is allowed to give one.
    ///
    /// The checks here are only so the refusal reads properly: a client
    /// without the root key or a certificate cannot sign anything others
    /// would obey, whatever it sends (see `src/admin.rs`).
    fn send_admin_order(&mut self, action: AdminAction) {
        if !self.is_admin() {
            self.push_alert(tr!("You are not an administrator.", "Вы не администратор.", "Ви не адміністратор.", "Niste administrator."));
            return;
        }
        if action.requires_root() && !admin::is_root() {
            self.push_alert(
                tr!("Only the root administrator can appoint or remove administrators.",
                    "Назначать и снимать администраторов может только главный администратор (root).",
                    "Призначати й знімати адміністраторів може лише головний адміністратор (root).",
                    "Samo glavni administrator (root) može da postavlja i uklanja administratore."),
            );
            return;
        }
        if self.room.is_none() {
            self.push_alert(tr!("You are not in a group - the order was not given.",
                "Вы не в группе, команда не отправлена.",
                "Ви не в групі, команду не надіслано.",
                "Niste u grupi, komanda nije poslata."));
            return;
        }
        let who = action.target().map(net::short_id).unwrap_or_default();
        self.log(LogKind::Admin, &tr!("given: {}", "отправлено: {}", "надіслано: {}", "poslato: {}", describe_action(&action, &who)));
        let _ = self.cmd_tx.send(NetCommand::AdminOrder {
            profile: self.profile(),
            action,
        });
    }

    /// Opens the one dialog the Admin panel has, for an order that needs
    /// something typed before it can go out.
    fn open_admin_dialog(
        &mut self,
        pending: PendingAdmin,
        title: String,
        hint: String,
        placeholder: String,
        confirm: String,
    ) {
        if !self.is_admin() {
            return;
        }
        self.pending_admin = Some(pending);
        self.ui.set_admin_dialog_title(title.into());
        self.ui.set_admin_dialog_hint(hint.into());
        self.ui.set_admin_dialog_placeholder(placeholder.into());
        self.ui.set_admin_dialog_confirm_text(confirm.into());
        self.ui.set_admin_dialog_input("".into());
        // The dialog takes the keyboard itself as it appears (see its
        // `init` in app.slint).
        self.ui.set_admin_dialog_open(true);
    }

    /// Turns what was typed into the order that was waiting for it.
    fn confirm_admin_dialog(&mut self, text: String) {
        let Some(pending) = self.pending_admin.take() else { return };
        let text = text.trim().to_string();
        let action = match pending {
            PendingAdmin::Rename { target } => {
                // A rename has to say what to. The rest of the order is
                // still in hand, so say so rather than sending an order that
                // would blank somebody's name.
                let nickname = net::sanitize_line(&text, net::MAX_NICKNAME_CHARS);
                if nickname.is_empty() {
                    self.push_alert(tr!("A nickname cannot be empty - nobody was renamed.",
                        "Ник не может быть пустым, никто не переименован.",
                        "Нік не може бути порожнім, нікого не перейменовано.",
                        "Nadimak ne može biti prazan, niko nije preimenovan."));
                    return;
                }
                AdminAction::SetNickname { target, nickname }
            }
            // Nothing typed takes it off.
            PendingAdmin::HiddenNick { target } => AdminAction::SetHiddenNick {
                target,
                nickname: net::sanitize_line(&text, net::MAX_NICKNAME_CHARS),
            },
            // A reason is worth having and never required: a timeout with
            // nothing typed is still a timeout.
            PendingAdmin::Timeout { target, seconds } => AdminAction::Timeout {
                target,
                seconds,
                reason: net::sanitize_line(&text, admin::MAX_REASON_CHARS),
            },
            PendingAdmin::Untimeout { target } => AdminAction::ClearTimeout {
                target,
                reason: net::sanitize_line(&text, admin::MAX_REASON_CHARS),
            },
            PendingAdmin::Unadmin { target } => AdminAction::RevokeAdmin {
                target,
                reason: net::sanitize_line(&text, admin::MAX_REASON_CHARS),
            },
        };
        self.send_admin_order(action);
    }

    /// Carries out an order the network task has already checked and
    /// enforced: the part of it that is on screen.
    fn apply_admin(&mut self, action: AdminAction, targets_me: bool, target_label: &str) {
        // "you" where the order names the reader, so a line about them is
        // not written in the third person.
        let who = &if targets_me { tr!("you", "вас", "вас", "vas") } else { target_label.to_string() };
        // Every order that was actually obeyed, with a time against it -
        // including the ones that say nothing in the chat because nothing
        // on this client changed.
        self.log(LogKind::Admin, &tr!("carried out: {}", "выполнено: {}", "виконано: {}", "izvršeno: {}", describe_action(&action, who)));
        match action {
            AdminAction::DeleteMessage { mid } => {
                if self.delete_message(&mid) {
                    self.push_system(tr!("A message was deleted by an administrator.",
                        "Администратор удалил сообщение.",
                        "Адміністратор видалив повідомлення.",
                        "Administrator je obrisao poruku."));
                }
            }
            AdminAction::SetNickname { nickname, .. } => {
                if targets_me {
                    // Applied at the source: the name goes out on the next
                    // announcement, so everyone else learns it the ordinary
                    // way rather than having to be told twice.
                    self.ui.set_nickname(nickname.clone().into());
                    self.save_config();
                    self.send_announce();
                    self.push_alert(tr!(
                        "An administrator changed your nickname to '{nickname}'.",
                            "Администратор сменил ваш ник на «{nickname}».",
                            "Адміністратор змінив ваш нік на «{nickname}».",
                            "Administrator vam je promenio nadimak u „{nickname}”."
                    ));
                } else {
                    self.push_system(tr!(
                        "An administrator changed {who}'s nickname to '{nickname}'.",
                            "Администратор сменил ник {who} на «{nickname}».",
                            "Адміністратор змінив нік {who} на «{nickname}».",
                            "Administrator je promenio nadimak za {who} u „{nickname}”."
                    ));
                }
            }
            AdminAction::SetHiddenNick { nickname, .. } => {
                if targets_me {
                    self.ui.set_hidden_nick(nickname.clone().into());
                    self.save_config();
                    self.send_announce();
                    self.refresh_hidden_nick(&self.ui.get_peer_id());
                }
                let text = match (targets_me, nickname.is_empty()) {
                    (true, false) => tr!("An administrator changed your hidden nickname to '{nickname}'.",
                        "Администратор сменил ваш скрытый ник на «{nickname}».",
                        "Адміністратор змінив ваш прихований нік на «{nickname}».",
                        "Administrator vam je promenio skriveni nadimak u „{nickname}”."),
                    (true, true) => tr!("An administrator removed your hidden nickname.",
                        "Администратор убрал ваш скрытый ник.",
                        "Адміністратор прибрав ваш прихований нік.",
                        "Administrator vam je uklonio skriveni nadimak."),
                    (false, false) => tr!("An administrator changed {who}'s hidden nickname to '{nickname}'.",
                        "Администратор сменил скрытый ник {who} на «{nickname}».",
                        "Адміністратор змінив прихований нік {who} на «{nickname}».",
                        "Administrator je promenio skriveni nadimak za {who} u „{nickname}”."),
                    (false, true) => tr!("An administrator removed {who}'s hidden nickname.",
                        "Администратор убрал скрытый ник {who}.",
                        "Адміністратор прибрав прихований нік {who}.",
                        "Administrator je uklonio skriveni nadimak za {who}."),
                };
                if targets_me { self.push_alert(text) } else { self.push_system(text) }
            }
            AdminAction::ForceUpdate {} => self.start_countdown(),
            AdminAction::SetNickColor { color, .. } => {
                if targets_me {

                    self.ui.set_nick_color(u32_to_color(color));
                    self.save_config();
                    self.send_announce();
                    self.push_alert(tr!("An administrator changed the colour of your nickname.",
                        "Администратор сменил цвет вашего ника.",
                        "Адміністратор змінив колір вашого ніка.",
                        "Administrator vam je promenio boju nadimka."));
                } else {
                    self.push_system(tr!(
                        "An administrator changed the colour of {who}'s nickname.",
                            "Администратор сменил цвет ника {who}.",
                            "Адміністратор змінив колір ніка {who}.",
                            "Administrator je promenio boju nadimka za {who}."
                    ));
                }
            }
            AdminAction::SetRole { ref role, .. } => {
                // Held to the roles this build knows before it is shown, so
                // the line says the same thing the pill will.
                let named = admin::role(role);
                let what = named
                    .map(|role| tr!("the role {} ({})", "роль «{}» ({})", "роль «{}» ({})", "ulogu „{}” ({})", role.label(), role.tag))
                    .unwrap_or_default();
                if targets_me {
                    // Applied at the source, exactly as a nickname is: the
                    // role goes out with the next announcement, and that is
                    // how everyone else comes to draw it.
                    self.own_role = named.map(|role| role.tag.to_string()).unwrap_or_default();
                    self.save_config();
                    self.send_announce();
                    match named {
                        Some(_) => self.push_alert(tr!("An administrator gave you {what}.", "Администратор выдал вам {what}.", "Адміністратор видав вам {what}.", "Administrator vam je dao {what}.")),
                        None => self.push_alert(tr!("An administrator took your role away.", "Администратор снял с вас роль.", "Адміністратор зняв з вас роль.", "Administrator vam je oduzeo ulogu.")),
                    }
                } else {
                    match named {
                        Some(_) => self.push_system(tr!(
                            "An administrator gave {who} {what}.", "Администратор выдал {who} {what}.", "Адміністратор видав {who} {what}.", "Administrator je korisniku {who} dao {what}."
                        )),
                        None => self.push_system(tr!(
                            "An administrator took {who}'s role away.", "Администратор снял роль с {who}.", "Адміністратор зняв роль з {who}.", "Administrator je korisniku {who} oduzeo ulogu."
                        )),
                    }
                }
            }
            AdminAction::Timeout { ref target, seconds, ref reason } => {
                self.remember_timeout(target, seconds, reason);
                let reason = reason.clone();
                let how_long = admin::duration_label(seconds);
                let because = if reason.is_empty() {
                    String::new()
                } else {
                    tr!(" Reason: {reason}", " Причина: {reason}", " Причина: {reason}", " Razlog: {reason}")
                };
                if targets_me {
                    self.admin_timeout = Some(AdminTimeout {
                        until: (seconds != admin::TIMEOUT_UNTIL_LIFTED)
                            .then(|| Instant::now() + Duration::from_secs(seconds)),
                        reason: reason.clone(),
                    });
                    self.push_alert(tr!(
                        "An administrator timed you out ({how_long}). You cannot send \
                         messages until it ends.{because}",
                            "Администратор выдал вам тайм-аут ({how_long}). До его окончания вы не можете писать.{because}",
                            "Адміністратор видав вам тайм-аут ({how_long}). До його завершення ви не можете писати.{because}",
                            "Administrator vam je dao tajm-aut ({how_long}). Dok traje, ne možete da pišete.{because}"
                    ));
                } else {
                    self.push_system(tr!(
                        "An administrator timed {who} out ({how_long}).{because}",
                            "Администратор выдал {who} тайм-аут ({how_long}).{because}",
                            "Адміністратор видав {who} тайм-аут ({how_long}).{because}",
                            "Administrator je korisniku {who} dao tajm-aut ({how_long}).{because}"
                    ));
                }
            }
            AdminAction::GrantAdmin { ref cert } => {
                // A fresh appointment cancels any revocation of that key:
                // the list is of people whose rights were taken back, and
                // this one's were given again.
                let key = cert.key.clone();
                self.revoked_admins.retain(|id| *id != key);
                let how_long = if cert.expires == admin::CERT_UNTIL_REVOKED {
                    tr!("until it is revoked", "до отзыва", "до відкликання", "do opoziva").to_string()
                } else {
                    tr!(
                        "for {}", "на {}", "на {}", "na {}",
                        admin::duration_label(
                            (cert.expires.saturating_sub(cert.issued)) / 1000
                        )
                    )
                };
                if targets_me {
                    // The network task has already taken the certificate;
                    // this keeps it for the next launch.
                    self.admin_cert = Some(cert.clone());
                    self.refresh_admin_rights();
                    self.push_alert(tr!(
                        "You were made an administrator {how_long}. Right-click a \
                         message for the Admin panel.",
                            "Вас назначили администратором ({how_long}). Панель администратора открывается правой кнопкой мыши по сообщению.",
                            "Вас призначили адміністратором ({how_long}). Панель адміністратора відкривається правою кнопкою миші на повідомленні.",
                            "Postavljeni ste za administratora ({how_long}). Administratorski panel se otvara desnim klikom na poruku."
                    ));
                } else {
                    self.push_system(tr!(
                        "{} was made an administrator {how_long}.", "{} теперь администратор ({how_long}).", "{} тепер адміністратор ({how_long}).", "{} je sada administrator ({how_long}).",
                        cert.name
                    ));
                }
                self.save_config();
            }
            AdminAction::RevokeAdmin { ref target, ref reason } => {
                if !self.revoked_admins.iter().any(|id| id == target) {
                    self.revoked_admins.push(target.clone());
                }
                let because = if reason.is_empty() {
                    String::new()
                } else {
                    tr!(" Reason: {reason}", " Причина: {reason}", " Причина: {reason}", " Razlog: {reason}")
                };
                if targets_me {
                    self.admin_cert = None;
                    self.refresh_admin_rights();
                    // The root cannot lose its own rights, whatever is on
                    // the wire: they are the key in the binary.
                    if admin::is_root() {
                        self.push_system(tr!(
                            "An order removed your appointment, which the root \
                             administrator does not have.{because}",
                                "Пришла команда снять вас с должности, но у главного администратора её и нет.{because}",
                                "Надійшла команда зняти вас з посади, але головний адміністратор її й не має.{because}",
                                "Stigla je komanda da se razrešite dužnosti, ali glavni administrator je i nema.{because}"
                        ));
                    } else {
                        self.push_alert(tr!(
                            "You are no longer an administrator.{because}",
                                "Вы больше не администратор.{because}",
                                "Ви більше не адміністратор.{because}",
                                "Više niste administrator.{because}"
                        ));
                    }
                } else {
                    self.push_system(tr!(
                        "{who} is no longer an administrator.{because}",
                            "{who} больше не администратор.{because}",
                            "{who} більше не адміністратор.{because}",
                            "{who} više nije administrator.{because}"
                    ));
                }
                self.save_config();
            }
            AdminAction::ClearTimeout { ref target, ref reason } => {
                self.admin_timeouts.retain(|(id, _, _)| id != target);
                self.save_config();
                let because = if reason.is_empty() {
                    String::new()
                } else {
                    tr!(" Reason: {reason}", " Причина: {reason}", " Причина: {reason}", " Razlog: {reason}")
                };
                if targets_me {
                    self.admin_timeout = None;
                    self.push_system(tr!(
                        "An administrator lifted your timeout.{because}",
                            "Администратор снял ваш тайм-аут.{because}",
                            "Адміністратор зняв ваш тайм-аут.{because}",
                            "Administrator vam je skinuo tajm-aut.{because}"
                    ));
                } else {
                    self.push_system(tr!(
                        "An administrator lifted {who}'s timeout.{because}",
                            "Администратор снял тайм-аут с {who}.{because}",
                            "Адміністратор зняв тайм-аут з {who}.{because}",
                            "Administrator je korisniku {who} skinuo tajm-aut.{because}"
                    ));
                }
            }
        }
    }

    /// Writes a timeout down, so that closing the app is not a way out of
    /// it (see `Config::admin_timeouts`).
    fn remember_timeout(&mut self, target: &str, seconds: u64, reason: &str) {
        let deadline = if seconds == admin::TIMEOUT_UNTIL_LIFTED {
            0
        } else {
            // Saturating: a timeout long enough to overflow this is one
            // nobody will outlive anyway.
            now_millis().saturating_add((seconds as i64).saturating_mul(1000))
        };
        self.admin_timeouts.retain(|(id, _, _)| id != target);
        self.admin_timeouts.push((target.to_string(), deadline, reason.to_string()));
        self.save_config();
    }

    /// Puts the timeouts remembered from the last run back in force: the
    /// network task enforces them on everyone else, and one naming this
    /// client closes its own message box again.
    ///
    /// Expired ones are dropped here rather than kept and ignored, so the
    /// list does not grow forever.
    fn restore_timeouts(&mut self) {
        let now = now_millis();
        let before = self.admin_timeouts.len();
        self.admin_timeouts
            .retain(|(_, deadline, _)| *deadline == 0 || *deadline > now);
        // Written back whether or not anything is left to restore: the point
        // of the pruning is that the list does not keep what has run out.
        if self.admin_timeouts.len() != before {
            self.save_config();
        }

        let mutes: Vec<(String, Option<u64>)> = self
            .admin_timeouts
            .iter()
            .map(|(id, deadline, _)| {
                let left = (*deadline != 0)
                    .then(|| deadline.saturating_sub(now).max(0) as u64 / 1000);
                (id.clone(), left)
            })
            .collect();

        if let Some((_, deadline, reason)) = self
            .admin_timeouts
            .iter()
            .find(|(id, _, _)| *id == self.own_id)
        {
            let left = (*deadline != 0)
                .then(|| Duration::from_millis(deadline.saturating_sub(now).max(0) as u64));
            self.admin_timeout = Some(AdminTimeout {
                until: left.map(|left| Instant::now() + left),
                reason: reason.clone(),
            });
        }

        if mutes.is_empty() {
            return;
        }
        let _ = self.cmd_tx.send(NetCommand::RestoreTimeouts { mutes });
    }

    /// Puts back what the config remembers about administrators: this
    /// client's own appointment, and the removals it has heard.
    ///
    /// The certificate is re-checked here and again in the network task, so
    /// an expired one is dropped rather than carried around, and a
    /// hand-written one never counts at all.
    fn restore_admin_state(&mut self) {
        if let Some(cert) = self.admin_cert.clone() {
            if !admin::verify_cert(&cert, now_millis() as u64) || cert.key != self.own_id {
                self.admin_cert = None;
                self.save_config();
            }
        }
        let _ = self.cmd_tx.send(NetCommand::RestoreAdminState {
            cert: self.admin_cert.as_ref().map(admin::encode_cert),
            revoked: self.revoked_admins.clone(),
        });
        let _ = self.cmd_tx.send(NetCommand::RestorePolicies { policies: self.group_policies.clone() });
        self.refresh_admin_rights();
    }

    /// The updater's one line in Settings, and nothing else: progress, which
    /// is written over several times a second while a download runs and is
    /// worth nobody's attention afterwards.
    fn update_progress(&self, text: &str) {
        self.ui.set_update_status(text.into());
    }

    /// Something the user should see even if they never open Settings: it
    /// goes in that line, in the chat, and in the Logs tab.
    fn update_note(&mut self, text: impl Into<String>) {
        let text = text.into();
        self.update_progress(&text);
        self.push_system(text);
    }

    /// The same, for what did not work. In red, since the answer is usually
    /// "install it yourself, then".
    fn update_warn(&mut self, text: impl Into<String>) {
        let text = text.into();
        self.update_progress(&text);
        self.push_alert(text);
    }

    /// Starts - or stops - the standing check for a newer build, following
    /// the switch in Settings.
    ///
    /// The timer is held in the state rather than leaked, so turning the
    /// switch off really is the end of it: a client that has been told not
    /// to look does not look.
    fn arm_update_checks(&mut self) {
        if !self.ui.get_auto_update_check() {
            self.update_check_timer.stop();
            return;
        }
        self.update_check_timer.start(slint::TimerMode::Repeated, UPDATE_CHECK_INTERVAL, || {
            let state = APP.with(|cell| cell.borrow().clone());
            if let Some(state) = state {
                state.borrow_mut().start_update_check(false);
            }
        });
    }

    /// Asks GitHub whether there is a newer build.
    ///
    /// `manual` is the difference between the user pressing "Check now" and
    /// the check that runs at startup: a quiet failure (no network yet, say)
    /// is worth a line in the chat only when somebody actually asked.
    fn start_update_check(&mut self, manual: bool) {
        if self.ui.get_update_busy() {
            return;
        }
        // A build already staged is the end of the story until it is run:
        // checking again would only offer to download what is sitting on
        // disk, and installing over it twice is not better than once.
        if self.ui.get_update_ready() {
            return;
        }
        self.ui.set_update_busy(true);
        self.update_progress(&tr!("Asking GitHub for the newest build...", "Проверяем новую версию на GitHub...", "Перевіряємо нову версію на GitHub...", "Proveravamo najnoviju verziju na GitHub-u..."));
        let prerelease = self.ui.get_update_prerelease();
        let auto_install = self.ui.get_auto_update_install();

        in_background(
            move || update::check(prerelease),
            move |state, found| {
                state.ui.set_update_busy(false);
                // Asked for by the root in the meantime, perhaps.
                let forced = state.update_forced;
                let manual = manual || forced;
                match found {
                    Ok(None) => {
                        state.update_forced = false;
                        let text = tr!(
                            "Up to date: version {} is the newest there is.",
                                "Обновлений нет: {} — самая новая версия.",
                                "Оновлень немає: {} — найновіша версія.",
                                "Nema ažuriranja: {} je najnovija verzija.",
                            update::CURRENT_VERSION
                        );
                        if manual {
                            state.update_note(text);
                        } else {
                            state.update_progress(&text);
                            state.log(LogKind::Info, &text);
                        }
                    }
                    Ok(Some(found)) => {
                        state.ui.set_update_available(true);
                        state.ui.set_update_version(tr!("version {}", "версию {}", "версію {}", "verziju {}", found.version).into());
                        state.update_note(tr!("Update: {}.", "Обновление: {}.", "Оновлення: {}.", "Ažuriranje: {}.", found.summary()));
                        // The chat gets the short version; the line in
                        // Settings has room for what the release says it is.
                        state.update_progress(&found.details());
                        state.pending_update = Some(found);
                        // The whole point of the "install without asking"
                        // switch: the check runs into the download, and the
                        // user is told what happened rather than asked.
                        if auto_install || forced {
                            state.start_update_download();
                        }
                    }
                    Err(err) => {
                        state.update_forced = false;
                        let text = tr!("Could not check for updates: {err:#}", "Не удалось проверить обновления: {err:#}", "Не вдалося перевірити оновлення: {err:#}", "Provera ažuriranja nije uspela: {err:#}");
                        if manual {
                            state.update_warn(text);
                        } else {
                            state.update_progress(&text);
                            state.log(LogKind::Warn, &text);
                        }
                    }
                }
            },
        );
    }

    /// Fetches the build the last check found, checks the root's signature
    /// on it, and puts it in place of this one.
    fn start_update_download(&mut self) {
        if self.ui.get_update_busy() {
            return;
        }
        let Some(found) = self.pending_update.clone() else {
            self.update_warn(tr!("There is nothing to install - check for updates first.",
                "Устанавливать нечего, сначала проверьте обновления.",
                "Встановлювати нічого, спершу перевірте оновлення.",
                "Nema šta da se instalira, prvo proverite ažuriranja."));
            return;
        };
        // Asked before the download rather than after it: a copy running
        // from somewhere read-only can never swap itself out, and finding
        // that out thirty megabytes later is a waste of somebody's
        // connection.
        if let Err(err) = update::can_replace_self() {
            self.update_forced = false;
            self.update_warn(tr!("{err:#} The release is at {}", "{err:#} Релиз лежит здесь: {}", "{err:#} Реліз лежить тут: {}", "{err:#} Izdanje je ovde: {}", found.page_url));
            return;
        }

        self.ui.set_update_busy(true);
        self.update_note(tr!(
            "Fetching version {} ({})...", "Скачиваем версию {} ({})...", "Завантажуємо версію {} ({})...", "Preuzimamo verziju {} ({})...",
            found.version, found.asset_name
        ));

        let version = found.version.to_string();
        in_background(
            move || {
                // Progress is posted to the UI thread, so it is thinned out
                // here: a 30 MB download would otherwise wake the event loop
                // five hundred times to redraw one line of text.
                let mut next_report = 0u64;
                let label = found.version.to_string();
                let binary = update::fetch(&found, move |done, total| {
                    if done < next_report {
                        return;
                    }
                    next_report = done + 1024 * 1024;
                    let text = if total > 0 {
                        tr!(
                            "Fetching version {label}: {}% ({} of {})", "Скачиваем версию {label}: {}% ({} из {})", "Завантажуємо версію {label}: {}% ({} з {})", "Preuzimamo verziju {label}: {}% ({} od {})",
                            done * 100 / total,
                            human_bytes(done),
                            human_bytes(total)
                        )
                    } else {
                        tr!("Fetching version {label}: {} so far", "Скачиваем версию {label}: уже {}", "Завантажуємо версію {label}: вже {}", "Preuzimamo verziju {label}: do sada {}", human_bytes(done))
                    };
                    post_update_progress(text);
                })?;
                update::install(&binary)
            },
            move |state, installed| match installed {
                Ok(path) => {
                    state.pending_update = None;
                    state.installed_update = Some(path);
                    state.ui.set_update_busy(false);
                    state.ui.set_update_available(false);
                    state.ui.set_update_ready(true);
                    state.ui.set_update_version(tr!("Version {version}", "Версия {version}", "Версія {version}", "Verzija {version}").into());
                    state.update_note(tr!(
                        "Version {version} is in place - restart to run it.",
                            "Версия {version} установлена, перезапустите приложение.",
                            "Версію {version} встановлено, перезапустіть застосунок.",
                            "Verzija {version} je instalirana, pokrenite aplikaciju ponovo."
                    ));
                    if state.update_forced {
                        state.restart_into_update();
                    }
                }
                Err(err) => {
                    state.update_forced = false;
                    state.ui.set_update_busy(false);
                    state.update_warn(tr!("Update failed: {err:#}", "Не удалось обновиться: {err:#}", "Не вдалося оновитися: {err:#}", "Ažuriranje nije uspelo: {err:#}"));
                }
            },
        );
    }

    /// Restarts into the build that was just installed: closes the window,
    /// which is what tells the room we are going, and leaves the new copy to
    /// `main` once this process has finished going.
    ///
    /// Started there rather than here on purpose. Both copies run from the
    /// same identity key, and two nodes answering for one Peer ID - even for
    /// the two seconds it takes to say goodbye - is not something to put in
    /// front of the other clients.
    fn restart_into_update(&mut self) {
        if self.installed_update.is_none() {
            return;
        }
        self.restart_requested = true;
        self.save_config();
        let _ = self.ui.hide();
    }

    /// Puts the release's page on the clipboard, for the copies that cannot
    /// replace themselves and have to be replaced by hand.
    fn copy_release_link(&mut self) {
        let link = match &self.pending_update {
            Some(found) if !found.page_url.is_empty() => found.page_url.clone(),
            _ => format!("https://github.com/{}/releases/latest", update::REPO),
        };
        color::copy_to_clipboard(&link);
        self.update_progress(&tr!("Copied: {link}", "Скопировано: {link}", "Скопійовано: {link}", "Kopirano: {link}"));
    }

    /// Takes one message out of the chat, wherever it is in the history, or out
    /// of the thread it was said in. Its own thread goes with it. Says whether there was one to take out: a client that never received
    /// the line has nothing to delete and nothing to report.
    fn delete_message(&mut self, mid: &str) -> bool {
        if mid.is_empty() {
            return false;
        }
        // Somebody who came later may have the thread and not the message.
        let mut deleted = self.thread_index(mid).is_some();
        self.drop_thread(mid);
        let is_it = |rows: &VecModel<MessageRow>| rows.iter().position(|row| row.mid == mid);
        if let Some(index) = is_it(&self.messages) {
            self.messages.remove(index);
            deleted = true;
        }
        for at in 0..self.threads.len() {
            let Some(index) = is_it(&self.threads[at].rows) else { continue };
            self.threads[at].rows.remove(index);
            self.threads[at].count = self.threads[at].count.saturating_sub(1);
            deleted = true;
            if self.threads[at].count > 0 {
                self.show_thread_state(at);
                continue;
            }
            // Nothing is left of it. Whoever has it open may still go on.
            let root = self.threads[at].root.clone();
            self.detach_thread(&root);
            if self.open_thread.as_deref() == Some(&root) {
                self.show_thread_state(at);
            } else {
                self.threads.remove(at);
            }
            break;
        }
        deleted
    }

    // ---------------------------------------------------------------
    // Threads (see src/threads.rs)
    // ---------------------------------------------------------------

    fn thread_index(&self, root: &str) -> Option<usize> {
        self.threads.iter().position(|thread| thread.root == root)
    }

    fn open_thread_index(&self) -> Option<usize> {
        self.thread_index(self.open_thread.as_deref()?)
    }

    /// Shows a thread in place of the group's chat, or the chat again. What
    /// was being typed stays where it was typed.
    fn show_view(&mut self, root: Option<String>) {
        if self.open_thread == root {
            return;
        }
        let typed = self.ui.get_message_input().to_string();
        match self.open_thread_index() {
            Some(at) => {
                self.threads[at].draft = typed;
                // Opened, and nothing was said: there is no thread.
                if self.threads[at].count == 0 {
                    self.threads.remove(at);
                }
            }
            None if self.open_thread.is_none() => {
                self.chat_draft = typed;
                self.ui.invoke_chat_save_scroll();
            }
            None => {}
        }
        self.close_mention_suggestions();
        self.clear_reply();
        // A photo picked for one place is not for the other.
        if matches!(self.viewed, Some(Viewed::Outgoing(_))) {
            self.close_viewer();
        }

        self.open_thread = root;
        let draft = match self.open_thread_index() {
            Some(at) => {
                let thread = &mut self.threads[at];
                thread.unread = false;
                thread.pinged = false;
                self.ui.set_messages(slint::ModelRc::from(thread.rows.clone()));
                self.ui.set_thread_title(thread.title.clone().into());
                self.ui.set_chat_missed(0);
                self.ui.set_thread_open(true);
                let draft = std::mem::take(&mut thread.draft);
                self.show_thread_state(at);
                self.ui.invoke_chat_pin_bottom();
                self.queue_scroll();
                draft
            }
            None => {
                self.open_thread = None;
                self.ui.set_messages(slint::ModelRc::from(self.messages.clone()));
                self.ui.set_thread_open(false);
                let ui = self.ui.clone_strong();
                // Once the list has its height back.
                slint::Timer::single_shot(Duration::from_millis(16), move || ui.invoke_chat_restore_scroll());
                std::mem::take(&mut self.chat_draft)
            }
        };
        self.set_input_length(&draft);
        let cursor = draft.len() as i32;
        self.ui.invoke_replace_chat_input(draft.into(), cursor);
    }

    /// "Create thread" and "Open thread", and a click on the line under a
    /// message. A new one is only this client's until something is said in it.
    fn open_thread(&mut self, root: &str) {
        self.drop_old_threads();
        if self.thread_index(root).is_none() {
            let Some(row) = self.messages.iter().find(|row| row.mid == root && row.can_thread) else { return };
            if !self.room.as_deref().is_some_and(|room| net::same_room(room, &row.room)) {
                self.push_alert(tr!("That message is from another group.",
                    "Это сообщение из другой группы.",
                    "Це повідомлення з іншої групи.",
                    "Ta poruka je iz druge grupe."));
                return;
            }
            self.new_thread(root, threads::title(&format!("{}: {}", row.author, row.text)));
        }
        self.show_view(Some(root.to_string()));
        self.ui.invoke_focus_chat_input();
    }

    /// A thread in the current group with nothing said in it yet. Gives its
    /// place in the list.
    fn new_thread(&mut self, root: &str, title: String) -> usize {
        while self.threads.len() >= threads::MAX_THREADS {
            let open = self.open_thread.clone();
            let oldest = self
                .threads
                .iter()
                .filter(|thread| Some(&thread.root) != open.as_ref())
                .min_by_key(|thread| thread.started)
                .map(|thread| thread.root.clone());
            let Some(oldest) = oldest else { break };
            self.drop_thread(&oldest);
        }
        let rows = Rc::new(VecModel::default());
        // The message itself comes first, where this client has it.
        if let Some(mut row) = self.messages.iter().find(|row| row.mid == root) {
            row.can_thread = false;
            row.thread = "".into();
            rows.push(row);
        }
        self.threads.push(Thread {
            root: root.into(),
            room: self.room.clone().unwrap_or_default(),
            title,
            started: 0,
            count: 0,
            rows,
            unread: false,
            pinged: false,
            draft: String::new(),
        });
        self.threads.len() - 1
    }

    /// Something was said in a thread by somebody else.
    fn thread_heard(
        &mut self,
        tag: threads::Tag,
        author: &str,
        visual: net::PeerVisual,
        line: &str,
        author_id: &str,
        mid: &str,
    ) -> Ping {
        self.drop_old_threads();
        let Some(started) = threads::started_at(tag.started, now_millis()) else { return Ping::Nobody };
        let Some((mut row, ping)) =
            self.make_row(author, visual.nick_color, &visual.role, line, false, author_id, mid)
        else {
            return Ping::Nobody;
        };
        // The network task lets through no photo where there should be none,
        // but it does not look inside a thread; nor does it fetch these.
        let photo = PhotoRef::parse(&row.photo_line);
        if photo.is_some() && !self.ui.get_photos_allowed() {
            return Ping::Nobody;
        }
        let room = self.room.clone().unwrap_or_default();
        let at = match self.thread_index(&tag.root) {
            // The same message cannot have been said in two groups.
            Some(at) if !net::same_room(&self.threads[at].room, &room) => return Ping::Nobody,
            Some(at) => at,
            None => self.new_thread(&tag.root, tag.title),
        };
        row.can_thread = false;
        self.add_row(Some(at), row);
        self.thread_grew(at, started, author, ping == Ping::Me);
        if let Some(photo) = photo {
            let _ = self.cmd_tx.send(NetCommand::FetchPhoto { photo });
        }
        ping
    }

    /// One more message in a thread, which may be what makes it one.
    fn thread_grew(&mut self, at: usize, started: i64, author: &str, pings_me: bool) {
        let open = self.open_thread_index() == Some(at);
        let thread = &mut self.threads[at];
        let is_new = thread.count == 0;
        if is_new {
            // By the first message heard, so that nobody can end it early.
            thread.started = started;
        }
        thread.count += 1;
        let first_ping = pings_me && !open && !thread.pinged;
        thread.unread |= !open;
        thread.pinged |= pings_me && !open;
        let (root, title) = (thread.root.clone(), thread.title.clone());

        let has_root = self.messages.iter().any(|row| row.mid == root.as_str());
        let has_way_in = has_root || self.messages.iter().any(|row| row.thread == root.as_str());
        if first_ping {
            self.point_at_thread(at, true, tr!("{author} mentioned you in the thread \"{title}\"",
                "{author} упоминает вас в ветке «{title}»",
                "{author} згадує вас у гілці «{title}»",
                "{author} vas pominje u niti „{title}”"));
        } else if is_new && has_root {
            self.point_at_thread(at, false, tr!("{author} started the thread \"{title}\"",
                "{author} начинает ветку «{title}»",
                "{author} починає гілку «{title}»",
                "{author} započinje nit „{title}”"));
        } else if !has_way_in {
            // Begun before this client came, or cleared away since.
            self.point_at_thread(at, false, tr!("Thread \"{title}\"", "Ветка «{title}»", "Гілка «{title}»", "Nit „{title}”"));
        }
        self.show_thread_state(at);
        if !self.thread_timer.running() {
            self.thread_timer.start(slint::TimerMode::Repeated, THREAD_TICK, || with_state(AppState::tick_threads));
        }
    }

    /// A line in the group's chat that leads to a thread: the message it hangs
    /// on may be far up, or not here at all.
    fn point_at_thread(&mut self, at: usize, pings_me: bool, text: String) {
        let system = tr!("System", "Система", "Система", "Sistem");
        let Some((mut row, _)) = self.make_row(&system, SYSTEM_COLOR, "", &text, true, "", "") else { return };
        row.thread = self.threads[at].root.clone().into();
        row.mentions_me = pings_me;
        self.log(LogKind::Info, &text);
        self.add_row(None, row);
    }

    /// Writes what there is to say about a thread under the messages that lead
    /// to it, and above it if it is open.
    fn show_thread_state(&self, at: usize) {
        let thread = &self.threads[at];
        let now = now_millis();
        if self.open_thread.as_deref() == Some(&thread.root) {
            self.ui.set_thread_info(if thread.count > 0 {
                threads::time_left(thread.started, now).into()
            } else {
                tr!("New thread, lasts 5 h", "Новая ветка, на 5 ч", "Нова гілка, на 5 год", "Nova nit, traje 5 h").into()
            });
        }
        if thread.count == 0 {
            return;
        }
        let label = threads::label(thread.count, thread.started, now);
        for (index, row) in self.messages.iter().enumerate() {
            let leads = row.thread == thread.root.as_str() || row.mid == thread.root.as_str();
            let same = row.thread == thread.root.as_str()
                && row.thread_label == label.as_str()
                && (row.thread_unread, row.thread_pinged) == (thread.unread, thread.pinged);
            if leads && !same {
                self.messages.set_row_data(index, MessageRow {
                    thread: thread.root.clone().into(),
                    thread_label: label.clone().into(),
                    thread_unread: thread.unread,
                    thread_pinged: thread.pinged,
                    ..row
                });
            }
        }
    }

    /// Takes away everything in the group's chat that leads to a thread.
    fn detach_thread(&self, root: &str) {
        for index in (0..self.messages.row_count()).rev() {
            let Some(row) = self.messages.row_data(index).filter(|row| row.thread == root) else { continue };
            if row.is_system {
                self.messages.remove(index);
            } else {
                self.messages.set_row_data(index, MessageRow { thread: "".into(), ..row });
            }
        }
    }

    /// Forgets a thread, closing it if it is open.
    fn drop_thread(&mut self, root: &str) {
        if self.open_thread.as_deref() == Some(root) {
            self.show_view(None);
        }
        self.detach_thread(root);
        self.threads.retain(|thread| thread.root != root);
    }

    /// Drops the threads whose time is up.
    fn drop_old_threads(&mut self) {
        let now = now_millis();
        let over: Vec<String> = self
            .threads
            .iter()
            .filter(|thread| thread.count > 0 && threads::is_over(thread.started, now))
            .map(|thread| thread.root.clone())
            .collect();
        for root in over {
            let open = self.open_thread.as_deref() == Some(&root);
            self.drop_thread(&root);
            if open {
                self.push_system(tr!("The thread was deleted: its 5 hours are up.",
                    "Ветка удалена: прошло 5 часов.",
                    "Гілку видалено: минуло 5 годин.",
                    "Nit je obrisana: prošlo je 5 sati."));
            }
        }
    }

    /// The same, and brings the time the others have left up to date.
    fn tick_threads(&mut self) {
        self.drop_old_threads();
        for at in 0..self.threads.len() {
            self.show_thread_state(at);
        }
        if self.threads.iter().all(|thread| thread.count == 0) {
            self.thread_timer.stop();
        }
    }

    // ---------------------------------------------------------------
    // Wallpaper (see src/wallpaper.rs)
    // ---------------------------------------------------------------

    fn choose_wallpaper(&mut self) {
        if self.ui.get_wallpaper_busy() {
            return;
        }
        self.ui.set_wallpaper_busy(true);
        self.ui.set_wallpaper_status("".into());
        let title = tr!("Choose a wallpaper", "Выберите обои", "Виберіть шпалери", "Izaberite pozadinu");
        in_background(
            move || pick_picture(title).map(|path| wallpaper::choose(&path)),
            |state, chosen| {
                state.ui.set_wallpaper_busy(false);
                match chosen {
                    // Closed without choosing anything.
                    None => {}
                    Some(Ok(pixels)) => state.show_wallpaper(Some(pixels)),
                    Some(Err(err)) => state.ui.set_wallpaper_status(tr!("Could not set the wallpaper: {err:#}",
                        "Не удалось поставить обои: {err:#}",
                        "Не вдалося встановити шпалери: {err:#}",
                        "Pozadinu nije moguće postaviti: {err:#}").into()),
                }
            },
        );
    }

    fn remove_wallpaper(&mut self) {
        self.ui.set_wallpaper_status("".into());
        match wallpaper::remove() {
            Ok(()) => self.show_wallpaper(None),
            Err(err) => self.ui.set_wallpaper_status(tr!("Could not remove the wallpaper: {err}",
                "Не удалось убрать обои: {err}",
                "Не вдалося прибрати шпалери: {err}",
                "Pozadinu nije moguće ukloniti: {err}").into()),
        }
    }

    fn show_wallpaper(&self, pixels: Option<picture::Pixels>) {
        self.ui.set_has_wallpaper(pixels.is_some());
        self.ui.set_wallpaper(pixels.map(slint::Image::from_rgba8).unwrap_or_default());
    }

    /// The reason the message box is refusing, while an admin's timeout is
    /// on this client. Forgets a timeout that has run out.
    fn admin_timeout_refusal(&mut self) -> Option<String> {
        let refusal = self.admin_timeout.as_ref()?.refusal();
        if refusal.is_none() {
            self.admin_timeout = None;
        }
        refusal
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
            self.push_system(tr!(
                "You can only change your Peer ID once per minute. Try again in {}s.",
                    "Менять Peer ID можно раз в минуту. Попробуйте через {} с.",
                    "Змінювати Peer ID можна раз на хвилину. Спробуйте через {} с.",
                    "Peer ID možete da menjate jednom u minutu. Pokušajte ponovo za {} s.",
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
            self.ui.set_hotkey_status(tr!("'{text}' is not a valid bind.", "«{text}» — недопустимое сочетание клавиш.", "«{text}» — неприпустиме сполучення клавіш.", "„{text}” nije ispravna prečica.").into());
            return;
        }

        let status = self.binds.apply(parsed).message();
        self.ui.set_hotkey_status(status.into());
        self.save_config();
    }

    /// Handles one key press from the Settings-tab recorder. Returns whether
    /// a bind was actually captured, so the UI knows when to stop recording.
    fn record_bind(&mut self, text: &str, ctrl: bool, alt: bool, shift: bool, meta: bool) -> bool {
        match keybind::Bind::from_key_event(text, shortcuts::pressed_key(), ctrl, alt, shift, meta) {
            keybind::Capture::Incomplete => false,
            keybind::Capture::MissingModifier => {
                self.ui
                    .set_hotkey_status(tr!("Hold Ctrl, Alt, Shift or Super too - a bare key can't be a global bind.",
                        "Зажмите также Ctrl, Alt, Shift или Super: одна клавиша не может быть глобальным сочетанием.",
                        "Затисніть також Ctrl, Alt, Shift або Super: одна клавіша не може бути глобальним сполученням.",
                        "Držite i Ctrl, Alt, Shift ili Super: jedan taster ne može biti globalna prečica.").into());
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
                self.push_here(SYSTEM_COLOR, &tr!("You're sending messages too fast. Timeout: {remaining}s.",
                    "Вы пишете слишком быстро. Подождите {remaining} с.",
                    "Ви пишете надто швидко. Зачекайте {remaining} с.",
                    "Pišete prebrzo. Sačekajte {remaining} s."));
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
            self.push_here(SYSTEM_COLOR, &tr!(
                "You're sending messages too fast. Timeout: {}s.",
                    "Вы пишете слишком быстро. Подождите {} с.",
                    "Ви пишете надто швидко. Зачекайте {} с.",
                    "Pišete prebrzo. Sačekajte {} s.",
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
            match self.open_thread_index() {
                // The message it hangs on stays, or the thread reads as
                // hanging on nothing.
                Some(at) => {
                    let thread = &self.threads[at];
                    let root: Vec<_> = thread.rows.iter().filter(|row| row.mid == thread.root.as_str()).collect();
                    thread.rows.set_vec(root);
                }
                None => self.messages.set_vec(Vec::new()),
            }
            self.clear_message_input();
            self.clear_reply();
            // The notice is the reason the box below is closed, so it has to
            // survive a clear - otherwise the chat ends up empty with no
            // explanation of why nothing can be typed into it.
            if self.room.is_none() {
                self.push_alert(no_group_notice());
            }
            self.ui.invoke_chat_pin_bottom();
            self.queue_scroll();
            return;
        }

        // The message box is closed while there is no group (see `in-group`
        // in ChatTab), so this catches the other ways in: the Send button,
        // and Enter from a box that was open when the group was left.
        if self.room.is_none() {
            self.push_alert(no_group_notice());
            return;
        }

        // Under an administrator's timeout. Said here, where the user can
        // see why nothing is going out, and left in the box so it can be
        // sent once the timeout ends.
        if let Some(refusal) = self.admin_timeout_refusal() {
            self.push_alert(refusal);
            return;
        }

        // The typing limit. Refused rather than quietly cut short, and said
        // out loud only here: nothing goes out, so nobody else sees a word of
        // it. The counter beside the box has been showing this number all
        // along, and the text stays in the box to be shortened.
        let typed = raw.chars().count();
        if typed > net::MAX_MESSAGE_CHARS {
            self.push_here(SYSTEM_COLOR, &tr!(
                "Message is too long ({typed} of {} characters). Nothing was sent.",
                    "Сообщение слишком длинное ({typed} из {} символов). Оно не отправлено.",
                    "Повідомлення задовге ({typed} з {} символів). Його не надіслано.",
                    "Poruka je predugačka ({typed} od {} znakova). Nije poslata.",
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

        // The thread's time may have run out since it was last looked at.
        let in_thread = self.open_thread.is_some();
        self.drop_old_threads();
        if in_thread && self.open_thread.is_none() {
            return;
        }
        let sent = self.send_line(text, in_thread);
        // The box is emptied either way: a line refused by the flood limit
        // is not one to leave half-sent in it. The two things that keep
        // their text - no group, and an administrator's timeout - were
        // refused further up, before anything was built.
        self.clear_message_input();
        if sent {
            self.clear_reply();
            self.leave_typing_mode();
        }
    }

    /// Puts one finished line on the wire and in this client's own chat.
    ///
    /// Everything that sends a message goes through here - what the user
    /// typed, and a log entry forwarded from the Logs tab - so both are
    /// held to the same group, timeout and flood checks, and both appear
    /// to the sender exactly as they will to everyone else. Says whether
    /// the line went out.
    ///
    /// `in_thread` puts it in the thread that is open rather than in the
    /// group's chat.
    fn send_line(&mut self, text: String, in_thread: bool) -> bool {
        if self.room.is_none() {
            self.push_alert(no_group_notice());
            return false;
        }
        if let Some(refusal) = self.admin_timeout_refusal() {
            self.push_alert(refusal);
            return false;
        }
        let text = net::sanitize_line(&text, net::MAX_TEXT_CHARS);
        if text.is_empty() {
            return false;
        }
        let thread = match self.open_thread_index() {
            Some(at) if in_thread => Some(at),
            None if in_thread => return false,
            _ => None,
        };
        if let Some(at) = thread
            && !self.room.as_deref().is_some_and(|room| net::same_room(room, &self.threads[at].room))
        {
            self.push_alert(tr!("This thread is in another group.",
                "Эта ветка из другой группы.",
                "Ця гілка з іншої групи.",
                "Ova nit je iz druge grupe."));
            return false;
        }
        if !self.register_send_and_check_rate_limit() {
            return false;
        }

        let author = self.effective_nickname();
        let nick_color = color_to_u32(self.ui.get_nick_color());
        // Minted here rather than in the network task because the sender
        // sees their own line before the network does, and both copies have
        // to carry the same id for a deletion to reach them both.
        let mid = net::new_message_id();
        let author_id = self.ui.get_peer_id().to_string();
        let role = self.own_role.clone();
        // Whatever the user was reading, their own line is what they want to
        // see now.
        if in_thread == self.open_thread.is_some() {
            self.ui.invoke_chat_pin_bottom();
        }
        let text = match thread {
            None => {
                self.push_row(&author, nick_color, &role, &text, false, &author_id, &mid);
                text
            }
            Some(at) => {
                if let Some((mut row, _)) = self.make_row(&author, nick_color, &role, &text, false, &author_id, &mid) {
                    row.can_thread = false;
                    self.add_row(Some(at), row);
                }
                self.thread_grew(at, now_millis(), &author, false);
                let thread = &self.threads[at];
                let tag = threads::Tag {
                    root: thread.root.clone(),
                    started: thread.started,
                    title: thread.title.clone(),
                };
                tag.encode(&text)
            }
        };

        let _ = self.cmd_tx.send(NetCommand::SendMessage {
            profile: self.profile(),
            text,
            mid,
        });
        true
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

/// One administrative order in a few words, as the Logs tab lists it.
///
/// Shorter than the chat line for the same order, and written the same way
/// whether the order was given here or heard from somebody else: the list is
/// scanned, not read.
fn describe_action(action: &AdminAction, who: &str) -> String {
    match action {
        AdminAction::DeleteMessage { mid } => tr!("delete message {mid}", "удалить сообщение {mid}", "видалити повідомлення {mid}", "obrisati poruku {mid}"),
        AdminAction::SetNickname { nickname, .. } => tr!("rename {who} to '{nickname}'", "переименовать {who} в «{nickname}»", "перейменувати {who} на «{nickname}»", "preimenovati {who} u „{nickname}”"),
        AdminAction::SetNickColor { color, .. } => {
            tr!("recolour {who}'s nickname to #{color:06x}",
                "сменить цвет ника {who} на #{color:06x}",
                "змінити колір ніка {who} на #{color:06x}",
                "promeniti boju nadimka za {who} u #{color:06x}")
        }
        AdminAction::SetHiddenNick { nickname, .. } if nickname.is_empty() => {
            tr!("remove {who}'s hidden nickname", "убрать скрытый ник {who}", "прибрати прихований нік {who}", "ukloniti skriveni nadimak: {who}")
        }
        AdminAction::SetHiddenNick { nickname, .. } => {
            tr!("change {who}'s hidden nickname to '{nickname}'", "сменить скрытый ник {who} на «{nickname}»", "змінити прихований нік {who} на «{nickname}»", "promeniti skriveni nadimak za {who} u „{nickname}”")
        }
        AdminAction::ForceUpdate {} => tr!("update everybody", "обновить всех", "оновити всіх", "ažurirati sve"),
        AdminAction::SetRole { role, .. } if role.is_empty() => {
            tr!("take {who}'s role away", "снять роль с {who}", "зняти роль з {who}", "oduzeti ulogu: {who}")
        }
        AdminAction::SetRole { role, .. } => tr!("give {who} the role {role}", "назначить для {who} роль {role}", "призначити для {who} роль {role}", "dodeliti ulogu {role}: {who}"),
        AdminAction::Timeout { seconds, reason, .. } => tr!(
            "time {who} out ({}){}", "тайм-аут для {who} ({}){}", "тайм-аут для {who} ({}){}", "tajm-aut za {who} ({}){}",
            admin::duration_label(*seconds),
            if reason.is_empty() { String::new() } else { tr!(", reason: {reason}", ", причина: {reason}", ", причина: {reason}", ", razlog: {reason}") },
        ),
        AdminAction::ClearTimeout { .. } => tr!("lift {who}'s timeout", "снять тайм-аут с {who}", "зняти тайм-аут з {who}", "skinuti tajm-aut: {who}"),
        AdminAction::GrantAdmin { cert } => tr!(
            "make {} an administrator ({})", "назначить {} администратором ({})", "призначити {} адміністратором ({})", "postaviti {} za administratora ({})",
            cert.name,
            if cert.expires == admin::CERT_UNTIL_REVOKED {
                tr!("until revoked", "до отзыва", "до відкликання", "do opoziva").to_string()
            } else {
                admin::duration_label((cert.expires.saturating_sub(cert.issued)) / 1000)
            },
        ),
        AdminAction::RevokeAdmin { .. } => tr!("remove {who} as administrator", "снять {who} с должности администратора", "зняти {who} з посади адміністратора", "razrešiti administratora: {who}"),
    }
}

/// Wall-clock milliseconds since the Unix epoch.
///
/// What a saved timeout's deadline is written in: an `Instant` is meaningless
/// once the process it was taken in has gone.
fn now_millis() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn current_time() -> String {
    chrono::Local::now().format("%H:%M:%S").to_string()
}

/// Drains whatever `NetEvent`s piled up since the last wake-up. Always runs
/// on the UI thread (scheduled via `slint::invoke_from_event_loop`).
/// Runs `work` on a thread of its own and hands what it produced back to
/// `then` on the UI thread, where the app state lives.
///
/// Everything the updater does is a blocking network call or a write of tens
/// of megabytes, and none of it may happen on the thread that is drawing the
/// window. This is the whole of the arrangement: no channel, no polling -
/// the answer arrives as a closure that already has the state in its hands.
fn in_background<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
    then: impl FnOnce(&mut AppState, T) + Send + 'static,
) {
    std::thread::spawn(move || {
        let outcome = work();
        let _ = slint::invoke_from_event_loop(move || {
            // Cloned out of the thread-local before the state is borrowed:
            // `then` may well start the next step, which borrows it again.
            let state = APP.with(|cell| cell.borrow().clone());
            if let Some(state) = state {
                then(&mut state.borrow_mut(), outcome);
            }
        });
    });
}

/// Asks for a picture, which blocks until the dialog is answered.
fn pick_picture(title: String) -> Option<PathBuf> {
    let filter = tr!("Pictures", "Картинки", "Картинки", "Slike");
    // Upper case too: the filter is matched exactly on Linux.
    let extensions: Vec<String> =
        picture::EXTENSIONS.iter().flat_map(|ext| [ext.to_string(), ext.to_uppercase()]).collect();
    rfd::FileDialog::new().set_title(title).add_filter(filter, &extensions).pick_file()
}

/// Runs `then` on the app state, from a timer.
fn with_state(then: impl FnOnce(&mut AppState)) {
    // Cloned out before it is borrowed, as in `in_background`.
    let state = APP.with(|cell| cell.borrow().clone());
    if let Some(state) = state {
        then(&mut state.borrow_mut());
    }
}

/// Writes one line of download progress from a background thread. Dropped
/// silently if the window has gone in the meantime.
fn post_update_progress(text: String) {
    let _ = slint::invoke_from_event_loop(move || {
        let state = APP.with(|cell| cell.borrow().clone());
        if let Some(state) = state {
            state.borrow().update_progress(&text);
        }
    });
}

/// A byte count as a person reads it. Only ever used on a download, so it
/// stops at megabytes.
fn human_bytes(bytes: u64) -> String {
    if bytes >= 1024 * 1024 {
        tr!("{:.1} MB", "{:.1} МБ", "{:.1} МБ", "{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    } else {
        tr!("{} kB", "{} КБ", "{} КБ", "{} kB", bytes / 1024)
    }
}

/// The publishing side of the updater, for the machine that makes releases:
///
/// ```text
/// p2p-chat --sign-release <file> [version]     # writes <file>.sig
/// p2p-chat --verify-release <file> [version]   # the check a client makes
/// p2p-chat --check-update [--prerelease]       # what the app asks at startup
/// p2p-chat --version
/// ```
///
/// Signing needs the root key, so only the root build can do it (see
/// `make-release.sh`, which calls it). The exit code is returned when one of
/// these was asked for; `None` means this is an ordinary run and the window
/// should come up.
fn release_cli() -> Option<i32> {
    let args: Vec<String> = std::env::args().collect();

    if args.iter().any(|arg| arg == "--version") {
        println!("p2p-chat {} ({})", update::CURRENT_VERSION, update::TARGET);
        return Some(0);
    }

    // `--check-update [--prerelease]`: the check the app runs at startup,
    // from a terminal, which is the only way to see why it said what it said
    // without an administrator's Logs tab.
    if args.iter().any(|arg| arg == "--check-update") {
        let prerelease = args.iter().any(|arg| arg == "--prerelease");
        return Some(match update::check(prerelease) {
            Ok(None) => {
                println!("up to date: {} is the newest there is", update::CURRENT_VERSION);
                0
            }
            Ok(Some(found)) => {
                println!("{}", found.details());
                println!("  tag:       {}", found.tag);
                println!("  asset:     {} ({} bytes)", found.asset_name, found.asset_size);
                match &found.signature_url {
                    Some(url) => println!("  signature: {url}"),
                    None => println!("  signature: none - this release cannot be installed by the updater"),
                }
                0
            }
            Err(err) => {
                eprintln!("{err:#}");
                1
            }
        });
    }

    let at = args
        .iter()
        .position(|arg| arg == "--sign-release" || arg == "--verify-release")?;
    let signing = args[at] == "--sign-release";
    let Some(file) = args.get(at + 1) else {
        eprintln!("{}: needs a file to work on", args[at]);
        return Some(2);
    };
    // The version the signature is made out to, which is what stops one
    // being moved onto a different release. Defaults to this build's own,
    // since the binary being signed is normally the one that was just built
    // from this source tree.
    let version = args.get(at + 2).cloned().unwrap_or_else(|| update::CURRENT_VERSION.to_string());
    let path = std::path::Path::new(file);

    let outcome = if signing {
        update::sign_release_file(path, &version).map(|sig| format!("signed: {}", sig.display()))
    } else {
        update::verify_release_file(path, &version)
            .map(|()| format!("ok: {} is signed by the root as {version}", path.display()))
    };
    match outcome {
        Ok(note) => {
            println!("{note}");
            Some(0)
        }
        Err(err) => {
            eprintln!("{err:#}");
            Some(1)
        }
    }
}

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
    // Signing and checking a release: no window, just an answer and an exit
    // code (see `release_cli`).
    if let Some(code) = release_cli() {
        std::process::exit(code);
    }

    // `p2p-chat --focus` is the hook for compositor-level shortcuts (the only
    // way to get a global hotkey on Wayland): hand the request to the running
    // instance, or fall through and start the app if there isn't one.
    if std::env::args().any(|a| a == "--focus") && ipc::signal_existing_instance() {
        return Ok(());
    }

    // Pull every Settings-tab field back from disk before anything (the
    // window, the initial profile, the network identity) reads it.
    let cfg = config::Config::load();

    // Whether this copy was started by the one it replaced. The old build
    // may still be shutting down behind us, hence the leftovers.
    let just_updated = std::env::args().any(|a| a == "--updated");
    update::clear_leftovers();

    if cfg.x11_overlay_mode {
        use_x11_backend();
    }
    // Stable app id / WM_CLASS, so compositor-side window rules (e.g. KDE's
    // "Keep above other windows") have something to match on.
    let _ = slint::set_xdg_app_id("p2p-chat");

    i18n::set_language(&cfg.language);
    let ui = AppWindow::new()?;
    shortcuts::install(ui.window());

    let codes = ui.global::<HexColors>();
    codes.on_to_hex(|c| color::hex(color_to_u32(c)).to_uppercase().into());
    codes.on_is_hex(|text| color::parse_hex(&text).is_some());
    codes.on_from_hex(|text| u32_to_color(color::parse_hex(&text).unwrap_or_default()));
    ui.set_nickname(cfg.nickname.clone().into());
    ui.set_hidden_nick(cfg.hidden_nick.clone().into());
    ui.set_nick_color(u32_to_color(cfg.nick_color));
    ui.set_overlay_opacity(cfg.overlay_opacity);
    ui.set_overlay_bg(u32_to_color(cfg.overlay_bg));
    ui.set_wallpaper_visibility(cfg.wallpaper_visibility.clamp(0.0, 1.0));
    ui.set_message_text_size(cfg.message_text_size);
    ui.set_hide_timestamps(cfg.hide_timestamps);
    ui.set_always_on_top_setting(cfg.always_on_top);
    ui.set_x11_overlay_mode(cfg.x11_overlay_mode);
    ui.set_dark_theme(cfg.dark_theme);
    ui.set_peer_seed(cfg.peer_seed.clone().into());
    ui.set_hotkey_bind(cfg.hotkey_bind.clone().into());
    // The updater's corner of the Settings tab (see src/update.rs).
    ui.set_app_version(update::CURRENT_VERSION.into());
    ui.set_auto_update_check(cfg.auto_update_check);
    ui.set_auto_update_install(cfg.auto_update_install);
    ui.set_update_prerelease(cfg.update_prerelease);
    ui.set_sound_enabled(cfg.sound_enabled);
    ui.set_sound_only_me(!cfg.sound_every_ping);
    ui.set_sound_volume(cfg.sound_volume.clamp(0.0, 1.0));
    // The ceiling the counter beside the message box counts up to, so the
    // limit lives in one place (net::MAX_MESSAGE_CHARS) rather than in both
    // the Rust check and the .slint file.
    ui.set_message_char_limit(net::MAX_MESSAGE_CHARS as i32);
    // What puts the Admin panel in the chat's context menu. The root's own
    // build always has it; anyone else has it while the root's certificate
    // for them lasts (see AppState::refresh_admin_rights, which sets both
    // of these properly once the config has been read).
    ui.set_is_admin(admin::is_root());
    ui.set_is_root(admin::is_root());

    // Whatever role this client was last given, held to the roles this build
    // knows: a tag hand-written into the config is no role at all.
    let own_role = admin::canonical_role(&cfg.role);

    let initial_profile = Profile {
        nickname: ui.get_nickname().to_string(),
        nick_color: color_to_u32(ui.get_nick_color()),
        role: own_role.clone(),
        hidden_nick: net::sanitize_line(&cfg.hidden_nick, net::MAX_NICKNAME_CHARS),
    };
    // Every launch starts in no group at all: there is no room anybody lands
    // in by default, so until the user creates or joins one the chat is read
    // -only and says so.
    ui.set_room(tr!("none", "нет", "немає", "nema").into());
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

    // Taken before the network task takes the key: a timeout restored from
    // the config has to be recognisable as one on this client.
    let own_id = net::public_id_hex(&secret_key);

    let (cmd_tx, evt_rx, net_done) =
        net::start_network(notify, secret_key, None, initial_profile);

    let messages: Rc<VecModel<MessageRow>> = Rc::new(VecModel::default());
    let peers_model: Rc<VecModel<PeerRow>> = Rc::new(VecModel::default());
    let groups_model: Rc<VecModel<GroupRow>> = Rc::new(VecModel::default());
    let bookmarks_model: Rc<VecModel<GroupRow>> = Rc::new(VecModel::default());
    let mentions_model: Rc<VecModel<slint::SharedString>> = Rc::new(VecModel::default());
    let logs_model: Rc<VecModel<LogRow>> = Rc::new(VecModel::default());
    ui.set_logs(slint::ModelRc::from(logs_model.clone()));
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

    // The timeouts that were still in force when the app was last closed.
    // Kept as written; `AppState::restore_timeouts` is what drops the ones
    // that have since run out and puts the rest back in force.
    let admin_timeouts = cfg.admin_timeouts.clone();
    // Decoded, not yet trusted: `AppState::restore_admin_state` is what
    // checks the root's signature on it and drops it if it has run out.
    let admin_cert = admin::decode_cert(&cfg.admin_cert);
    let revoked_admins = cfg.revoked_admins.clone();

    let state = Rc::new(RefCell::new(AppState {
        ui: ui.clone_strong(),
        messages,
        threads: Vec::new(),
        open_thread: None,
        chat_draft: String::new(),
        thread_timer: slint::Timer::default(),
        peers_model,
        groups_model,
        bookmarks_model,
        logs_model,
        next_log_id: 0,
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
        pending_admin: None,
        admin_timeout: None,
        admin_timeouts,
        own_role,
        own_id,
        admin_cert,
        revoked_admins,
        update_check_timer: slint::Timer::default(),
        pending_update: None,
        installed_update: None,
        restart_requested: false,
        admin_expiry_timer: slint::Timer::default(),
        scroll_timer: slint::Timer::default(),
        player: sound::Player::start(),
        sound_id: cfg.sound_id.clone(),
        seen_news: cfg.seen_news.clone(),
        hidden_nicks: HashMap::new(),
        hidden_nick_timer: slint::Timer::default(),
        group_policies: cfg.group_policies.clone(),
        viewed: None,
        link_site: None,
        countdown: None,
        countdown_timer: slint::Timer::default(),
        update_forced: false,
        binds,
        focus,
    }));
    APP.with(|cell| *cell.borrow_mut() = Some(state.clone()));
    state.borrow().show_language();
    state.borrow().show_news();
    state.borrow_mut().refresh_sounds();
    in_background(wallpaper::load, |state, pixels| state.show_wallpaper(pixels));

    state.borrow_mut().push_system(tr!("Starting Internet P2P (iroh + relay)...", "Запускаем P2P-сеть (iroh + relay)...", "Запускаємо P2P-мережу (iroh + relay)...", "Pokrećemo P2P mrežu (iroh + relay)..."));
    // Says which of the two builds this is, since the difference is
    // otherwise invisible until a message is right-clicked.
    if admin::is_root() {
        state.borrow_mut().push_system(
            tr!("Root administrator build - right-click a message for the Admin panel.",
                "Сборка главного администратора. Панель администратора открывается правой кнопкой мыши по сообщению.",
                "Збірка головного адміністратора. Панель адміністратора відкривається правою кнопкою миші на повідомленні.",
                "Verzija glavnog administratora. Administratorski panel se otvara desnim klikom na poruku."),
        );
    }
    // Said before anything else can scroll it away: it is the reason the
    // message box starts closed.
    state.borrow_mut().push_alert(no_group_notice());
    state.borrow_mut().rebuild_groups_model();
    // Before anything can be typed: a timeout that was still running when
    // the app was last closed is still running now, and an appointment that
    // was still in force still is.
    state.borrow_mut().restore_timeouts();
    state.borrow_mut().restore_admin_state();
    state.borrow_mut().apply_bind();

    // Said once, by the copy the previous one started in its place.
    if just_updated {
        state
            .borrow_mut()
            .push_system(tr!("Updated: now running version {}.", "Обновлено: запущена версия {}.", "Оновлено: запущено версію {}.", "Ažurirano: pokrenuta je verzija {}.", update::CURRENT_VERSION));
    }

    // Back to where it was, if it did not choose to leave (see
    // `AppState::forced_update`).
    let mut args = std::env::args().skip_while(|arg| arg != update::REJOIN);
    if let Some(room) = args.nth(1) {
        state.borrow_mut().join_room(room);
    }

    // The check at startup, a few seconds in: the window is up by then and
    // the network is coming up, and nothing about this is urgent enough to
    // compete with either. One check per launch, since GitHub counts
    // requests nobody has signed in for.
    if cfg.auto_update_check {
        slint::Timer::single_shot(STARTUP_UPDATE_CHECK_DELAY, || {
            let state = APP.with(|cell| cell.borrow().clone());
            if let Some(state) = state {
                state.borrow_mut().start_update_check(false);
            }
        });
    }
    // ...and again every few hours, for the copies that stay open for days.
    state.borrow_mut().arm_update_checks();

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
    // --- Admin panel ---
    //
    // Two of these go out as they are clicked; the other three need a
    // nickname or a reason typed first, and open the dialog instead.
    {
        let state = state.clone();
        ui.on_admin_delete(move |mid| {
            state
                .borrow_mut()
                .send_admin_order(AdminAction::DeleteMessage { mid: mid.to_string() });
        });
    }
    {
        let state = state.clone();
        ui.on_admin_recolor(move |author_id, _author, c| {
            state.borrow_mut().send_admin_order(AdminAction::SetNickColor {
                target: author_id.to_string(),
                color: color_to_u32(c),
            });
        });
    }
    {
        let state = state.clone();
        ui.on_admin_set_role(move |author_id, _author, role| {
            state.borrow_mut().send_admin_order(AdminAction::SetRole {
                target: author_id.to_string(),
                role: role.to_string(),
            });
        });
    }
    {
        let state = state.clone();
        ui.on_admin_rename(move |author_id, author| {
            state.borrow_mut().open_admin_dialog(
                PendingAdmin::Rename { target: author_id.to_string() },
                tr!("Change {author}'s nickname", "Сменить ник {author}", "Змінити нік {author}", "Promena nadimka: {author}"),
                tr!("The new nickname is applied on their own client and \
                 announced to the group.",
                    "Новый ник применится у самого пользователя, и его увидит вся группа.",
                    "Новий нік застосується в самого користувача, і його побачить уся група.",
                    "Novi nadimak se primenjuje kod samog korisnika i vidi ga cela grupa."),
                tr!("New nickname", "Новый ник", "Новий нік", "Novi nadimak"),
                tr!("Rename", "Сменить", "Змінити", "Promeni"),
            );
        });
    }
    {
        let state = state.clone();
        ui.on_admin_hidden_nick(move |author_id, author| {
            state.borrow_mut().open_admin_dialog(
                PendingAdmin::HiddenNick { target: author_id.to_string() },
                tr!("Change {author}'s hidden nickname", "Сменить скрытый ник {author}", "Змінити прихований нік {author}", "Promena skrivenog nadimka: {author}"),
                tr!("It is what their nickname turns into while somebody points at it. Leave it empty to remove it.",
                    "На него меняется обычный ник, когда на него наводят курсор. Оставьте пустым, чтобы убрать.",
                    "На нього змінюється звичайний нік, коли на нього наводять курсор. Залиште порожнім, щоб прибрати.",
                    "U njega se pretvara običan nadimak kad se pokazivač nađe na njemu. Ostavite prazno da ga uklonite."),
                tr!("Hidden nickname", "Скрытый ник", "Прихований нік", "Skriveni nadimak"),
                tr!("Change", "Сменить", "Змінити", "Promeni"),
            );
        });
    }
    {
        let state = state.clone();
        ui.on_admin_timeout(move |author_id, author, seconds| {
            let seconds = seconds.max(0) as u64;
            let how_long = admin::duration_label(seconds);
            state.borrow_mut().open_admin_dialog(
                PendingAdmin::Timeout { target: author_id.to_string(), seconds },
                tr!("Time {author} out ({how_long})", "Тайм-аут для {author} ({how_long})", "Тайм-аут для {author} ({how_long})", "Tajm-aut za {author} ({how_long})"),
                tr!("A reason is optional. It is shown to everyone in the group, \
                 and to the person timed out.",
                    "Причину указывать необязательно. Её увидят вся группа и сам пользователь.",
                    "Причину вказувати необов'язково. Її побачать уся група та сам користувач.",
                    "Razlog nije obavezan. Videće ga cela grupa i sam korisnik."),
                tr!("Reason (optional)", "Причина (необязательно)", "Причина (необов'язково)", "Razlog (nije obavezan)"),
                tr!("Time out", "Выдать", "Видати", "Dodeli"),
            );
        });
    }
    {
        let state = state.clone();
        ui.on_admin_untimeout(move |author_id, author| {
            state.borrow_mut().open_admin_dialog(
                PendingAdmin::Untimeout { target: author_id.to_string() },
                tr!("Remove {author}'s timeout", "Снять тайм-аут с {author}", "Зняти тайм-аут з {author}", "Skidanje tajm-auta: {author}"),
                tr!("A reason is optional, and is shown to everyone in the group.",
                    "Причину указывать необязательно, её увидит вся группа.",
                    "Причину вказувати необов'язково, її побачить уся група.",
                    "Razlog nije obavezan, videće ga cela grupa."),
                tr!("Reason (optional)", "Причина (необязательно)", "Причина (необов'язково)", "Razlog (nije obavezan)"),
                tr!("Remove timeout", "Снять", "Зняти", "Skini"),
            );
        });
    }
    {
        let state = state.clone();
        ui.on_admin_grant(move |author_id, author, seconds| {
            let mut state = state.borrow_mut();
            let seconds = seconds.max(0) as u64;
            // Signed here and sent as the order's payload: the appointment
            // *is* the certificate, so everyone hears the same piece of
            // paper the new administrator will be carrying.
            let Some(cert) = admin::issue_cert(
                &author_id,
                author.as_str(),
                seconds,
                now_millis() as u64,
            ) else {
                state.push_alert(
                    tr!("Only the root administrator can appoint administrators.",
                        "Назначать администраторов может только главный администратор (root).",
                        "Призначати адміністраторів може лише головний адміністратор (root).",
                        "Samo glavni administrator (root) može da postavlja administratore."),
                );
                return;
            };
            state.send_admin_order(AdminAction::GrantAdmin { cert });
        });
    }
    {
        let state = state.clone();
        ui.on_admin_revoke(move |author_id, author| {
            state.borrow_mut().open_admin_dialog(
                PendingAdmin::Unadmin { target: author_id.to_string() },
                tr!("Remove {author} as administrator", "Снять {author} с должности администратора", "Зняти {author} з посади адміністратора", "Razrešenje administratora: {author}"),
                tr!("Their Admin panel closes at once. A reason is optional, and \
                 is shown to everyone in the group.",
                    "Панель администратора закроется у пользователя сразу. Причину указывать необязательно, её увидит вся группа.",
                    "Панель адміністратора закриється в користувача одразу. Причину вказувати необов'язково, її побачить уся група.",
                    "Korisniku se administratorski panel odmah zatvara. Razlog nije obavezan, videće ga cela grupa."),
                tr!("Reason (optional)", "Причина (необязательно)", "Причина (необов'язково)", "Razlog (nije obavezan)"),
                tr!("Remove", "Снять", "Зняти", "Razreši"),
            );
        });
    }
    {
        let state = state.clone();
        ui.on_admin_dialog_confirmed(move |text| {
            state.borrow_mut().confirm_admin_dialog(text.to_string());
        });
    }
    {
        let state = state.clone();
        ui.on_admin_dialog_cancelled(move || {
            state.borrow_mut().pending_admin = None;
        });
    }
    // --- Logs tab ---
    {
        let state = state.clone();
        ui.on_send_log(move |id| state.borrow_mut().forward_log(id));
    }
    {
        ui.on_copy_log(move |text| color::copy_to_clipboard(&text));
    }
    {
        let state = state.clone();
        ui.on_clear_logs(move || state.borrow_mut().clear_logs());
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
                state.push_alert(tr!("Join a group first - an invite code is a code for one group.",
                    "Сначала войдите в группу: код приглашения ведёт в конкретную группу.",
                    "Спершу увійдіть до групи: код запрошення веде до конкретної групи.",
                    "Prvo uđite u grupu: kod pozivnice vodi u određenu grupu."));
                return;
            };
            let ticket = net::invite_ticket_for_room(&room);
            state.ui.set_invite_ticket(ticket.clone().into());
            color::copy_to_clipboard(&ticket);
            state.push_system(tr!(
                "Invite code for '{room}' copied to clipboard. Send it to a friend.",
                    "Код приглашения в «{room}» скопирован. Отправьте его другу.",
                    "Код запрошення до «{room}» скопійовано. Надішліть його другові.",
                    "Kod pozivnice za „{room}” je kopiran. Pošaljite ga prijatelju."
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
        ui.on_hidden_nick_edited(move || state.borrow_mut().hidden_nick_edited());
    }
    // --- photos ---
    {
        let state = state.clone();
        ui.on_attach_photo(move || state.borrow_mut().attach_photo());
    }
    {
        let state = state.clone();
        ui.on_paste_photo(move || state.borrow_mut().paste_photo());
    }
    {
        let state = state.clone();
        ui.on_photo_clicked(move |line| state.borrow_mut().photo_clicked(&line));
    }
    {
        let state = state.clone();
        ui.on_viewer_send(move || state.borrow_mut().send_viewed_photo());
    }
    {
        let state = state.clone();
        ui.on_viewer_save(move || state.borrow_mut().save_viewed_photo());
    }
    {
        let state = state.clone();
        ui.on_viewer_closed(move || state.borrow_mut().close_viewer());
    }
    // --- threads ---
    //
    // A moment later rather than at once: both change the list the click came
    // from.
    ui.on_open_thread(move |root| {
        slint::Timer::single_shot(Duration::ZERO, move || with_state(|state| state.open_thread(&root)));
    });
    ui.on_close_thread(move || {
        slint::Timer::single_shot(Duration::ZERO, || with_state(|state| state.show_view(None)));
    });
    // --- wallpaper ---
    {
        let state = state.clone();
        ui.on_wallpaper_choose(move || state.borrow_mut().choose_wallpaper());
    }
    {
        let state = state.clone();
        ui.on_wallpaper_remove(move || state.borrow_mut().remove_wallpaper());
    }
    {
        let state = state.clone();
        ui.on_wallpaper_visibility_changed(move |v| {
            let state = state.borrow();
            state.ui.set_wallpaper_visibility(v);
            state.save_config();
        });
    }
    // --- registering CSAP ---
    {
        let state = state.clone();
        ui.on_link_answered(move |yes| state.borrow_mut().answer_link(yes));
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
                tr!("X11 overlay mode will be used after a restart.",
                    "Режим оверлея X11 включится после перезапуска.",
                    "Режим оверлея X11 увімкнеться після перезапуску.",
                    "X11 režim preklapanja uključiće se posle ponovnog pokretanja.")
            } else {
                tr!("Native Wayland mode will be used after a restart.",
                    "Обычный режим Wayland включится после перезапуска.",
                    "Звичайний режим Wayland увімкнеться після перезапуску.",
                    "Običan Wayland režim uključiće se posle ponovnog pokretanja.")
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
            state.push_system(tr!("Peer ID copied to clipboard.", "Peer ID скопирован.", "Peer ID скопійовано.", "Peer ID je kopiran."));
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
    // --- the updater (see src/update.rs) ---
    {
        let state = state.clone();
        ui.on_check_update(move || state.borrow_mut().start_update_check(true));
    }
    {
        let state = state.clone();
        ui.on_install_update(move || state.borrow_mut().start_update_download());
    }
    {
        let state = state.clone();
        ui.on_restart_now(move || state.borrow_mut().restart_into_update());
    }
    {
        let state = state.clone();
        ui.on_copy_release_link(move || state.borrow_mut().copy_release_link());
    }
    {
        let state = state.clone();
        ui.on_auto_update_check_toggled(move |v| {
            let mut state = state.borrow_mut();
            state.ui.set_auto_update_check(v);
            state.save_config();
            // Takes effect now, not at the next launch: the switch stops the
            // standing check as well as the one at startup.
            state.arm_update_checks();
        });
    }
    {
        let state = state.clone();
        ui.on_auto_update_install_toggled(move |v| {
            let state = state.borrow();
            state.ui.set_auto_update_install(v);
            state.save_config();
        });
    }
    {
        let state = state.clone();
        ui.on_update_prerelease_toggled(move |v| {
            // Nothing is re-checked here: the switch says what the next
            // check should offer, and the next check is a button away.
            let state = state.borrow();
            state.ui.set_update_prerelease(v);
            state.save_config();
        });
    }
    {
        let state = state.clone();
        ui.on_news_closed(move || state.borrow_mut().news_closed());
    }
    // --- language and ping sounds ---
    {
        let state = state.clone();
        ui.on_language_picked(move |code| state.borrow_mut().set_language(&code));
    }
    {
        let state = state.clone();
        ui.on_sound_enabled_toggled(move |v| {
            let state = state.borrow();
            state.ui.set_sound_enabled(v);
            state.save_config();
        });
    }
    {
        let state = state.clone();
        ui.on_sound_only_me_toggled(move |v| {
            let state = state.borrow();
            state.ui.set_sound_only_me(v);
            state.save_config();
        });
    }
    {
        let state = state.clone();
        ui.on_sound_volume_changed(move |v| {
            let state = state.borrow();
            state.ui.set_sound_volume(v);
            state.save_config();
        });
    }
    {
        let state = state.clone();
        ui.on_sound_picked(move |id| state.borrow_mut().pick_sound(id.to_string()));
    }
    {
        let state = state.clone();
        ui.on_sound_removed(move |id| state.borrow_mut().remove_sound(&id));
    }
    {
        let state = state.clone();
        ui.on_sound_test(move || state.borrow().test_sound());
    }
    {
        let state = state.clone();
        ui.on_sound_add(move || state.borrow_mut().add_sound());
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

    // And, if an update is waiting to be run, start it now: the room has
    // been left, the identity key is nobody's any more, and the focus socket
    // is free for the new copy to claim (see `ipc::start_focus_listener`).
    let relaunch = APP.with(|cell| {
        cell.borrow().as_ref().and_then(|state| {
            let state = state.borrow();
            let room = state.room.clone().filter(|_| state.update_forced);
            state.installed_update.clone().filter(|_| state.restart_requested).map(|path| (path, room))
        })
    });
    if let Some((path, room)) = relaunch {
        // Nothing is left to say it to: the window has gone, so the one
        // place a failure here can be reported is the terminal.
        if let Err(err) = update::relaunch(&path, room) {
            eprintln!("{err:#}");
        }
    }

    result
}
