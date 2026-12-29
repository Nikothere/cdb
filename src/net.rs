//! Internet P2P transport: iroh endpoint + iroh-gossip swarm, driven by a
//! single background task that owns all network state.
//!
//! The UI talks to it through [`NetCommand`]/[`NetEvent`] channels and never
//! touches iroh directly, so this module has no GUI dependency.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::str::FromStr;
use std::sync::mpsc;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use data_encoding::{BASE32_NOPAD, HEXLOWER, HEXLOWER_PERMISSIVE};
use futures_lite::StreamExt;
use iroh::discovery::pkarr::{PkarrPublisher, PkarrResolver};
use iroh::discovery::{Discovery, NodeData, UserData};
use iroh::protocol::{Router, RouterBuilder};
use iroh::{Endpoint, NodeAddr, NodeId, PublicKey, RelayMode, SecretKey};
use iroh_base::Signature;
use iroh_gossip::net::{
    Event, Gossip, GossipEvent, GossipReceiver, GossipSender, JoinOptions, GOSSIP_ALPN,
};
use iroh_gossip::proto::{HyparviewConfig, PlumtreeConfig, TopicId};
use rand::seq::SliceRandom;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::admin::{self, AdminAction, AdminCert, Policy};
use crate::ledger::{Ledger, ADMIN_ALPN};
use crate::link::{Answer, Desk, Link, LINK_ALPN};
use crate::photos::{PhotoRef, Photos, PHOTO_ALPN};
use tokio::sync::mpsc as tokio_mpsc;
use tokio::time::{Instant, MissedTickBehavior};

const TICKET_PREFIX: &str = "p2pchat:";

/// Wire protocol version.
///
/// v1 was unsigned; v2 added the ed25519 signature every message now carries
/// (see [`Envelope`]). v3 added the message id a chat line is deleted by and
/// the administrative orders of [`WireKind::Admin`]; v4 lets such an order
/// carry the certificate that appointed whoever gave it, so administrators
/// other than the root can be appointed and removed without anyone
/// rebuilding anything (see [`admin`]). A peer speaking another version is
/// ignored rather than misread, and there is deliberately no fallback to an
/// older one.
///
/// v5 carries no new fields at all. It exists to cut off the builds that
/// trust a root key which has since been published by accident: those
/// clients would otherwise keep obeying whoever holds that key. Refusing to
/// speak to them is the whole point, so this must never be made backwards
/// compatible.
///
/// v6 adds the role an author carries ([`admin::Role`]) to every message, so
/// the pill before their nickname is drawn by everyone who hears them rather
/// than only by whoever was listening when the role was given.
///
/// v7, like v5, adds nothing: the root key of v5 and v6 was published too, in
/// a binary committed by accident, and this cuts off the builds that trust
/// it. It must never be made backwards compatible either.
const PROTOCOL_VERSION: u8 = 7;

/// Ceiling for a single gossip message, which must match across the network
/// or large messages become undeliverable for whoever configured less.
///
/// iroh-gossip defaults to 4 KiB, which the signed envelope plus a
/// [`MAX_TEXT_CHARS`] message can exceed.
const MAX_GOSSIP_MESSAGE_SIZE: usize = 16 * 1024;

/// Longest message a user may type, in characters (not bytes).
///
/// The counter beside the message box counts up to this, and a longer line
/// is refused locally instead of being sent (see
/// `AppState::send_current_message`).
pub const MAX_MESSAGE_CHARS: usize = 1000;
/// Longest chat line accepted, in characters (not bytes).
///
/// Larger than [`MAX_MESSAGE_CHARS`] because a line carries more than what
/// was typed: the OOC wrapper, and on a reply the quoted message it answers
/// (see `markdown::encode_reply`). That the slack is enough is checked by
/// `markdown::tests::a_full_length_line_fits_the_wire_limit`.
pub const MAX_TEXT_CHARS: usize = 1200;
/// Longest nickname accepted, in characters.
pub const MAX_NICKNAME_CHARS: usize = 32;
/// Longest room name accepted, in characters.
pub const MAX_ROOM_CHARS: usize = 64;
/// Most peer addresses honoured from a pasted invite ticket.
const MAX_TICKET_PEERS: usize = 16;
/// Longest invite ticket accepted, before base32-decoding it.
const MAX_TICKET_CHARS: usize = 8 * 1024;

/// How far a message's claimed timestamp may be from our own clock. Outside
/// this window it is dropped, which bounds how long a captured message stays
/// replayable.
const MAX_CLOCK_SKEW: Duration = Duration::from_secs(300);
/// Shortest gap between two notices about the same kind of dropped message
/// (see [`report_rejection`]). The cause applies to every message from the
/// peer concerned, so saying it once per message would be the whole chat.
const REJECTION_NOTICE_INTERVAL: Duration = Duration::from_secs(120);

/// Presence announcement interval. Every peer re-announces itself this often,
/// which is what keeps the participant list fresh.
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(20);
/// A peer that has not been heard from for this long is dropped from the
/// participant list. Comfortably more than three heartbeats, so a couple of
/// lost announcements don't make people flicker in and out.
const PEER_TIMEOUT: Duration = Duration::from_secs(75);
/// How long to let the "leaving" message actually go out before the endpoint
/// is torn down. `GossipSender::broadcast` only queues it for the gossip
/// actor, so closing immediately would discard it.
const LEAVE_FLUSH_GRACE: Duration = Duration::from_millis(400);
/// How many times the "leaving" message is sent on the way out.
const LEAVE_ATTEMPTS: usize = 2;
/// How often the participant list is checked for timed-out peers.
const PRUNE_INTERVAL: Duration = Duration::from_secs(15);
/// Above this many peers timing out in one round, the chat gets a single
/// summary line instead of one notice each.
const MAX_INDIVIDUAL_DEPARTURE_NOTICES: usize = 3;
/// Shortest gap between two announcements sent to our direct neighbours, so a
/// burst of membership churn can't turn into an announcement storm.
const NEIGHBOR_ANNOUNCE_DEBOUNCE: Duration = Duration::from_secs(1);
/// Shortest gap between two announcements flooded to the whole room.
const BROADCAST_ANNOUNCE_DEBOUNCE: Duration = Duration::from_secs(3);
/// How long after joining a room every new neighbour triggers a fresh
/// `Hello`.
///
/// A single `Hello` at the moment the first neighbour appears only reaches
/// the part of the swarm that exists at that instant, which in a room filling
/// up all at once is almost nobody. Re-greeting as the overlay grows is what
/// makes the participant list converge in seconds.
const JOIN_SETTLE_WINDOW: Duration = Duration::from_secs(40);

/// How often we re-resolve the room's rendezvous record while connected, to
/// heal a partition that gossip alone would not notice.
///
/// This has to keep running even when everything looks fine locally: a client
/// sitting in a small partition with a full set of neighbours cannot tell the
/// difference from inside, and backing off on that basis left such a client
/// cut off (and, once presence timed out, convinced the room had emptied).
/// One lookup per client per interval is the price of bounding that.
const BOOTSTRAP_INTERVAL: Duration = Duration::from_secs(30);
/// How often we re-resolve while the overlay is thinner than we want, i.e.
/// while we still have peers to link to. Slightly keener than the steady
/// interval, because that is also when the room is most likely to be split:
/// HyParView evicts a random neighbour whenever its active view is full, so
/// clients that joined through the same bootstrap peer can end up in separate
/// components, each internally connected and each unaware of the other.
/// Every component dials the same handful of peers named in the rendezvous
/// record, which is what bridges them.
const BOOTSTRAP_THIN_INTERVAL: Duration = Duration::from_secs(20);
/// Retry schedule while we have no neighbours at all: fast at first, so a
/// second client joining an empty room does not sit out a long tick, then
/// backing off so a client left alone for hours is not polling hard.
const BOOTSTRAP_RETRY_MIN: Duration = Duration::from_secs(2);
const BOOTSTRAP_RETRY_MAX: Duration = Duration::from_secs(8);
/// How long to wait for a relay connection before telling the user that
/// something on this network is in the way.
const RELAY_WARNING_DELAY: Duration = Duration::from_secs(25);
/// How long a rendezvous lookup may take before it is abandoned and retried
/// on the next tick.
///
/// The lookup is a plain HTTPS request to a pkarr relay over whatever network
/// the user happens to be on, and a captive portal or a filtering middlebox
/// can leave such a request hanging for minutes rather than refusing it. No
/// lookup that slow is any use to the join path, and an unbounded one used to
/// stall the whole network loop (see [`spawn_room_lookup`]).
const ROOM_LOOKUP_TIMEOUT: Duration = Duration::from_secs(8);
/// How many peers publish the room's rendezvous record at any one time. The
/// slots go to the numerically lowest node ids in the room, so the set is
/// stable and the pkarr relay sees a handful of writers rather than everyone.
const PUBLISHER_SLOTS: usize = 3;

/// How many direct gossip neighbours we actively dial for.
///
/// Deliberately below the membership layer's active-view capacity (see
/// [`membership_config`]), so there is always room to accept an inbound join
/// without evicting an existing neighbour. Below this count the overlay is
/// thin enough that losing one peer can split the room, so we dial more.
const DESIRED_NEIGHBORS: usize = 5;
/// Most peers dialled in one bootstrap round, so healing a thin overlay does
/// not turn into a connection storm.
const MAX_DIAL_BATCH: usize = 8;
/// Shortest gap between two writes of a room's rendezvous record.
const RENDEZVOUS_UPDATE_DEBOUNCE: Duration = Duration::from_secs(5);
/// How long a client with no neighbours leaves a rendezvous record that names
/// other people alone before taking it over.
///
/// Long enough for the dials that record set off to land - a first connection
/// goes through discovery, a relay and usually hole punching, and the
/// membership layer gives a neighbour request 10s before it gives up - and
/// short enough that a room whose record points only at people who have since
/// closed the app becomes reachable again while somebody is still looking at
/// it. That is the state the default room was observed in: one advertised
/// node id, answering nothing.
const ISOLATED_TAKEOVER: Duration = Duration::from_secs(15);

/// Inbound per-author flood protection: burst allowance, and the sustained
/// rate it refills at.
const INBOUND_BURST: f64 = 12.0;
const INBOUND_REFILL_PER_SEC: f64 = 1.5;
/// Most authors tracked for rate limiting / replay suppression at once.
const MAX_TRACKED_AUTHORS: usize = 512;
/// Number of recent message digests remembered to suppress replays.
const SEEN_CACHE_CAPACITY: usize = 8192;

/// How long to wait before asking an author to re-send a message we never
/// got. gossip delivers out of order, so most apparent gaps fill themselves.
const REPAIR_REQUEST_DELAY: Duration = Duration::from_secs(2);
/// After this long a gap is written off and the chat says so, rather than
/// quietly missing a line forever.
const REPAIR_GIVE_UP: Duration = Duration::from_secs(30);
/// How often outstanding gaps are chased.
const REPAIR_INTERVAL: Duration = Duration::from_secs(2);
/// Most repair requests sent in one round, so a peer that fell behind badly
/// does not answer with a flood.
const MAX_REPAIR_REQUESTS_PER_ROUND: usize = 4;
/// How long before the same gap is asked for again.
const REPAIR_RETRY_INTERVAL: Duration = Duration::from_secs(8);
/// Most outstanding gaps tracked per author.
const MAX_TRACKED_GAPS: usize = 64;
/// How many of our own sent messages are kept available for re-sending.
const SENT_HISTORY_LEN: usize = 64;

/// Called from the background network task whenever a new `NetEvent` is
/// pushed, so the UI thread knows to wake up and drain the channel. Kept
/// generic (rather than tying `net` to a specific GUI toolkit) so this module
/// has no UI dependency at all.
pub type Notify = Arc<dyn Fn() + Send + Sync>;

/// Visual identity broadcast alongside chat traffic.
#[derive(Debug, Clone)]
pub struct Profile {
    pub nickname: String,
    pub nick_color: u32,
    /// The tag of the role an administrator put on this client, or empty
    /// for none (see [`admin::ROLES`]).
    ///
    /// Carried the same way the nickname and its colour are: the order that
    /// sets it is applied on the client it names, and that client announces
    /// the result. Which means, exactly as with a nickname, that a patched
    /// build can claim a role it was never given - a pill is a label, and
    /// nothing in this protocol is decided by one.
    pub role: String,
    /// What the nickname turns into while somebody points at it, or empty for
    /// nothing. Sent apart from the nickname (see [`WireKind::HiddenNick`]).
    pub hidden_nick: String,
}

#[derive(Debug, Clone)]
pub struct PeerVisual {
    pub nick_color: u32,
    /// The author's role tag, already held to [`admin::ROLES`], so the UI
    /// can look the pill's colour up without checking it again.
    pub role: String,
}

impl Default for PeerVisual {
    fn default() -> Self {
        Self { nick_color: 0x64B4FF, role: String::new() }
    }
}

/// One row of the participant list, as the network task sees it.
#[derive(Debug, Clone)]
pub struct PeerSnapshot {
    pub node_id: String,
    pub nickname: Option<String>,
}

/// Commands sent from the UI thread to the background P2P network task.
#[derive(Debug)]
pub enum NetCommand {
    /// Rebind the endpoint under a different key. `secret_key_hex` is the
    /// resolved key; the UI owns persisting it.
    RestartIdentity {
        secret_key_hex: String,
        room: String,
        profile: Profile,
    },
    SwitchRoom {
        room: String,
        profile: Profile,
    },
    /// Leave the current room without joining another one, which leaves the
    /// client in no room at all - the state it starts in.
    LeaveRoom {
        profile: Profile,
    },
    ConnectTarget {
        target: String,
        profile: Profile,
    },
    SendMessage {
        profile: Profile,
        text: String,
        /// The id this message will be known by, minted by the UI because it
        /// shows the line to its own author before the network sees it (see
        /// [`new_message_id`]).
        mid: String,
    },
    /// Give an administrative order: sign it with the admin authority's key,
    /// broadcast it to the group, and carry it out here too.
    ///
    /// Refused outright by a build that holds no key, which is every build
    /// but the one described in [`admin`].
    AdminOrder {
        profile: Profile,
        action: AdminAction,
    },
    /// Put back the timeouts that were still in force when the app was last
    /// closed: hex node id, and how many seconds are left (`None` for one
    /// that runs until an admin lifts it).
    ///
    /// Sent once at startup, from what the config remembers (see
    /// `Config::admin_timeouts`), so that quitting and reopening the app is
    /// not a way around a timeout - neither for the person under it nor for
    /// the clients that enforce it on everyone else.
    RestoreTimeouts { mutes: Vec<(String, Option<u64>)> },
    /// Put back what the config remembers about administrators: this
    /// client's own certificate, if it was appointed one, and the keys it
    /// has heard revoked. Sent once at startup.
    RestoreAdminState {
        /// The certificate as the config holds it (see
        /// `admin::encode_cert`), re-checked here before it counts for
        /// anything.
        cert: Option<String>,
        revoked: Vec<String>,
    },
    Announce {
        profile: Profile,
    },
    /// Keep a photo this client is about to send a line about, so that the
    /// others find it here.
    OfferPhoto { bytes: Vec<u8> },
    /// Try again for a photo nobody had the last time.
    FetchPhoto { photo: PhotoRef },
    /// Allow or forbid photos in the current group. Root only.
    /// Given by CSAP, which is built from this file; the app has no switch.
    #[cfg_attr(not(test), allow(dead_code))]
    AllowPhotos { allowed: bool },
    /// Put back what the root was last heard to allow, as the config kept it:
    /// the group's topic and the policy, both encoded. Checked again here.
    RestorePolicies { policies: Vec<(String, String)> },
    /// The user said this administration site is theirs (see [`crate::link`]).
    AcceptLink { site: PublicKey },
    /// They said it is not, or were not asked for want of an administrator.
    RefuseLink { not_admin: bool },
    /// Leave the room politely and stop the network task.
    Shutdown,
}

/// Events sent from the background P2P network task to the UI thread.
#[derive(Debug)]
pub enum NetEvent {
    IdentityReady {
        node_id: String,
        /// Empty while the client is in no room, which is how it starts.
        invite_ticket: String,
        /// Empty while the client is in no room.
        room: String,
    },
    StatusChanged {
        online: bool,
        status_text: String,
    },
    /// The whole participant list, so the UI rebuilds its model once per
    /// change instead of once per peer event.
    PeersUpdated {
        peers: Vec<PeerSnapshot>,
    },
    MessageReceived {
        author: String,
        /// The author's node id, hex-encoded: who an admin order about this
        /// line names, which the display label alone cannot say (two people
        /// may share a nickname).
        author_id: String,
        /// The id this line is known by, for [`AdminAction::DeleteMessage`].
        mid: String,
        text: String,
        visual: PeerVisual,
    },
    RoomSwitched {
        room: String,
        invite_ticket: String,
    },
    /// The room was left and no other one joined: the client is now in no
    /// room, can neither send nor receive, and says so (see the UI's
    /// "not in a group" notice).
    RoomLeft,
    /// An administrative order checked against the admin authority's key and
    /// already carried out as far as the network is concerned (a timed-out
    /// peer is muted here, so a modified client cannot talk past it). What
    /// is left is the UI's half: the row to drop, the nickname to take, the
    /// line to write in the chat.
    /// This client's own administrative rights have changed: it was
    /// appointed, its appointment was taken away, or its certificate ran
    /// out. The root's own rights never change and never produce this.
    AdminRightsChanged {
        is_admin: bool,
        /// The certificate now in force, for the config to keep.
        cert: Option<AdminCert>,
    },
    AdminApplied {
        action: AdminAction,
        /// Whether the order names this client.
        targets_me: bool,
        /// How the target reads in the chat, e.g. "Niko (abcd...wxyz)".
        /// Empty when the order is about a message rather than a person.
        target_label: String,
    },
    SystemMessage(String),
    /// Somebody's hidden nickname, empty for none.
    HiddenNick { author_id: String, nickname: String },
    /// Whether photos are allowed in the group the client is in now.
    PhotosAllowed(bool),
    /// The root has said something new about a group, for the config to keep.
    PolicyHeard { topic: String, policy: String },
    /// A photo a line named has arrived, or nobody had it.
    PhotoFetched { hash: crate::photos::Hash, bytes: Option<Arc<Vec<u8>>> },
    /// An administration site asks whether it belongs to this user, and whether
    /// the root has appointed it. `None` when it stopped asking.
    LinkRequested(Option<(PublicKey, bool)>),
}

// ---------------------------------------------------------------------------
// Key derivation and identity
// ---------------------------------------------------------------------------

/// Domain-separated SHA-256, length-prefixing both inputs so no two
/// (domain, input) pairs can produce the same byte stream.
///
/// Replaces a hand-rolled mixing function that had no analysed collision or
/// preimage resistance yet was used to derive private keys.
fn kdf(domain: &str, input: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update((domain.len() as u64).to_le_bytes());
    hasher.update(domain.as_bytes());
    hasher.update((input.len() as u64).to_le_bytes());
    hasher.update(input);
    hasher.finalize().into()
}

/// A fresh identity from the operating system's CSPRNG.
///
/// The previous build derived its "random" key from the clock, the pid and a
/// thread id, which is both guessable and different on every launch.
pub fn random_secret_key() -> SecretKey {
    SecretKey::generate(rand::rngs::OsRng)
}

/// This node's public id, hex-encoded: the same string a peer sees as the
/// author of our messages, worked out before the network task takes the key.
pub fn public_id_hex(key: &SecretKey) -> String {
    key.public().to_string()
}

pub fn secret_key_to_hex(key: &SecretKey) -> String {
    HEXLOWER.encode(&key.to_bytes())
}

pub fn secret_key_from_hex(hex: &str) -> Option<SecretKey> {
    let trimmed = hex.trim();
    if trimmed.len() != 64 {
        return None;
    }
    let bytes = HEXLOWER_PERMISSIVE.decode(trimmed.as_bytes()).ok()?;
    let arr = <[u8; 32]>::try_from(bytes.as_slice()).ok()?;
    Some(SecretKey::from_bytes(&arr))
}

/// Derives a key from a user-typed seed:
/// - 64-char hex -> that exact 32-byte key
/// - anything else -> a key derived from the seed text
pub fn secret_key_from_seed(seed: &str) -> SecretKey {
    let trimmed = seed.trim();
    if let Some(key) = secret_key_from_hex(trimmed) {
        return key;
    }
    SecretKey::from_bytes(&kdf("p2p-chat/identity/v2", trimmed.as_bytes()))
}

/// Picks the key to run as, given the Settings-tab seed and the key persisted
/// in the config file.
///
/// Returns the key plus, when it had to be generated, its hex form for the
/// caller to persist - otherwise the user's identity would change on every
/// launch and nobody's contact list would keep working.
pub fn resolve_identity(seed: &str, stored_hex: &str) -> (SecretKey, Option<String>) {
    if !seed.trim().is_empty() {
        return (secret_key_from_seed(seed), None);
    }
    if let Some(key) = secret_key_from_hex(stored_hex) {
        return (key, None);
    }
    let key = random_secret_key();
    let hex = secret_key_to_hex(&key);
    (key, Some(hex))
}

// ---------------------------------------------------------------------------
// Rooms
// ---------------------------------------------------------------------------

/// The room name as shown to the user: trimmed and length-capped.
///
/// An empty result means "no room at all", which is a state the client is
/// genuinely in - on first launch, and whenever the user leaves a group.
/// There is no fallback room to land in: see [`network_loop`].
pub fn normalize_room(room: &str) -> String {
    sanitize_line(room.trim(), MAX_ROOM_CHARS)
}

/// A room name as a room, or `None` when there is no room in it.
///
/// Everything that takes a room goes through here, so "no room" has exactly
/// one spelling internally however it arrived - an empty string, whitespace,
/// or a `None` from a caller that never had one.
pub fn room_or_none(room: Option<&str>) -> Option<String> {
    let room = normalize_room(room.unwrap_or_default());
    (!room.is_empty()).then_some(room)
}

/// The name a room is *matched* by. Folded to lower case so "dev",
/// "Dev" and " Dev " are one room instead of three silently separate
/// ones that look identical in the UI.
fn room_key(room: &str) -> String {
    normalize_room(room).to_lowercase()
}

/// Whether two names are the same room, however they are spelled.
pub fn same_room(a: &str, b: &str) -> bool {
    room_key(a) == room_key(b)
}

pub fn topic_id_from_room(room: &str) -> TopicId {
    TopicId::from_bytes(kdf("p2p-chat/topic/v2", room_key(room).as_bytes()))
}

/// The room's rendezvous keypair: derivable from the room name alone, so
/// every client can both sign and find the room's discovery record.
///
/// Nobody ever *runs* a node under this key - it is only an address in
/// `n0`'s pkarr store where clients leave their real node ids for newcomers
/// to dial. The previous build ran a whole second endpoint under it on every
/// client, which gave 30 machines one shared node id and broke gossip
/// membership, QUIC path validation and the discovery record all at once.
pub(crate) fn room_rendezvous_key(room: &str) -> SecretKey {
    SecretKey::from_bytes(&kdf("p2p-chat/rendezvous/v2", room_key(room).as_bytes()))
}

pub fn rendezvous_node_id(room: &str) -> NodeId {
    room_rendezvous_key(room).public()
}

// ---------------------------------------------------------------------------
// Invite tickets
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize, Deserialize)]
struct Ticket {
    #[serde(default = "ticket_version")]
    v: u8,
    topic: TopicId,
    room: String,
    /// Optional direct bootstrap addresses. Normally empty: the room's
    /// rendezvous record is enough, and addresses go stale.
    #[serde(default)]
    peers: Vec<NodeAddr>,
}

fn ticket_version() -> u8 {
    PROTOCOL_VERSION
}

impl Ticket {
    fn encode(&self) -> Result<String> {
        let json = serde_json::to_vec(self)?;
        Ok(format!("{TICKET_PREFIX}{}", BASE32_NOPAD.encode(&json)))
    }

    fn decode(input: &str) -> Result<Self> {
        let trimmed = input.trim();
        if trimmed.len() > MAX_TICKET_CHARS {
            bail_tr!("Invite ticket is implausibly long", "слишком длинный код приглашения", "задовгий код запрошення", "Kod pozivnice je predugačak");
        }
        let raw = trimmed.strip_prefix(TICKET_PREFIX).unwrap_or(trimmed);
        let bytes = BASE32_NOPAD
            .decode(raw.to_ascii_uppercase().as_bytes())
            .context(tr!("Invalid invite ticket encoding", "код приглашения повреждён", "код запрошення пошкоджено", "Neispravan kod pozivnice"))?;
        let mut ticket: Self =
            serde_json::from_slice(&bytes).context(tr!("Invalid invite ticket payload", "неверное содержимое кода приглашения", "неправильний вміст коду запрошення", "Neispravan sadržaj pozivnice"))?;
        ticket.room = normalize_room(&ticket.room);
        // A ticket is attacker-supplied: cap what it can make us dial.
        ticket.peers.truncate(MAX_TICKET_PEERS);
        if ticket.topic != topic_id_from_room(&ticket.room) {
            bail_tr!("Invite ticket's topic does not match its room",
                "код приглашения не соответствует своей группе",
                "код запрошення не відповідає своїй групі",
                "Pozivnica ne odgovara svojoj grupi");
        }
        Ok(ticket)
    }
}

/// The room's invite code.
///
/// Deterministic on purpose: everything in it derives from the room name, so
/// one room always yields one code and a code already shared keeps working
/// across restarts.
pub fn invite_ticket_for_room(room: &str) -> String {
    let room = normalize_room(room);
    let ticket = Ticket {
        v: PROTOCOL_VERSION,
        topic: topic_id_from_room(&room),
        room,
        peers: Vec::new(),
    };
    ticket.encode().unwrap_or_default()
}

// ---------------------------------------------------------------------------
// Wire format
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
enum WireKind {
    /// "I am here" - presence, sent on a timer and on profile edits.
    Announce,
    /// "I am here, who else is?" - sent once on joining a room.
    ///
    /// Carries presence exactly like [`WireKind::Announce`], and in addition
    /// asks everyone who receives it to announce themselves back. Without it
    /// a newcomer only learns about a peer when that peer's next heartbeat
    /// comes round, which in a thirty-person room meant the participant list
    /// took minutes to fill in.
    Hello,
    /// Something somebody said, and the id it is known by.
    ///
    /// The id is what an admin's "Delete message" names (see
    /// [`AdminAction::DeleteMessage`]): the author mints it, it is covered by
    /// their signature, and it travels with the line so that every client -
    /// including the ones that only ever received it - can find that one row
    /// again. (Author, session, seq) would have identified a message too, but
    /// only while its author's session lasts, and a deletion has to outlive a
    /// reconnect.
    Chat { text: String, mid: String },
    /// "I missed one of your messages, please send it again."
    ///
    /// gossip is best-effort: plumtree pushes eagerly along a spanning tree
    /// and repairs with IHave/Graft, but a message can still be lost while
    /// the tree is reshaping - which in a chat means a line nobody ever
    /// sees. Sequence numbers make that detectable, and this asks the author
    /// for the exact message that is missing.
    ///
    /// Deliberately a targeted request rather than the author re-sending
    /// everything: re-broadcasting a message that peers already hold makes
    /// them prune us from their broadcast tree, so repairs have to be rare.
    Resend {
        /// Hex node id of the author being asked.
        author: String,
        /// The author run the sequence number belongs to.
        session: u64,
        seq: u64,
    },
    /// Sent on a clean exit so everyone can drop the peer immediately rather
    /// than waiting out [`PEER_TIMEOUT`].
    Leave,
    /// An administrative order, carried by an ordinary participant.
    ///
    /// The signatures here answer a different question from the envelope's.
    /// The envelope says who put this message on the wire; `sig` - and,
    /// where there is one, `cert` - say who stands behind the order inside
    /// it (see [`admin::verify_order`]). Only the latter decides whether the
    /// order is obeyed, so it does not matter who forwards it.
    Admin {
        action: AdminAction,
        /// The certificate appointing whoever signed the order, or `None`
        /// when the root signed it itself. The root's authority is the one
        /// thing in this protocol with no expiry date.
        #[serde(default)]
        cert: Option<AdminCert>,
        /// Base32 ed25519 signature over the order, by the root key or by
        /// the node key `cert` names.
        sig: String,
    },
    /// What the author's nickname turns into while somebody points at it.
    ///
    /// A message of its own rather than a field beside the nickname: the
    /// signature covers every field, so an older build given one it does not
    /// know could not check any message at all. This it merely skips.
    HiddenNick { nickname: String },
    /// What the root allows here (see [`admin::Policy`]). Passed on by anybody:
    /// what counts is the root's signature inside.
    Policy { policy: Policy },
}

/// A signed gossip payload.
///
/// `from` used to be taken on trust, which let any participant post under
/// anyone else's node id and nickname. iroh-gossip cannot help here: its
/// `delivered_from` names the neighbour that forwarded a message, not its
/// author. So the author signs, and [`verify`] rejects anything whose
/// signature does not match the `from` it claims.
#[derive(Debug, Serialize, Deserialize)]
struct Envelope {
    v: u8,
    /// Author's node id, hex-encoded.
    from: String,
    /// Author's clock in milliseconds since the Unix epoch, used only to
    /// bound replay.
    ts: u64,
    /// Identifies this run of the author's client. Sequence numbers restart
    /// from zero whenever someone relaunches the app or changes room, so they
    /// are only comparable within one session.
    #[serde(default)]
    session: u64,
    /// Position in the author's stream of chat messages, counted per
    /// session. On a chat message this is its own number; on a presence
    /// message it is the highest the author has sent, which is how a
    /// receiver notices it is missing the *last* thing somebody said - a gap
    /// with no later message to reveal it.
    #[serde(default)]
    seq: u64,
    nickname: String,
    #[serde(default = "default_nick_color")]
    nick_color: u32,
    /// The author's role tag, as they claim it (see [`Profile::role`]).
    #[serde(default)]
    role: String,
    kind: WireKind,
    /// Base32 ed25519 signature over [`signing_input`].
    sig: String,
}

fn default_nick_color() -> u32 {
    PeerVisual::default().nick_color
}

fn push_field(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
    out.extend_from_slice(bytes);
}
/// Everything the signature covers, laid out unambiguously.
struct Signed<'a> {
    topic: &'a TopicId,
    v: u8,
    from: &'a str,
    ts: u64,
    session: u64,
    seq: u64,
    nickname: &'a str,
    nick_color: u32,
    role: &'a str,
    kind: &'a WireKind,
}

/// The exact bytes covered by a message's signature.
///
/// Built by hand rather than from the serialized JSON, so verification never
/// depends on re-serializing to byte-identical output. The topic is mixed in
/// so a message captured in one room cannot be replayed into another.
fn signing_input(m: &Signed<'_>) -> Vec<u8> {
    let mut out = Vec::with_capacity(160);
    out.extend_from_slice(b"p2p-chat/msg/v4");
    push_field(&mut out, m.topic.as_bytes());
    out.push(m.v);
    push_field(&mut out, m.from.as_bytes());
    out.extend_from_slice(&m.ts.to_le_bytes());
    out.extend_from_slice(&m.session.to_le_bytes());
    out.extend_from_slice(&m.seq.to_le_bytes());
    push_field(&mut out, m.nickname.as_bytes());
    out.extend_from_slice(&m.nick_color.to_le_bytes());
    push_field(&mut out, m.role.as_bytes());
    match m.kind {
        WireKind::Announce => out.push(0),
        WireKind::Chat { text, mid } => {
            out.push(1);
            push_field(&mut out, text.as_bytes());
            push_field(&mut out, mid.as_bytes());
        }
        WireKind::Leave => out.push(2),
        WireKind::Hello => out.push(3),
        WireKind::Resend {
            author,
            session,
            seq,
        } => {
            out.push(4);
            push_field(&mut out, author.as_bytes());
            out.extend_from_slice(&session.to_le_bytes());
            out.extend_from_slice(&seq.to_le_bytes());
        }
        WireKind::Admin { action, cert, sig } => {
            out.push(5);
            push_field(&mut out, &admin::action_bytes(action));
            // The certificate is covered too, so a carrier cannot swap in a
            // different one on the way past.
            match cert {
                None => out.push(0),
                Some(cert) => {
                    out.push(1);
                    push_field(&mut out, cert.key.as_bytes());
                    push_field(&mut out, cert.name.as_bytes());
                    out.extend_from_slice(&cert.issued.to_le_bytes());
                    out.extend_from_slice(&cert.expires.to_le_bytes());
                    push_field(&mut out, cert.sig.as_bytes());
                }
            }
            push_field(&mut out, sig.as_bytes());
        }
        WireKind::HiddenNick { nickname } => {
            out.push(6);
            push_field(&mut out, nickname.as_bytes());
        }
        WireKind::Policy { policy } => {
            out.push(7);
            out.push(policy.photos as u8);
            out.extend_from_slice(&policy.issued.to_le_bytes());
            push_field(&mut out, policy.sig.as_bytes());
        }
    }
    out
}
/// Opt-in diagnostics for the join path, enabled with `P2P_CHAT_DEBUG=1`.
///
/// The rendezvous lookup and the overlay's shape are only observable against
/// a real network, so they have to stay inspectable in a shipped build.
pub fn trace(message: impl FnOnce() -> String) {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if *ON.get_or_init(|| std::env::var_os("P2P_CHAT_DEBUG").is_some()) {
        eprintln!("[p2p-chat] {}", message());
    }
}


pub(crate) fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Collapses control characters to spaces and caps the length.
///
/// Applied to every nickname and message body before it reaches the UI: a
/// peer must not be able to smuggle newlines or terminal control codes into
/// someone else's chat log, nor push a megabyte of text at the renderer.
pub fn sanitize_line(text: &str, max_chars: usize) -> String {
    let cleaned: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(max_chars)
        .collect();
    cleaned.trim().to_string()
}

/// A fresh id for one chat message: 8 bytes of OS entropy, hex-encoded.
///
/// Random rather than counted, because the id has to be unique across every
/// client in the room without anyone coordinating, and it has to stay valid
/// after its author reconnects under a new session (see [`WireKind::Chat`]).
/// 64 bits is far more than a room's worth of messages needs.
pub fn new_message_id() -> String {
    HEXLOWER.encode(&rand::random::<[u8; 8]>())
}

fn encode_message(
    topic: &TopicId,
    secret_key: &SecretKey,
    profile: &Profile,
    session: u64,
    seq: u64,
    kind: WireKind,
) -> Result<Vec<u8>> {
    encode_message_at(topic, secret_key, profile, session, seq, kind, now_millis())
}

/// [`encode_message`] with the timestamp given rather than taken.
///
/// An administrative order needs this: its own signature covers the moment it
/// was given, and that has to be the very moment the envelope declares, or
/// the two disagree and every receiver throws the order away (see
/// [`admin::verify_order`]).
fn encode_message_at(
    topic: &TopicId,
    secret_key: &SecretKey,
    profile: &Profile,
    session: u64,
    seq: u64,
    kind: WireKind,
    ts: u64,
) -> Result<Vec<u8>> {
    let from = secret_key.public().to_string();
    let nickname = sanitize_line(&profile.nickname, MAX_NICKNAME_CHARS);
    // A role this build does not know is not sent at all, so what goes out
    // is always a tag every other client can draw.
    let role = admin::canonical_role(&profile.role);
    let sig = secret_key.sign(&signing_input(&Signed {
        topic,
        v: PROTOCOL_VERSION,
        from: &from,
        ts,
        session,
        seq,
        nickname: &nickname,
        nick_color: profile.nick_color,
        role: &role,
        kind: &kind,
    }));
    let envelope = Envelope {
        v: PROTOCOL_VERSION,
        from,
        ts,
        session,
        seq,
        nickname,
        nick_color: profile.nick_color,
        role,
        kind,
        sig: BASE32_NOPAD.encode(&sig.to_bytes()),
    };
    let bytes = serde_json::to_vec(&envelope)?;
    if bytes.len() > MAX_GOSSIP_MESSAGE_SIZE {
        bail_tr!("Message is too large to send", "сообщение слишком большое", "повідомлення завелике", "Poruka je prevelika za slanje");
    }
    Ok(bytes)
}

/// Why a message was thrown away.
///
/// Two of these are worth telling the user about, because from the inside
/// they are indistinguishable from "the app is broken": the client connects,
/// the status line says it is online with direct peers, and yet the room
/// looks empty and nothing anyone types arrives.
#[derive(Debug, PartialEq, Eq)]
enum Reject {
    /// Unparseable, unsigned, forged or over a size limit. Ordinary
    /// background noise on an open network, never reported.
    Invalid,
    /// The author speaks a different wire protocol - i.e. runs a different
    /// build of the app. Carries their version.
    Version(u8),
    /// Properly signed, but timestamped far from our clock, so it falls
    /// outside the replay window. One of the two clocks is wrong, and while
    /// it is, messages are dropped in both directions. Carries the offset in
    /// milliseconds.
    Skew(u64),
}

/// A message whose signature checked out.
struct Verified {
    author: PublicKey,
    nickname: String,
    nick_color: u32,
    /// Already held to [`admin::ROLES`]: a tag this build does not know
    /// arrives here as no role at all.
    role: String,
    /// When the author says they sent it, by their own clock.
    ts: u64,
    session: u64,
    seq: u64,
    kind: WireKind,
}

/// Parses and authenticates one gossip payload.
///
/// Every rejection path here is reachable from the network, so none of them
/// may panic or allocate without bound.
///
/// Refusals say why, so the two a user can actually act on - a clock that is
/// wrong, and a peer running another build - do not pass unnoticed (see
/// [`report_rejection`]).
fn verify_message(topic: &TopicId, raw: &[u8]) -> Result<Verified, Reject> {
    let verified = verify_signed(topic, raw)?;
    // Checked after the signature, so a reported skew is one a real
    // participant claimed rather than anything a stranger can inject.
    let skew = now_millis().abs_diff(verified.ts);
    if skew > MAX_CLOCK_SKEW.as_millis() as u64 {
        return Err(Reject::Skew(skew));
    }
    Ok(verified)
}

/// [`verify_message`] without the replay window: whether this was signed as
/// it stands, however long ago.
///
/// Only for reading history back (see [`crate::ledger`]). Anything arriving
/// from the room goes through [`verify_message`].
fn verify_signed(topic: &TopicId, raw: &[u8]) -> Result<Verified, Reject> {
    if raw.len() > MAX_GOSSIP_MESSAGE_SIZE {
        return Err(Reject::Invalid);
    }
    let envelope: Envelope = serde_json::from_slice(raw).map_err(|_| Reject::Invalid)?;
    if envelope.v != PROTOCOL_VERSION {
        return Err(Reject::Version(envelope.v));
    }
    // Size checks before any crypto: cheap, and they bound the work a peer
    // can make us do.
    if envelope.nickname.chars().count() > MAX_NICKNAME_CHARS
        || envelope.role.chars().count() > admin::MAX_ROLE_CHARS
    {
        return Err(Reject::Invalid);
    }
    match &envelope.kind {
        WireKind::Chat { text, mid } => {
            if text.chars().count() > MAX_TEXT_CHARS || mid.len() > admin::MAX_MESSAGE_ID_CHARS {
                return Err(Reject::Invalid);
            }
        }
        // A hex node id, nothing longer.
        WireKind::Resend { author, .. } if author.len() != 64 => return Err(Reject::Invalid),
        WireKind::HiddenNick { nickname } if nickname.chars().count() > MAX_NICKNAME_CHARS => {
            return Err(Reject::Invalid)
        }
        WireKind::Policy { policy } if policy.sig.len() > 128 => return Err(Reject::Invalid),
        WireKind::Admin { action, cert, .. }
            if !admin_action_is_sane(action)
                || cert.as_ref().is_some_and(|cert| !cert.is_sane()) =>
        {
            return Err(Reject::Invalid)
        }
        _ => {}
    }

    let author = PublicKey::from_str(&envelope.from).map_err(|_| Reject::Invalid)?;
    let sig_bytes = BASE32_NOPAD
        .decode(envelope.sig.as_bytes())
        .map_err(|_| Reject::Invalid)?;
    let sig_bytes = <[u8; 64]>::try_from(sig_bytes.as_slice()).map_err(|_| Reject::Invalid)?;
    let signature = Signature::from_bytes(&sig_bytes);

    author
        .verify(
            &signing_input(&Signed {
                topic,
                v: envelope.v,
                from: &envelope.from,
                ts: envelope.ts,
                session: envelope.session,
                seq: envelope.seq,
                nickname: &envelope.nickname,
                nick_color: envelope.nick_color,
                role: &envelope.role,
                kind: &envelope.kind,
            }),
            &signature,
        )
        .map_err(|_| Reject::Invalid)?;

    // Only now, on a message that is signed by its sender, is the order
    // inside it worth any crypto of its own. The
    // envelope's timestamp is what the admin signature covers, which is what
    // ties an order to one moment and one group.
    if let WireKind::Admin { action, cert, sig } = &envelope.kind {
        if !admin::verify_order(topic, envelope.ts, action, cert.as_ref(), sig) {
            return Err(Reject::Invalid);
        }
    }

    let kind = match envelope.kind {
        WireKind::Chat { text, mid } => WireKind::Chat {
            text: sanitize_line(&text, MAX_TEXT_CHARS),
            mid,
        },
        WireKind::Admin { action, cert, sig } => WireKind::Admin {
            action: sanitize_admin_action(action),
            cert,
            sig,
        },
        WireKind::HiddenNick { nickname } => {
            WireKind::HiddenNick { nickname: sanitize_line(&nickname, MAX_NICKNAME_CHARS) }
        }
        other => other,
    };
    Ok(Verified {
        author,
        nickname: sanitize_line(&envelope.nickname, MAX_NICKNAME_CHARS),
        nick_color: envelope.nick_color,
        // The signature covers the tag as it was claimed; what this build
        // does not recognise is simply not drawn.
        role: admin::canonical_role(&envelope.role),
        ts: envelope.ts,
        session: envelope.session,
        seq: envelope.seq,
        kind,
    })
}

// ---------------------------------------------------------------------------
// Abuse limits
// ---------------------------------------------------------------------------

/// Whether an order is within every length this protocol allows, checked
/// before any signature work so a stranger cannot make us hash a megabyte.
///
/// A target is a hex node id and nothing else; the rest are the same limits
/// the chat itself is held to.
fn admin_action_is_sane(action: &AdminAction) -> bool {
    if let Some(target) = action.target() {
        if target.len() != 64 || PublicKey::from_str(target).is_err() {
            return false;
        }
    }
    match action {
        AdminAction::DeleteMessage { mid } => mid.len() <= admin::MAX_MESSAGE_ID_CHARS,
        AdminAction::SetNickname { nickname, .. } | AdminAction::SetHiddenNick { nickname, .. } => {
            nickname.chars().count() <= MAX_NICKNAME_CHARS
        }
        AdminAction::SetNickColor { .. } | AdminAction::ForceUpdate {} => true,
        // An order may only name a role this build has, so an invented tag
        // is thrown away with the message rather than quietly ignored.
        AdminAction::SetRole { role, .. } => admin::is_role_tag(role),
        AdminAction::Timeout { reason, .. }
        | AdminAction::ClearTimeout { reason, .. }
        | AdminAction::RevokeAdmin { reason, .. } => {
            reason.chars().count() <= admin::MAX_REASON_CHARS
        }
        AdminAction::GrantAdmin { cert } => cert.is_sane(),
    }
}

/// Puts an order's free text through the same cleanup as everything else
/// that reaches the UI. The signature covers the text as written, so this
/// runs after it is checked - it changes what is shown, never what was
/// agreed to.
fn sanitize_admin_action(action: AdminAction) -> AdminAction {
    match action {
        AdminAction::SetNickname { target, nickname } => AdminAction::SetNickname {
            target,
            nickname: sanitize_line(&nickname, MAX_NICKNAME_CHARS),
        },
        AdminAction::SetHiddenNick { target, nickname } => AdminAction::SetHiddenNick {
            target,
            nickname: sanitize_line(&nickname, MAX_NICKNAME_CHARS),
        },
        AdminAction::Timeout {
            target,
            seconds,
            reason,
        } => AdminAction::Timeout {
            target,
            seconds,
            reason: sanitize_line(&reason, admin::MAX_REASON_CHARS),
        },
        AdminAction::ClearTimeout { target, reason } => AdminAction::ClearTimeout {
            target,
            reason: sanitize_line(&reason, admin::MAX_REASON_CHARS),
        },
        AdminAction::RevokeAdmin { target, reason } => AdminAction::RevokeAdmin {
            target,
            reason: sanitize_line(&reason, admin::MAX_REASON_CHARS),
        },
        // A certificate's name is not sanitized here: the root's signature
        // covers it as written, so changing it would only break the
        // certificate. It is held to a length when issued, and drawn as
        // plain text.
        other => other,
    }
}

/// Remembers recent message digests so a peer cannot re-broadcast a message
/// it captured (gossip's own de-duplication only spans its message cache).
struct SeenCache {
    set: HashSet<[u8; 32]>,
    order: VecDeque<[u8; 32]>,
}

impl SeenCache {
    fn new() -> Self {
        Self {
            set: HashSet::with_capacity(SEEN_CACHE_CAPACITY),
            order: VecDeque::with_capacity(SEEN_CACHE_CAPACITY),
        }
    }

    /// Records `raw` and returns whether it is new.
    fn insert(&mut self, raw: &[u8]) -> bool {
        let digest: [u8; 32] = Sha256::digest(raw).into();
        if !self.set.insert(digest) {
            return false;
        }
        self.order.push_back(digest);
        if self.order.len() > SEEN_CACHE_CAPACITY {
            if let Some(old) = self.order.pop_front() {
                self.set.remove(&old);
            }
        }
        true
    }

    fn clear(&mut self) {
        self.set.clear();
        self.order.clear();
    }
}

/// Per-author token bucket. The local send limiter in the UI only restrains a
/// well-behaved client; this is what keeps a flooding peer from filling the
/// chat (and the event channel) for everyone.
struct RateLimiter {
    buckets: HashMap<PublicKey, (f64, Instant)>,
}

impl RateLimiter {
    fn new() -> Self {
        Self { buckets: HashMap::new() }
    }

    fn allow(&mut self, author: PublicKey, now: Instant) -> bool {
        if self.buckets.len() > MAX_TRACKED_AUTHORS && !self.buckets.contains_key(&author) {
            // Drop the least recently used bucket rather than growing without
            // bound when faced with many freshly generated identities.
            if let Some(oldest) = self
                .buckets
                .iter()
                .min_by_key(|(_, (_, seen))| *seen)
                .map(|(k, _)| *k)
            {
                self.buckets.remove(&oldest);
            }
        }
        let (tokens, last) = self
            .buckets
            .entry(author)
            .or_insert((INBOUND_BURST, now));
        let elapsed = now.saturating_duration_since(*last).as_secs_f64();
        *last = now;
        *tokens = (*tokens + elapsed * INBOUND_REFILL_PER_SEC).min(INBOUND_BURST);
        if *tokens < 1.0 {
            return false;
        }
        *tokens -= 1.0;
        true
    }

    fn clear(&mut self) {
        self.buckets.clear();
    }
}

// ---------------------------------------------------------------------------
// Reliable delivery
// ---------------------------------------------------------------------------

/// What to do with a chat message, given the author's sequence number.
#[derive(Debug, PartialEq, Eq)]
enum Delivery {
    /// Show it.
    Show,
    /// Already shown - a duplicate or a replay.
    Drop,
}

/// One message we are waiting for.
#[derive(Debug)]
struct Gap {
    /// When the hole was first noticed, which starts the clock on both
    /// asking for it and giving up on it.
    noticed: Instant,
    /// When we last asked for it, so a gap is chased a few times rather
    /// than on every tick.
    requested: Option<Instant>,
}

/// Tracks one author's chat stream, so a message that gossip dropped can be
/// noticed and asked for.
#[derive(Debug)]
struct AuthorStream {
    /// The author run these numbers belong to. A relaunch restarts the
    /// counter, so a change here resets everything below.
    session: u64,
    /// Highest sequence number seen.
    highest: u64,
    /// Numbers below `highest` that never arrived.
    missing: BTreeMap<u64, Gap>,
}

/// Spots gaps in each author's chat stream and remembers them until the
/// message turns up or is written off.
///
/// This is also exact replay protection for chat, which the digest cache can
/// only approximate: a message whose number has already been shown is
/// dropped no matter how long ago it was, or how full the cache is.
#[derive(Default)]
struct DeliveryTracker {
    streams: HashMap<PublicKey, AuthorStream>,
}

impl DeliveryTracker {
    /// Records a chat message and says whether to show it.
    fn accept(&mut self, author: PublicKey, session: u64, seq: u64, now: Instant) -> Delivery {
        if self.streams.len() >= MAX_TRACKED_AUTHORS && !self.streams.contains_key(&author) {
            // Bounded: a peer can mint identities, and each one would
            // otherwise buy a permanent entry here.
            if let Some(oldest) = self
                .streams
                .iter()
                .min_by_key(|(_, s)| s.highest)
                .map(|(k, _)| *k)
            {
                self.streams.remove(&oldest);
            }
        }

        // A sender we have not heard from before: take this message as the
        // baseline. Treating it as "already delivered" (which falling through
        // to the comparison below does) would drop the first message anyone
        // ever sends us, and joining mid-conversation must not make us chase
        // every message sent before we arrived.
        let stream = match self.streams.entry(author) {
            std::collections::hash_map::Entry::Vacant(slot) => {
                slot.insert(AuthorStream {
                    session,
                    highest: seq,
                    missing: BTreeMap::new(),
                });
                return Delivery::Show;
            }
            std::collections::hash_map::Entry::Occupied(slot) => slot.into_mut(),
        };

        if stream.session != session {
            // The author restarted; its counter began again.
            *stream = AuthorStream {
                session,
                highest: seq,
                missing: BTreeMap::new(),
            };
            return Delivery::Show;
        }

        if seq > stream.highest {
            // Everything between the last number we saw and this one is
            // outstanding. Capped, so a peer claiming a huge jump cannot
            // make us allocate a gap per number.
            let first_gap = stream.highest + 1;
            let gap_len = seq.saturating_sub(first_gap);
            if gap_len <= MAX_TRACKED_GAPS as u64 {
                for missing in first_gap..seq {
                    stream.missing.insert(
                        missing,
                        Gap { noticed: now, requested: None },
                    );
                }
            }
            stream.highest = seq;
            stream.missing.remove(&seq);
            return Delivery::Show;
        }

        // At or below the high-water mark: only a message we are still
        // waiting for is new.
        if stream.missing.remove(&seq).is_some() {
            Delivery::Show
        } else {
            Delivery::Drop
        }
    }

    /// Records that an author says it has sent up to `seq`, without
    /// delivering anything.
    ///
    /// Carried on every presence message, which is what makes the *last*
    /// message somebody sent recoverable: a trailing loss leaves no later
    /// message to expose the hole, so without this it would simply never be
    /// seen by that one person.
    fn note_high_water(&mut self, author: PublicKey, session: u64, seq: u64, now: Instant) {
        let Some(stream) = self.streams.get_mut(&author) else {
            // First contact: take their position as the baseline rather than
            // asking for everything said before we arrived.
            return;
        };
        if stream.session != session {
            *stream = AuthorStream { session, highest: seq, missing: BTreeMap::new() };
            return;
        }
        if seq <= stream.highest {
            return;
        }
        let first_gap = stream.highest + 1;
        if seq.saturating_sub(first_gap) < MAX_TRACKED_GAPS as u64 {
            for missing in first_gap..=seq {
                stream
                    .missing
                    .entry(missing)
                    .or_insert(Gap { noticed: now, requested: None });
            }
        }
        stream.highest = seq;
    }

    fn forget(&mut self, author: &PublicKey) {
        self.streams.remove(author);
    }

    /// Gaps worth chasing now, as `(author, session, seq)`, marking each one
    /// as asked for.
    fn due_repairs(&mut self, now: Instant) -> Vec<(PublicKey, u64, u64)> {
        let mut due = Vec::new();
        for (author, stream) in self.streams.iter_mut() {
            for (seq, gap) in stream.missing.iter_mut() {
                let waited = now.saturating_duration_since(gap.noticed);
                // Give gossip's own IHave/Graft repair a moment first: most
                // "gaps" are just messages arriving out of order.
                if waited < REPAIR_REQUEST_DELAY || waited >= REPAIR_GIVE_UP {
                    continue;
                }
                // Ask a few times over the gap's life, not on every tick.
                if gap
                    .requested
                    .is_some_and(|t| now.saturating_duration_since(t) < REPAIR_RETRY_INTERVAL)
                {
                    continue;
                }
                gap.requested = Some(now);
                due.push((*author, stream.session, *seq));
                if due.len() >= MAX_REPAIR_REQUESTS_PER_ROUND {
                    return due;
                }
            }
        }
        due
    }

    /// Drops gaps nobody is going to fill, returning their authors so the
    /// chat can admit a message was lost rather than silently omitting it.
    /// Drops gaps nobody is going to fill, returning how many were written
    /// off per author - so the chat can admit a message was lost rather than
    /// silently omitting it, with one notice per author rather than per
    /// message.
    fn abandon_stale(&mut self, now: Instant) -> Vec<(PublicKey, usize)> {
        let mut lost = Vec::new();
        for (author, stream) in self.streams.iter_mut() {
            let stale: Vec<u64> = stream
                .missing
                .iter()
                .filter(|(_, gap)| now.saturating_duration_since(gap.noticed) >= REPAIR_GIVE_UP)
                .map(|(seq, _)| *seq)
                .collect();
            if stale.is_empty() {
                continue;
            }
            for seq in &stale {
                stream.missing.remove(seq);
            }
            lost.push((*author, stale.len()));
        }
        lost
    }

    fn clear(&mut self) {
        self.streams.clear();
    }
}

/// The last few messages we sent, kept so we can answer a
/// [`WireKind::Resend`] with the original signed bytes.
///
/// Re-signing would produce a different message - and a different gossip
/// message id - so the repair has to replay exactly what went out.
#[derive(Default)]
struct SentHistory {
    messages: VecDeque<(u64, Vec<u8>)>,
}

impl SentHistory {
    fn remember(&mut self, seq: u64, bytes: Vec<u8>) {
        self.messages.push_back((seq, bytes));
        while self.messages.len() > SENT_HISTORY_LEN {
            self.messages.pop_front();
        }
    }

    fn get(&self, seq: u64) -> Option<&Vec<u8>> {
        self.messages
            .iter()
            .find(|(s, _)| *s == seq)
            .map(|(_, bytes)| bytes)
    }

    fn clear(&mut self) {
        self.messages.clear();
    }
}

// ---------------------------------------------------------------------------
// Presence
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct PeerState {
    nickname: Option<String>,
    last_seen: Instant,
    /// Whether this peer is one of our direct gossip neighbours. Neighbours
    /// are kept even if they have not announced yet, and are never timed out.
    neighbor: bool,
}

/// The participant list.
///
/// The previous build only ever removed a peer on `NeighborDown`, which
/// gossip raises for the handful of direct neighbours and nobody else - so in
/// a 30-person room the list grew monotonically and never lost anyone.
/// Presence is now driven by heartbeats plus a timeout.
#[derive(Default)]
struct PeerBook {
    peers: BTreeMap<PublicKey, PeerState>,
    dirty: bool,
}

impl PeerBook {
    fn seen(&mut self, id: PublicKey, nickname: Option<String>, now: Instant) {
        match self.peers.get_mut(&id) {
            Some(state) => {
                state.last_seen = now;
                if let Some(nick) = nickname {
                    let nick = (!nick.is_empty()).then_some(nick);
                    if state.nickname != nick {
                        state.nickname = nick;
                        self.dirty = true;
                    }
                }
            }
            None => {
                self.peers.insert(
                    id,
                    PeerState {
                        nickname: nickname.filter(|n| !n.is_empty()),
                        last_seen: now,
                        neighbor: false,
                    },
                );
                self.dirty = true;
            }
        }
    }

    fn set_neighbor(&mut self, id: PublicKey, neighbor: bool, now: Instant) {
        if neighbor {
            self.seen(id, None, now);
        }
        if let Some(state) = self.peers.get_mut(&id) {
            state.neighbor = neighbor;
            if neighbor {
                state.last_seen = now;
            }
        }
    }

    fn remove(&mut self, id: &PublicKey) -> Option<PeerState> {
        let removed = self.peers.remove(id);
        if removed.is_some() {
            self.dirty = true;
        }
        removed
    }

    /// Drops peers that have gone quiet. Returns their labels, for the "left
    /// the room" notices.
    fn prune(&mut self, now: Instant) -> Vec<String> {
        let stale: Vec<PublicKey> = self
            .peers
            .iter()
            .filter(|(_, s)| !s.neighbor && now.saturating_duration_since(s.last_seen) > PEER_TIMEOUT)
            .map(|(id, _)| *id)
            .collect();
        stale
            .into_iter()
            .filter_map(|id| {
                let state = self.peers.remove(&id)?;
                self.dirty = true;
                Some(label_for(&id, state.nickname.as_deref()))
            })
            .collect()
    }

    fn label(&self, id: &PublicKey) -> String {
        label_for(id, self.peers.get(id).and_then(|s| s.nickname.as_deref()))
    }

    fn nickname(&self, id: &PublicKey) -> Option<&str> {
        self.peers.get(id)?.nickname.as_deref()
    }

    fn contains(&self, id: &PublicKey) -> bool {
        self.peers.contains_key(id)
    }

    fn len(&self) -> usize {
        self.peers.len()
    }

    fn ids(&self) -> Vec<PublicKey> {
        self.peers.keys().copied().collect()
    }

    fn is_neighbor(&self, id: &PublicKey) -> bool {
        self.peers.get(id).is_some_and(|s| s.neighbor)
    }

    /// Peers we know are in the room but have no direct link to.
    fn non_neighbors(&self) -> Vec<PublicKey> {
        self.peers
            .iter()
            .filter(|(_, s)| !s.neighbor)
            .map(|(id, _)| *id)
            .collect()
    }

    /// Whether the overlay has room to grow: we are short of our target
    /// number of direct links *and* we know of somebody to link to.
    ///
    /// This is the signal that the room may still be split - a component
    /// that is internally connected but short of neighbours is exactly what
    /// a partition looks like from the inside. A small room where everyone is
    /// already a direct neighbour is not thin, however few links that is.
    fn overlay_is_thin(&self) -> bool {
        self.neighbor_count() < DESIRED_NEIGHBORS && !self.non_neighbors().is_empty()
    }

    fn neighbor_count(&self) -> usize {
        self.peers.values().filter(|s| s.neighbor).count()
    }

    fn snapshot(&self) -> Vec<PeerSnapshot> {
        self.peers
            .iter()
            .map(|(id, state)| PeerSnapshot {
                node_id: id.to_string(),
                nickname: state.nickname.clone(),
            })
            .collect()
    }

    fn clear(&mut self) {
        if !self.peers.is_empty() {
            self.dirty = true;
        }
        self.peers.clear();
    }
}

fn label_for(id: &PublicKey, nickname: Option<&str>) -> String {
    match nickname {
        Some(n) if !n.trim().is_empty() => n.to_string(),
        _ => short_id(&id.to_string()),
    }
}

pub fn short_id(id: &str) -> String {
    if id.len() <= 12 {
        id.to_string()
    } else {
        format!("{}...{}", &id[..6], &id[id.len() - 4..])
    }
}

// ---------------------------------------------------------------------------
// Rendezvous: publishing and resolving the room's peer list
// ---------------------------------------------------------------------------

/// Node ids that are currently advertised for a room, newline-free and short
/// enough for a pkarr `user-data` record.
fn encode_peer_list(ids: &[PublicKey]) -> Option<UserData> {
    let mut payload = String::new();
    for id in ids {
        let text = id.to_string();
        // 245 bytes of user-data holds three 64-char ids plus separators.
        if payload.len() + text.len() + 1 > UserData::MAX_LENGTH {
            break;
        }
        if !payload.is_empty() {
            payload.push(',');
        }
        payload.push_str(&text);
    }
    UserData::from_str(&payload).ok().filter(|_| !payload.is_empty())
}

fn decode_peer_list(data: &str) -> Vec<PublicKey> {
    data.split(',')
        .filter_map(|part| PublicKey::from_str(part.trim()).ok())
        .take(PUBLISHER_SLOTS * 2)
        .collect()
}

/// Reads the room's rendezvous record and returns the real node ids left
/// there by clients already in the room.
///
/// An empty result covers both "no record" (the usual answer for a room
/// nobody has used yet, which the relay reports as a 404) and a relay that
/// refused the request. The caller cannot tell those apart, which is why a
/// record is only ever added to rather than replaced - see
/// [`Rendezvous::update`].
async fn resolve_room_peers(endpoint: &Endpoint, room: &str) -> Vec<PublicKey> {
    let room_id = rendezvous_node_id(room);
    let resolver = PkarrResolver::n0_dns();
    let Some(mut stream) = resolver.resolve(endpoint.clone(), room_id) else {
        return Vec::new();
    };
    match stream.next().await {
        Some(Ok(item)) => {
            let peers = item
                .user_data()
                .map(|data| decode_peer_list(data.as_ref()))
                .unwrap_or_default();
            trace(|| format!("resolved {} peer(s) for room {room}", peers.len()));
            peers
        }
        Some(Err(err)) => {
            trace(|| format!("room {room} lookup failed: {err:#}"));
            Vec::new()
        }
        None => Vec::new(),
    }
}

/// What to do about the room's rendezvous record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Advertise {
    /// We hold one of the [`PUBLISHER_SLOTS`] by ranking, so we write the
    /// record naming the room's lowest node ids.
    Ranked,
    /// Nothing reachable is named in the record, so we name ourselves.
    Fallback,
    /// Leave the record alone.
    Hold,
}

/// Decides whether to write the room's rendezvous record.
///
/// `record` is what the last lookup found, or `None` while no lookup has come
/// back yet - a distinction that matters more than it looks: the old build
/// published as soon as it had no neighbours, which on a fresh client meant
/// *before* its first lookup returned. So the first thing every newcomer did
/// was replace the room's bootstrap peers with its own, not-yet-connected id,
/// which locked it - and everyone who arrived after it - out of the room
/// until a rightful publisher happened to rewrite the record. That is the
/// "sometimes it just never connects" case, and it was self-inflicted.
fn advertise_mode(
    own: PublicKey,
    neighbors: usize,
    record: Option<&[PublicKey]>,
    isolated_for: Duration,
) -> Advertise {
    if neighbors > 0 {
        return Advertise::Ranked;
    }
    let Some(record) = record else {
        // We do not know what the record says yet. Dialling is already under
        // way; wait for the answer rather than overwriting it blind.
        return Advertise::Hold;
    };
    if !record.iter().any(|id| *id != own) {
        // Empty, or naming nobody but us: we are the first one here.
        return Advertise::Fallback;
    }
    // It names other people and we have not reached any of them. They are
    // more likely to be right than we are, so give the dials time to land -
    // but if the record is still no use to us after that, the peers it names
    // are gone and the room needs a way in.
    if isolated_for >= ISOLATED_TAKEOVER {
        Advertise::Fallback
    } else {
        Advertise::Hold
    }
}

/// Decides which peers advertise the room, and keeps our publisher alive only
/// while we are one of them.
///
/// The slots go to the lowest node ids known in the room. That is a stable,
/// agreed-on choice every client computes locally, so roughly
/// [`PUBLISHER_SLOTS`] clients write the record instead of all thirty, and
/// when a publisher leaves the next-lowest id takes over on its own.
struct Rendezvous {
    room: String,
    publisher: Option<PkarrPublisher>,
    published: Option<UserData>,
    last_published: Option<Instant>,
}

impl Rendezvous {
    fn new(room: &str) -> Self {
        Self {
            room: room.to_string(),
            publisher: None,
            published: None,
            last_published: None,
        }
    }

    fn update(
        &mut self,
        own_id: PublicKey,
        peers: &[PublicKey],
        mode: Advertise,
        carry: &[PublicKey],
    ) {
        let candidates = match mode {
            // Somebody else's record is doing the job - or we do not yet know
            // what it says. Either way, leave it as it is; a publisher we
            // already have keeps republishing what it last wrote.
            Advertise::Hold => return,
            Advertise::Fallback => {
                // Nothing reachable is named in the record, so the room has
                // to be findable through us or not at all.
                //
                // Still carries whatever the record last named. Replacing it
                // with nothing but our own id deleted the room's only
                // bootstrap peers, and because the rightful publishers
                // rewrite the record only when their own view of it changes,
                // it stayed deleted until one of them republished on its own
                // five-minute timer - so one client that could not connect
                // stopped everyone else from connecting too. Carried ids are
                // not authenticated, but anyone who knows the room name can
                // write this record anyway, so keeping them grants nothing
                // that was not already possible.
                let mut rest: Vec<PublicKey> = peers.iter().chain(carry).copied().collect();
                rest.sort_by_key(|k| *k.as_bytes());
                rest.dedup();
                let mut candidates = vec![own_id];
                candidates.extend(rest.into_iter().filter(|id| *id != own_id));
                candidates.truncate(PUBLISHER_SLOTS);
                candidates
            }
            Advertise::Ranked => {
                let mut candidates: Vec<PublicKey> = peers.to_vec();
                candidates.push(own_id);
                candidates.sort_by_key(|k| *k.as_bytes());
                candidates.dedup();
                candidates.truncate(PUBLISHER_SLOTS);
                // Publish only while we hold one of the slots.
                if !candidates.contains(&own_id) {
                    self.publisher = None;
                    self.published = None;
                    return;
                }
                candidates
            }
        };

        let Some(payload) = encode_peer_list(&candidates) else {
            return;
        };
        if self.published.as_ref() == Some(&payload) && self.publisher.is_some() {
            return;
        }
        // Rate-floor the writes. The membership that decides this payload
        // churns while a room is filling up, and thirty clients each
        // rewriting the same pkarr key on every change is a lot of traffic
        // aimed at one record. A skipped change is not lost: the payload is
        // recomputed on the next peer change or bootstrap tick.
        if self.published.is_some()
            && self
                .last_published
                .is_some_and(|t| t.elapsed() < RENDEZVOUS_UPDATE_DEBOUNCE)
        {
            return;
        }
        trace(|| {
            format!(
                "publishing room {} record with {} peer(s)",
                self.room,
                decode_peer_list(payload.as_ref()).len()
            )
        });
        let publisher = self
            .publisher
            .get_or_insert_with(|| PkarrPublisher::n0_dns(room_rendezvous_key(&self.room)));
        publisher.update_node_data(
            &NodeData::new(None, Default::default()).with_user_data(Some(payload.clone())),
        );
        self.published = Some(payload);
        self.last_published = Some(Instant::now());
    }
}

// ---------------------------------------------------------------------------
// Node and topic lifecycle
// ---------------------------------------------------------------------------

/// How long the certificate the root's client writes for itself lasts.
const LINK_CERT_LIFETIME: u64 = 30 * 86_400;

struct ActiveNode {
    endpoint: Endpoint,
    gossip: Gossip,
    router: Router,
    node_id: String,
    /// What administrators may ask this client about (see [`crate::ledger`]).
    ledger: Ledger,
    /// The photos this client has and hands on (see [`crate::photos`]).
    photos: Photos,
    /// Administration sites asking whose they are (see [`crate::link`]).
    desk: Desk,
}

struct ActiveTopic {
    topic_id: TopicId,
    room: String,
    sender: GossipSender,
    receiver: GossipReceiver,
}

fn emit(evt_tx: &mpsc::Sender<NetEvent>, notify: &Notify, event: NetEvent) {
    let _ = evt_tx.send(event);
    notify();
}

async fn bind_node(secret_key: SecretKey) -> Result<ActiveNode> {
    bind_node_with(secret_key, |router| router).await
}

/// The same with more protocols answered: CSAP has one of its own.
async fn bind_node_with(
    secret_key: SecretKey,
    more: impl FnOnce(RouterBuilder) -> RouterBuilder,
) -> Result<ActiveNode> {
    let endpoint = Endpoint::builder()
        .secret_key(secret_key)
        // Publishes our own record, and resolves other people's through the
        // n0 DNS server.
        .discovery_n0()
        // ...and resolves them through the pkarr relay as well, concurrently.
        //
        // DNS answers are cached, negative ones included: a node id looked up
        // in the moments before its owner published - which is exactly what
        // gossip does when somebody who just opened the app is dialled -
        // stays unresolvable on that resolver until the negative entry
        // expires, however long ago the record really appeared. Asking the
        // relay directly has no such cache in front of it, and whichever
        // answer arrives first wins.
        .add_discovery(|_| Some(PkarrResolver::n0_dns()))
        .relay_mode(RelayMode::Default)
        .bind()
        .await
        .context("Failed to bind iroh endpoint")?;

    let node_id = endpoint.node_id().to_string();
    let gossip = Gossip::builder()
        .max_message_size(MAX_GOSSIP_MESSAGE_SIZE)
        .membership_config(membership_config())
        .broadcast_config(broadcast_config())
        .spawn(endpoint.clone())
        .await
        .context("Failed to start gossip")?;

    let ledger = Ledger::default();
    let photos = Photos::default();
    let desk = Desk::default();
    let router = Router::builder(endpoint.clone())
        .accept(GOSSIP_ALPN, gossip.clone())
        .accept(ADMIN_ALPN, ledger.clone())
        .accept(PHOTO_ALPN, photos.clone())
        .accept(LINK_ALPN, desk.clone());
    let router = more(router).spawn();

    Ok(ActiveNode {
        endpoint,
        gossip,
        router,
        node_id,
        ledger,
        photos,
        desk,
    })
}

/// HyParView tuning for a room of a few dozen people spread over the
/// internet.
fn membership_config() -> HyparviewConfig {
    HyparviewConfig {
        // Deliberately more than the DESIRED_NEIGHBORS we dial for. The
        // slack is what stops an inbound join from evicting an existing
        // neighbour, and eviction during a join storm is what splits a room
        // that everyone entered at once into separate components.
        active_view_capacity: DESIRED_NEIGHBORS + 3,
        // The default (30) is exactly a full room, leaving no spare contacts
        // to heal with.
        passive_view_capacity: 64,
        // The default 500ms assumes a LAN. A first connection to a peer we
        // have never talked to has to go through discovery, a relay and
        // usually hole punching; half a second times it out before it can
        // possibly succeed, so neighbour requests were failing on the
        // internet by design.
        neighbor_request_timeout: Duration::from_secs(10),
        // Exchange contacts far more often than the default 60s. Contact
        // exchange is how a node that joined through a busy bootstrap peer
        // finds anyone else, and at the default rate a thirty-person room
        // took minutes to knit together.
        shuffle_interval: Duration::from_secs(10),
        ..Default::default()
    }
}

/// Plumtree tuning. Relayed round trips are an order of magnitude slower than
/// the LAN-ish defaults assume, so the repair timeouts and the message cache
/// both need more room.
fn broadcast_config() -> PlumtreeConfig {
    let defaults = PlumtreeConfig::default();
    PlumtreeConfig {
        graft_timeout_1: Duration::from_millis(1200),
        graft_timeout_2: Duration::from_millis(400),
        message_cache_retention: Duration::from_secs(120),
        message_id_retention: Duration::from_secs(300),
        ..defaults
    }
}

fn subscribe_topic(node: &ActiveNode, room: &str, bootstrap: Vec<NodeId>) -> ActiveTopic {
    let topic_id = topic_id_from_room(room);
    node.ledger.open(topic_id);
    let own = node.endpoint.node_id();
    let opts = JoinOptions::with_bootstrap(bootstrap.into_iter().filter(|id| *id != own));
    let (sender, receiver) = node.gossip.subscribe_with_opts(topic_id, opts).split();
    ActiveTopic {
        topic_id,
        room: room.to_string(),
        sender,
        receiver,
    }
}

// ---------------------------------------------------------------------------
// The network task
// ---------------------------------------------------------------------------

/// Spawns the background Tokio runtime.
///
/// Returns the command sender, the event receiver, and a channel that is
/// closed once the network task has finished - which lets the UI wait, very
/// briefly, for the "leaving" announcement to go out on exit.
pub fn start_network(
    notify: Notify,
    secret_key: SecretKey,
    // The room to join on startup, or `None` to start in no room at all.
    initial_room: Option<String>,
    initial_profile: Profile,
) -> (
    tokio_mpsc::UnboundedSender<NetCommand>,
    mpsc::Receiver<NetEvent>,
    mpsc::Receiver<()>,
) {
    let (cmd_tx, cmd_rx) = tokio_mpsc::unbounded_channel();
    let (evt_tx, evt_rx) = mpsc::channel();
    let (done_tx, done_rx) = mpsc::channel();

    std::thread::spawn(move || {
        // Dropped when this thread ends, which is what the UI waits on.
        let _done = done_tx;
        let rt = match tokio::runtime::Builder::new_multi_thread()
            // Two workers is plenty for one endpoint and one gossip swarm,
            // and keeps a chat window from spawning a thread per core.
            .worker_threads(2)
            .enable_all()
            .build()
        {
            Ok(rt) => rt,
            Err(err) => {
                let _ = evt_tx.send(NetEvent::SystemMessage(tr!(
                    "Failed to start async runtime: {err}", "Не удалось запустить сетевую часть: {err}", "Не вдалося запустити мережеву частину: {err}", "Mreža nije mogla da se pokrene: {err}"
                )));
                notify();
                return;
            }
        };

        rt.block_on(network_loop(
            notify,
            cmd_rx,
            evt_tx,
            secret_key,
            initial_room,
            initial_profile,
        ));
    });

    (cmd_tx, evt_rx, done_rx)
}

/// What woke the network loop up.
enum Tick {
    Cmd(NetCommand),
    Gossip(Event),
    GossipEnded,
    Heartbeat,
    Prune,
    Bootstrap,
    /// A background rendezvous lookup came back.
    RoomPeers(RoomLookup),
    Repair,
    RelayChanged,
}


async fn next_gossip_event(
    topic: &mut Option<ActiveTopic>,
) -> Option<Result<Event, iroh_gossip::net::Error>> {
    match topic {
        Some(t) => t.receiver.next().await,
        None => std::future::pending().await,
    }
}

async fn next_relay_change(node: &Option<ActiveNode>) {
    match node {
        Some(n) => {
            let mut watcher = n.endpoint.home_relay();
            let _ = watcher.updated().await;
        }
        None => std::future::pending().await,
    }
}

struct Session {
    node: Option<ActiveNode>,
    topic: Option<ActiveTopic>,
    rendezvous: Option<Rendezvous>,
    peers: PeerBook,
    seen: SeenCache,
    /// Gap detection for inbound chat (see [`DeliveryTracker`]).
    delivery: DeliveryTracker,
    /// Our own recent messages, for answering repair requests.
    sent: SentHistory,
    /// Identifies this run of ours, so our sequence numbers are only
    /// compared against each other.
    send_session: u64,
    send_seq: u64,
    limits: RateLimiter,
    last_status: Option<(bool, String)>,
    last_neighbor_announce: Option<Instant>,
    last_broadcast_announce: Option<Instant>,
    /// Whether we currently have no direct neighbours. Going from isolated to
    /// connected is what triggers a `Hello`.
    was_isolated: bool,
    /// When the current room was subscribed to, for [`JOIN_SETTLE_WINDOW`].
    joined_at: Instant,
    profile: Profile,
    /// When the endpoint was bound, and whether the user has been told that
    /// no relay came up (see [`RELAY_WARNING_DELAY`]).
    bound_at: Option<Instant>,
    warned_no_relay: bool,
    /// Whether an announcement was held back by the broadcast debounce and
    /// still has to go out.
    announce_pending: bool,
    /// Where a background rendezvous lookup posts its answer.
    lookup_tx: tokio_mpsc::UnboundedSender<RoomLookup>,
    /// Whether a lookup is outstanding, so a tick cannot pile a second
    /// request on top of one that is still running.
    lookup_in_flight: bool,
    /// What the room's rendezvous record last named, or `None` while no
    /// lookup has answered yet. Both halves matter to [`advertise_mode`].
    last_record: Option<Vec<PublicKey>>,
    /// Since when we have had no direct neighbours, for [`ISOLATED_TAKEOVER`].
    isolated_since: Option<Instant>,
    /// When the user was last told about a dropped message, per cause (see
    /// [`report_rejection`]).
    last_version_notice: Option<Instant>,
    last_skew_notice: Option<Instant>,
    /// Who is under a timeout, and until when (`None` meaning "until an
    /// admin lifts it").
    ///
    /// Enforced on both sides on purpose. The timed-out client stops itself,
    /// which is what the user sees; everyone else drops what it says anyway,
    /// which is what a client with that check patched out runs into. Kept
    /// across a room change, because the sanction is on the person, not on
    /// the room they are standing in.
    mutes: HashMap<PublicKey, Option<Instant>>,
    /// The certificate appointing this client an administrator, if it has
    /// one. Re-checked against the root key whenever it is set, so what is
    /// held here is always one the root really signed.
    admin_cert: Option<AdminCert>,
    /// Administrators whose certificates have been revoked before they ran
    /// out. Orders signed by these keys are refused even though their
    /// certificates still check out.
    revoked: HashSet<PublicKey>,
    /// Whether the hidden nickname goes out with the next announcement: after
    /// it changed, and when somebody arrives who has not heard it.
    hidden_due: bool,
    /// Whether anybody here may still remember one of ours, so that taking it
    /// off has to be said too.
    hidden_known: bool,
    /// What the root allows, by group. Kept across a change of room.
    policies: HashMap<TopicId, Policy>,
    /// When to repeat the policy for somebody who has just arrived. Whoever
    /// is first says it, and the others hear that and keep quiet.
    policy_due: Option<Instant>,
}

impl Session {
    /// Whether the root allows photos in the current room.
    fn photos_allowed(&self) -> bool {
        self.topic.as_ref().and_then(|t| self.policies.get(&t.topic_id)).is_some_and(|p| p.photos)
    }

    /// Whether `peer` is under a timeout right now. Lapsed ones are forgotten
    /// as they are noticed, so the map holds what is still in force.
    fn is_muted(&mut self, peer: &PublicKey) -> bool {
        match self.mutes.get(peer) {
            None => false,
            Some(None) => true,
            Some(Some(until)) => {
                if Instant::now() < *until {
                    true
                } else {
                    self.mutes.remove(peer);
                    false
                }
            }
        }
    }

    fn reset_room_state(&mut self) {
        if let Some(ledger) = self.ledger() {
            ledger.clear();
        }
        self.peers.clear();
        self.seen.clear();
        self.delivery.clear();
        self.sent.clear();
        // A new room is a new stream: restart the counter under a fresh
        // session id so nobody compares it with the previous room's.
        self.send_session = rand::random();
        self.send_seq = 0;
        self.limits.clear();
        self.last_neighbor_announce = None;
        self.last_broadcast_announce = None;
        self.announce_pending = false;
        self.was_isolated = true;
        self.joined_at = Instant::now();
        // Nobody in a new room has heard ours.
        self.hidden_due = true;
        self.hidden_known = false;
        self.policy_due = None;
        // A different room has a different rendezvous record.
        self.last_record = None;
        self.isolated_since = Some(Instant::now());
    }
    /// Re-evaluates whether we should be advertising this room, and with
    /// which peers.
    ///
    /// Idempotent and cheap - it only touches the publisher when the payload
    /// actually changes - so it can run on every peer-set change. It has to:
    /// the decision depends on who is in the room, and running it only on the
    /// slow bootstrap tick left the record naming a single node (whoever
    /// happened to write last while nobody knew anybody), so every newcomer
    /// piled onto one bootstrap peer.
    ///
    /// Only peers we have an authenticated announcement from are advertised.
    /// Node ids read back out of the rendezvous record are not: anyone who
    /// knows the room name can write that record, and re-publishing whatever
    /// it contained would let them fill it with ids that go nowhere.
    fn refresh_rendezvous(&mut self) {
        let Some(own) = self.node.as_ref().map(|n| n.endpoint.node_id()) else { return };
        let known = self.peers.ids();
        let mode = advertise_mode(
            own,
            self.peers.neighbor_count(),
            self.last_record.as_deref(),
            self.isolated_since.map_or(Duration::ZERO, |t| t.elapsed()),
        );
        let carry = self.last_record.as_deref().unwrap_or_default();
        if let Some(rendezvous) = &mut self.rendezvous {
            rendezvous.update(own, &known, mode, carry);
        }
    }


    fn ledger(&self) -> Option<&Ledger> {
        self.node.as_ref().map(|node| &node.ledger)
    }

    /// Cheap clones of what the async helpers need, so they never hold a
    /// borrow of `self` across an `await` that also mutates it.
    fn handles(&self) -> Option<(Endpoint, GossipSender, TopicId, String)> {
        let node = self.node.as_ref()?;
        let topic = self.topic.as_ref()?;
        Some((
            node.endpoint.clone(),
            topic.sender.clone(),
            topic.topic_id,
            topic.room.clone(),
        ))
    }
}

async fn network_loop(
    notify: Notify,
    mut cmd_rx: tokio_mpsc::UnboundedReceiver<NetCommand>,
    evt_tx: mpsc::Sender<NetEvent>,
    secret_key: SecretKey,
    initial_room: Option<String>,
    initial_profile: Profile,
) {
    let mut secret_key = secret_key;
    let (lookup_tx, mut lookup_rx) = tokio_mpsc::unbounded_channel();
    let mut session = Session {
        node: None,
        topic: None,
        rendezvous: None,
        peers: PeerBook::default(),
        seen: SeenCache::new(),
        delivery: DeliveryTracker::default(),
        sent: SentHistory::default(),
        send_session: rand::random(),
        send_seq: 0,
        limits: RateLimiter::new(),
        last_status: None,
        last_neighbor_announce: None,
        last_broadcast_announce: None,
        was_isolated: true,
        joined_at: Instant::now(),
        profile: initial_profile,
        bound_at: None,
        warned_no_relay: false,
        announce_pending: false,
        lookup_tx,
        lookup_in_flight: false,
        last_record: None,
        isolated_since: Some(Instant::now()),
        last_version_notice: None,
        last_skew_notice: None,
        mutes: HashMap::new(),
        admin_cert: None,
        revoked: HashSet::new(),
        hidden_due: true,
        hidden_known: false,
        policies: HashMap::new(),
        policy_due: None,
    };

    publish_status(&evt_tx, &notify, &mut session, false, &tr!("CONNECTING...", "ПОДКЛЮЧЕНИЕ...", "ПІДКЛЮЧЕННЯ...", "POVEZIVANJE..."));
    start_session(
        &evt_tx,
        &notify,
        &mut session,
        secret_key.clone(),
        room_or_none(initial_room.as_deref()).as_deref(),
    )
    .await;

    let mut heartbeat = tokio::time::interval(HEARTBEAT_INTERVAL);
    heartbeat.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut repair = tokio::time::interval(REPAIR_INTERVAL);
    repair.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut prune = tokio::time::interval(PRUNE_INTERVAL);
    prune.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut bootstrap_period = BOOTSTRAP_RETRY_MIN;
    let mut bootstrap =
        tokio::time::interval_at(Instant::now() + bootstrap_period, bootstrap_period);
    bootstrap.set_missed_tick_behavior(MissedTickBehavior::Delay);

    loop {
        let tick = tokio::select! {
            cmd = cmd_rx.recv() => match cmd {
                Some(cmd) => Tick::Cmd(cmd),
                None => break,
            },
            event = next_gossip_event(&mut session.topic) => match event {
                Some(Ok(event)) => Tick::Gossip(event),
                // A protocol error on a single message must not take the
                // whole subscription down, which is what the old
                // `while let Some(Ok(..))` receive loop did: one error and
                // the client stopped receiving for the rest of its life.
                Some(Err(_)) => continue,
                None => Tick::GossipEnded,
            },
            lookup = lookup_rx.recv() => match lookup {
                Some(lookup) => Tick::RoomPeers(lookup),
                // The sender lives in `session`, so this cannot happen while
                // the loop runs.
                None => continue,
            },
            _ = heartbeat.tick() => Tick::Heartbeat,
            _ = prune.tick() => Tick::Prune,
            _ = repair.tick() => Tick::Repair,
            _ = bootstrap.tick() => Tick::Bootstrap,
            _ = next_relay_change(&session.node) => Tick::RelayChanged,
        };

        match tick {
            Tick::Cmd(NetCommand::Shutdown) => break,
            Tick::Cmd(cmd) => {
                handle_command(&evt_tx, &notify, &mut session, &mut secret_key, cmd).await;
            }
            Tick::Gossip(event) => {
                handle_gossip(&evt_tx, &notify, &mut session, &secret_key, event).await;
            }
            Tick::GossipEnded => {
                // The subscription is gone (the gossip actor restarted, or
                // every handle was dropped). Rejoin rather than going deaf.
                let rejoin = session.topic.take().map(|old| old.room);
                if let (Some(room), Some(node)) = (rejoin, session.node.as_ref()) {
                    let peers = session.peers.ids();
                    session.topic = Some(subscribe_topic(node, &room, peers));
                    emit(
                        &evt_tx,
                        &notify,
                        NetEvent::SystemMessage(tr!("Reconnecting to the room...", "Переподключаемся к группе...", "Перепідключаємося до групи...", "Ponovo se povezujemo sa grupom...").into()),
                    );
                }
            }
            Tick::Heartbeat => {
                announce(&mut session, &secret_key, Reach::Everyone).await;
            }
            Tick::Repair => {
                run_repairs(&evt_tx, &notify, &mut session, &secret_key).await;
            }
            Tick::Prune => {
                let dropped = session.peers.prune(Instant::now());
                // Several peers timing out together almost always means our
                // own connectivity hiccuped, not that everyone left. Say it
                // once rather than filling the chat with a departure notice
                // per person (and another arrival notice each when they come
                // back).
                match dropped.len() {
                    0 => {}
                    1..=MAX_INDIVIDUAL_DEPARTURE_NOTICES => {
                        for label in dropped {
                            emit(
                                &evt_tx,
                                &notify,
                                NetEvent::SystemMessage(tr!("{label} left the room", "{label} выходит из группы", "{label} виходить з групи", "{label} izlazi iz grupe")),
                            );
                        }
                    }
                    n => emit(
                        &evt_tx,
                        &notify,
                        NetEvent::SystemMessage(tr!(
                            "Lost contact with {n} peers - reconnecting...",
                                "Пропала связь с участниками ({n}), переподключаемся...",
                                "Зник зв'язок з учасниками ({n}), перепідключаємося...",
                                "Izgubljena je veza sa učesnicima ({n}), ponovo se povezujemo..."
                        )),
                    ),
                }
            }
            Tick::RoomPeers(lookup) => {
                session.lookup_in_flight = false;
                // Answers for a room we have since left are of no use, and
                // dialling them would drag strangers into the room we are in
                // now.
                let current = session
                    .topic
                    .as_ref()
                    .is_some_and(|t| room_key(&t.room) == room_key(&lookup.room));
                if current {
                    // A lookup that never answered says nothing about the
                    // record, so it must not be taken for an empty one: that
                    // is the difference between "we are the first one here"
                    // and "we have no idea yet" (see [`advertise_mode`]).
                    if lookup.answered {
                        session.last_record = Some(lookup.peers.clone());
                    }
                    dial_room_peers(&mut session, lookup.peers);
                }
            }
            Tick::Bootstrap => {
                run_bootstrap(&mut session);
                // Still nobody: widen the gap, up to BOOTSTRAP_RETRY_MAX.
                if session.peers.neighbor_count() == 0 {
                    let wanted =
                        (bootstrap_period * 2).clamp(BOOTSTRAP_RETRY_MIN, BOOTSTRAP_RETRY_MAX);
                    if wanted != bootstrap_period {
                        bootstrap_period = wanted;
                        bootstrap = tokio::time::interval_at(Instant::now() + wanted, wanted);
                        bootstrap.set_missed_tick_behavior(MissedTickBehavior::Delay);
                    }
                }
            }
            Tick::RelayChanged => {}
        }

        // Match the bootstrap cadence to whether we actually have peers,
        // every iteration rather than only on a bootstrap tick: losing the
        // last neighbour is then noticed in seconds instead of waiting out
        // the slow partition-healing interval.
        let isolated = session.peers.neighbor_count() == 0;
        let wanted = if isolated {
            // Keep whatever backoff we had reached, unless we are dropping
            // down from a connected cadence.
            if bootstrap_period >= BOOTSTRAP_THIN_INTERVAL {
                BOOTSTRAP_RETRY_MIN
            } else {
                bootstrap_period
            }
        } else if session.peers.overlay_is_thin() {
            BOOTSTRAP_THIN_INTERVAL
        } else {
            BOOTSTRAP_INTERVAL
        };
        if wanted != bootstrap_period {
            bootstrap_period = wanted;
            bootstrap = tokio::time::interval_at(Instant::now() + wanted, wanted);
            bootstrap.set_missed_tick_behavior(MissedTickBehavior::Delay);
        }

        // Just got our first neighbour (on joining, or after a partition):
        // ask the room to introduce itself, so the participant list fills in
        // at once instead of over several heartbeat rounds.
        if session.was_isolated && !isolated {
            announce(&mut session, &secret_key, Reach::Hello).await;
        }
        session.was_isolated = isolated;
        session.isolated_since = if isolated {
            session.isolated_since.or_else(|| Some(Instant::now()))
        } else {
            None
        };

        // An announcement the debounce held back. `announce` no-ops while the
        // debounce still stands, and the repair tick brings us back here
        // every couple of seconds, so this goes out promptly once it lifts.
        if session.announce_pending {
            announce(&mut session, &secret_key, Reach::Everyone).await;
        }

        refresh_status(&evt_tx, &notify, &mut session);
        if session.peers.dirty {
            session.refresh_rendezvous();
            session.peers.dirty = false;
            emit(
                &evt_tx,
                &notify,
                NetEvent::PeersUpdated { peers: session.peers.snapshot() },
            );
        }
    }

    // Tell the room we are going, so nobody has to wait out the presence
    // timeout to see us disappear.
    //
    // `broadcast` only queues the message for the gossip actor, so tearing
    // the endpoint down on the next line threw the goodbye away: departures
    // were invisible until the peer timed out. Give it a moment to go out.
    //
    // Sent twice, because gossip is best-effort and this is the one message
    // with no later one to repair it - if it is dropped, everyone keeps us in
    // their participant list for a minute and a quarter. Each copy carries
    // its own timestamp, so they are two distinct messages that flood
    // independently rather than one that peers de-duplicate.
    for _ in 0..LEAVE_ATTEMPTS {
        announce(&mut session, &secret_key, Reach::Leaving).await;
        tokio::time::sleep(LEAVE_FLUSH_GRACE).await;
    }
    shutdown_session(&mut session).await;
}

enum Reach {
    /// Flooded to the whole room: the periodic heartbeat, and profile edits.
    Everyone,
    /// Flooded to the whole room, asking everyone to announce back. Sent
    /// once on joining a room or on recovering from a partition.
    Hello,
    /// Sent only to our direct neighbours, to introduce ourselves to one that
    /// just came up.
    Neighbors,
    Leaving,
}
/// How widely to announce when a new neighbour appears.
///
/// While the swarm is still forming, greet the whole room: each new link may
/// be the one that connects us to people our earlier greeting never reached.
/// Once settled, a new neighbour only needs to hear from us directly.
fn settling_reach(session: &Session) -> Reach {
    if session.joined_at.elapsed() < JOIN_SETTLE_WINDOW {
        Reach::Hello
    } else {
        Reach::Neighbors
    }
}


async fn announce(session: &mut Session, secret_key: &SecretKey, reach: Reach) {
    let Some((_, sender, topic_id, _)) = session.handles() else { return };
    let now = Instant::now();

    // Debounce. Membership churn in a 30-person room raises a lot of
    // NeighborUp events, and the old build answered every single one with a
    // flood to the entire room.
    match reach {
        Reach::Neighbors => {
            if session
                .last_neighbor_announce
                .is_some_and(|t| now.saturating_duration_since(t) < NEIGHBOR_ANNOUNCE_DEBOUNCE)
            {
                return;
            }
            session.last_neighbor_announce = Some(now);
        }
        // Both flood the room, so both share one debounce. That is what caps
        // the reply storm when thirty clients greet each other at once.
        Reach::Everyone | Reach::Hello => {
            if session
                .last_broadcast_announce
                .is_some_and(|t| now.saturating_duration_since(t) < BROADCAST_ANNOUNCE_DEBOUNCE)
            {
                // Deferred, not dropped. This announcement is usually the
                // answer to somebody's `Hello`, and throwing it away left
                // that newcomer to wait out a full heartbeat before it even
                // learned we exist - which is what made a room look empty
                // for twenty seconds to someone who had in fact already
                // connected. The loop sends it once the debounce is up.
                session.announce_pending = true;
                return;
            }
            session.announce_pending = false;
            session.last_broadcast_announce = Some(now);
        }
        Reach::Leaving => {}
    }

    let kind = match reach {
        Reach::Leaving => WireKind::Leave,
        Reach::Hello => WireKind::Hello,
        _ => WireKind::Announce,
    };
    let Ok(bytes) = encode_message(
        &topic_id,
        secret_key,
        &session.profile,
        session.send_session,
        // Presence carries our high-water mark, so a peer missing our last
        // message finds out within a heartbeat.
        session.send_seq,
        kind,
    ) else {
        return;
    };
    if let Some(ledger) = session.ledger()
        && !matches!(reach, Reach::Leaving)
    {
        let profile = &session.profile;
        ledger.record_own(
            &topic_id,
            now_millis(),
            (profile.nickname.clone(), profile.nick_color, profile.role.clone()),
            matches!(reach, Reach::Hello),
            &bytes,
        );
    }
    match reach {
        Reach::Neighbors => {
            let _ = sender.broadcast_neighbors(bytes.into()).await;
        }
        _ => {
            let _ = sender.broadcast(bytes.into()).await;
        }
    }
    if session.hidden_due && matches!(reach, Reach::Everyone | Reach::Hello) {
        session.hidden_due = false;
        let nickname = sanitize_line(&session.profile.hidden_nick, MAX_NICKNAME_CHARS);
        if !nickname.is_empty() || session.hidden_known {
            session.hidden_known = !nickname.is_empty();
            say(session, secret_key, WireKind::HiddenNick { nickname }).await;
        }
    }
}

/// Floods one message that is not part of the chat stream.
async fn say(session: &Session, secret_key: &SecretKey, kind: WireKind) {
    let Some((_, sender, topic_id, _)) = session.handles() else { return };
    let encoded = encode_message(&topic_id, secret_key, &session.profile, session.send_session, session.send_seq, kind);
    if let Ok(bytes) = encoded {
        let _ = sender.broadcast(bytes.into()).await;
    }
}

/// Takes in what the root allows in the current room, if it is news and really
/// the root's. Says whether it was.
fn hear_policy(
    evt_tx: &mpsc::Sender<NetEvent>,
    notify: &Notify,
    session: &mut Session,
    policy: &Policy,
) -> bool {
    let Some(topic) = session.topic.as_ref().map(|t| t.topic_id) else { return false };
    let known = session.policies.get(&topic).map_or(0, |p| p.issued);
    if policy.issued <= known || !admin::verify_policy(&topic, policy, now_millis()) {
        return false;
    }
    session.policies.insert(topic, policy.clone());
    emit(
        evt_tx,
        notify,
        NetEvent::PolicyHeard {
            topic: HEXLOWER.encode(topic.as_bytes()),
            policy: serde_json::to_string(policy).unwrap_or_default(),
        },
    );
    emit(evt_tx, notify, NetEvent::PhotosAllowed(policy.photos));
    true
}

/// Chases chat messages that never arrived, and writes off the ones nobody
/// is going to supply.
///
/// gossip is best-effort. Without this, a message lost while the broadcast
/// tree reshaped was simply never seen by that one person, with nothing in
/// the room to indicate it had happened.
async fn run_repairs(
    evt_tx: &mpsc::Sender<NetEvent>,
    notify: &Notify,
    session: &mut Session,
    secret_key: &SecretKey,
) {
    let now = Instant::now();

    if session.policy_due.is_some_and(|due| due <= now) {
        session.policy_due = None;
        let policy = session.topic.as_ref().and_then(|t| session.policies.get(&t.topic_id)).cloned();
        if let Some(policy) = policy {
            say(session, secret_key, WireKind::Policy { policy }).await;
        }
    }

    for (author, count) in session.delivery.abandon_stale(now) {
        let label = session.peers.label(&author);
        let notice = if count == 1 {
            tr!("A message from {label} never arrived.", "Сообщение от {label} не дошло.", "Повідомлення від {label} не дійшло.", "Jedna poruka od {label} nije stigla.")
        } else {
            tr!("{count} messages from {label} never arrived.",
                "Не дошли сообщения от {label}: {count}.",
                "Не дійшли повідомлення від {label}: {count}.",
                "Nisu stigle poruke od {label}: {count}.")
        };
        emit(evt_tx, notify, NetEvent::SystemMessage(notice));
    }

    let due = session.delivery.due_repairs(now);
    if due.is_empty() {
        return;
    }
    let Some((_, sender, topic_id, _)) = session.handles() else { return };
    for (author, author_session, seq) in due {
        let request = WireKind::Resend {
            author: author.to_string(),
            session: author_session,
            seq,
        };
        let Ok(bytes) = encode_message(
            &topic_id,
            secret_key,
            &session.profile,
            session.send_session,
            0,
            request,
        ) else {
            continue;
        };
        trace(|| format!("asking {} for message {seq}", short_id(&author.to_string())));
        let _ = sender.broadcast(bytes.into()).await;
    }
}

/// One finished rendezvous lookup, tagged with the room it was made for: an
/// answer that arrives after the user has moved on must not be dialled into
/// the room they moved to.
struct RoomLookup {
    room: String,
    peers: Vec<PublicKey>,
    /// Whether the lookup actually got an answer out of the pkarr relay.
    ///
    /// An empty answer and no answer at all look the same in `peers` but mean
    /// opposite things: "the room has no record yet, so publish one" versus
    /// "we still do not know, so touch nothing".
    answered: bool,
}

/// Looks the room's rendezvous record up in the background and posts the
/// answer back to the network loop.
///
/// This used to be awaited inline in the loop, which meant one slow request
/// to the pkarr relay froze everything the loop does: inbound messages were
/// not delivered, the participant list and the status line stopped updating,
/// and a typed message sat in the command channel unsent - the window simply
/// looked dead, and on a network where the request hung rather than failed it
/// stayed that way. The loop now only receives the answer, and a lookup that
/// outlives [`ROOM_LOOKUP_TIMEOUT`] is dropped and retried on the next tick.
fn spawn_room_lookup(
    endpoint: Endpoint,
    room: String,
    out: tokio_mpsc::UnboundedSender<RoomLookup>,
) {
    tokio::spawn(async move {
        let (peers, answered) =
            match tokio::time::timeout(ROOM_LOOKUP_TIMEOUT, resolve_room_peers(&endpoint, &room))
                .await
            {
                Ok(peers) => (peers, true),
                Err(_) => {
                    trace(|| format!("room {room} lookup timed out"));
                    (Vec::new(), false)
                }
            };
        // Reported even when empty: this is also how the loop learns that no
        // lookup is outstanding any more.
        let _ = out.send(RoomLookup { room, peers, answered });
    });
}

/// Asks where the room is, and advertises it if it is our turn.
///
/// The dialling happens in [`dial_room_peers`] once the answer comes back, so
/// nothing here waits on the network.
fn run_bootstrap(session: &mut Session) {
    let Some((endpoint, _, _, room)) = session.handles() else { return };
    if !session.lookup_in_flight {
        session.lookup_in_flight = true;
        spawn_room_lookup(endpoint, room, session.lookup_tx.clone());
    }
    session.refresh_rendezvous();
}

/// Dials what the rendezvous record named, plus - while the overlay is thin -
/// peers we know are in the room but have no link to.
///
/// Note "have no link to", not "have not heard of": HyParView drops a random
/// neighbour when its active view is full, so a client whose join landed on a
/// busy bootstrap peer gets evicted moments later. Skipping ids merely
/// because we had heard of them left such a client stuck on a single
/// neighbour indefinitely, since the record never named anyone new.
fn dial_room_peers(session: &mut Session, from_record: Vec<PublicKey>) {
    let Some(own) = session.node.as_ref().map(|n| n.endpoint.node_id()) else { return };
    let mut targets: Vec<NodeId> = from_record
        .into_iter()
        .filter(|id| *id != own && !session.peers.is_neighbor(id))
        .collect();

    // This is what actually densifies a swarm that everyone joined through
    // the same two or three nodes.
    if session.peers.neighbor_count() < DESIRED_NEIGHBORS {
        let mut candidates = session.peers.non_neighbors();
        // Shuffled, so thirty clients do not all pile onto the same peer.
        candidates.shuffle(&mut rand::thread_rng());
        for id in candidates {
            if targets.len() >= MAX_DIAL_BATCH {
                break;
            }
            if !targets.contains(&id) {
                targets.push(id);
            }
        }
    }
    targets.truncate(MAX_DIAL_BATCH);
    trace(|| {
        format!(
            "bootstrap: {} neighbour(s), {} known, dialling {}",
            session.peers.neighbor_count(),
            session.peers.len(),
            targets.len()
        )
    });
    if targets.is_empty() {
        return;
    }
    let Some(sender) = session.topic.as_ref().map(|t| t.sender.clone()) else { return };
    // Handed off rather than awaited: a join request waits on the gossip
    // actor, which at this exact moment is busy dialling, and the loop has
    // other work to get on with.
    tokio::spawn(async move {
        let _ = sender.join_peers(targets).await;
    });
}

/// Binds the endpoint and, if there is a room to be in, joins it.
///
/// `room` is `None` on first launch and after the user leaves a group: the
/// endpoint comes up either way (so the Peer ID and the relay are ready the
/// moment a group is joined), but no topic is subscribed and no rendezvous
/// record is written, so nothing is sent or received until then.
async fn start_session(
    evt_tx: &mpsc::Sender<NetEvent>,
    notify: &Notify,
    session: &mut Session,
    secret_key: SecretKey,
    room: Option<&str>,
) {
    session.reset_room_state();
    match bind_node(secret_key).await {
        Ok(node) => {
            node.ledger.set_revoked(&session.revoked);
            node.desk.open({
                let (evt_tx, notify) = (evt_tx.clone(), notify.clone());
                Arc::new(move |asked| emit(&evt_tx, &notify, NetEvent::LinkRequested(asked)))
            });
            if let Some(room) = room {
                session.topic = Some(subscribe_topic(&node, room, Vec::new()));
                session.rendezvous = Some(Rendezvous::new(room));
            }
            emit(
                evt_tx,
                notify,
                NetEvent::IdentityReady {
                    node_id: node.node_id.clone(),
                    invite_ticket: room.map(invite_ticket_for_room).unwrap_or_default(),
                    room: room.unwrap_or_default().to_string(),
                },
            );
            session.node = Some(node);
            emit(evt_tx, notify, NetEvent::PhotosAllowed(session.photos_allowed()));
            session.bound_at = Some(Instant::now());
            session.warned_no_relay = false;
            // Advertise ourselves and look for the room straight away, rather
            // than waiting out the first bootstrap tick.
            run_bootstrap(session);
            refresh_status(evt_tx, notify, session);
        }
        Err(err) => {
            publish_status(evt_tx, notify, session, false, &tr!("OFFLINE", "НЕ В СЕТИ", "НЕ В МЕРЕЖІ", "VAN MREŽE"));
            emit(
                evt_tx,
                notify,
                NetEvent::SystemMessage(tr!("Network init error: {err}", "Ошибка запуска сети: {err}", "Помилка запуску мережі: {err}", "Greška pri pokretanju mreže: {err}")),
            );
        }
    }
}

async fn shutdown_session(session: &mut Session) {
    session.topic = None;
    session.rendezvous = None;
    if let Some(node) = session.node.take() {
        let _ = node.router.shutdown().await;
        node.endpoint.close().await;
    }
}

async fn handle_command(
    evt_tx: &mpsc::Sender<NetEvent>,
    notify: &Notify,
    session: &mut Session,
    secret_key: &mut SecretKey,
    cmd: NetCommand,
) {
    match cmd {
        // Handled by the caller, which stops the loop.
        NetCommand::Shutdown => {}
        NetCommand::RestartIdentity {
            secret_key_hex,
            room,
            profile,
        } => {
            session.profile = profile;
            let Some(key) = secret_key_from_hex(&secret_key_hex) else {
                emit(
                    evt_tx,
                    notify,
                    NetEvent::SystemMessage(tr!("Could not apply that identity key.", "Не удалось применить этот ключ.", "Не вдалося застосувати цей ключ.", "Taj ključ nije moguće primeniti.").into()),
                );
                return;
            };
            publish_status(evt_tx, notify, session, false, &tr!("SWITCHING ID...", "СМЕНА ID...", "ЗМІНА ID...", "MENJAMO ID..."));
            announce(session, secret_key, Reach::Leaving).await;
            shutdown_session(session).await;
            *secret_key = key.clone();
            // An appointment is made out to a node id, so changing the node
            // id gives it up: carrying on with it would only produce orders
            // everybody refuses. Being appointed again under the new Peer ID
            // is the way back.
            if session
                .admin_cert
                .as_ref()
                .is_some_and(|cert| cert.key != key.public().to_string())
            {
                session.admin_cert = None;
                emit(
                    evt_tx,
                    notify,
                    NetEvent::AdminRightsChanged {
                        is_admin: admin::is_root(),
                        cert: None,
                    },
                );
                emit(
                    evt_tx,
                    notify,
                    NetEvent::SystemMessage(
                        tr!("Your administrator appointment was made out to your previous                          Peer ID, so it no longer applies.",
                            "Вы были назначены администратором под прежним Peer ID, это назначение больше не действует.",
                            "Вас призначили адміністратором під попереднім Peer ID, це призначення більше не діє.",
                            "Administratorska prava su glasila na vaš prethodni Peer ID, pa više ne važe.")
                            .into(),
                    ),
                );
            }
            // The identity changes, the room does not - including when that
            // room is no room at all.
            let room = room_or_none(Some(&room));
            start_session(evt_tx, notify, session, key, room.as_deref()).await;
        }
        NetCommand::SwitchRoom { room, profile } => {
            session.profile = profile;
            // An empty name is not a room to switch to; leaving is its own
            // command, so that a stray empty name cannot drop the user out
            // of the group they are in.
            let Some(room) = room_or_none(Some(&room)) else { return };
            if session.node.is_none() {
                emit(evt_tx, notify, NetEvent::SystemMessage(tr!("Node is offline", "Нет подключения к сети", "Немає підключення до мережі", "Nema veze sa mrežom").into()));
                return;
            }
            if session
                .topic
                .as_ref()
                .is_some_and(|t| room_key(&t.room) == room_key(&room))
            {
                return;
            }
            join_room(evt_tx, notify, session, secret_key, &room, Vec::new()).await;
        }
        NetCommand::LeaveRoom { profile } => {
            session.profile = profile;
            if session.topic.is_none() {
                return;
            }
            leave_room(evt_tx, notify, session, secret_key).await;
        }
        NetCommand::ConnectTarget { target, profile } => {
            session.profile = profile;
            handle_connect_target(evt_tx, notify, session, secret_key, &target).await;
        }
        NetCommand::SendMessage { profile, text, mid } => {
            session.profile = profile;
            let text = sanitize_line(&text, MAX_TEXT_CHARS);
            if text.is_empty() {
                return;
            }
            // The UI refuses a message while the user is timed out and says
            // so properly; this is the backstop, and the only one that still
            // applies if that check is gone.
            let own = secret_key.public();
            if session.is_muted(&own) {
                emit(
                    evt_tx,
                    notify,
                    NetEvent::SystemMessage(
                        tr!("You are timed out - the message was not sent.",
                            "У вас тайм-аут, сообщение не отправлено.",
                            "У вас тайм-аут, повідомлення не надіслано.",
                            "Imate tajm-aut, poruka nije poslata.").into(),
                    ),
                );
                return;
            }
            let Some((_, sender, topic_id, _)) = session.handles() else {
                emit(
                    evt_tx,
                    notify,
                    NetEvent::SystemMessage(
                        tr!("You are not in a group - the message was not sent.",
                            "Вы не в группе, сообщение не отправлено.",
                            "Ви не в групі, повідомлення не надіслано.",
                            "Niste u grupi, poruka nije poslata.").into(),
                    ),
                );
                return;
            };
            if PhotoRef::parse(&text).is_some() && !session.photos_allowed() {
                emit(
                    evt_tx,
                    notify,
                    NetEvent::SystemMessage(tr!("Photos are not allowed in this group.",
                        "В этой группе фото отправлять нельзя.",
                        "У цій групі фото надсилати не можна.",
                        "U ovoj grupi slanje fotografija nije dozvoljeno.")),
                );
                return;
            }
            session.send_seq += 1;
            let seq = session.send_seq;
            match encode_message(
                &topic_id,
                secret_key,
                &session.profile,
                session.send_session,
                seq,
                WireKind::Chat { text, mid: mid.clone() },
            ) {
                Ok(bytes) => {
                    if let Some(ledger) = session.ledger() {
                        ledger.record(&topic_id, now_millis(), Some(&mid), &bytes);
                    }
                    // Kept verbatim: a repair must replay these exact bytes,
                    // since re-signing would change the gossip message id and
                    // defeat every peer's de-duplication.
                    session.sent.remember(seq, bytes.clone());
                    if let Err(err) = sender.broadcast(bytes.into()).await {
                        emit(
                            evt_tx,
                            notify,
                            NetEvent::SystemMessage(tr!("Broadcast error: {err}", "Ошибка отправки: {err}", "Помилка надсилання: {err}", "Greška pri slanju: {err}")),
                        );
                    }
                }
                Err(err) => emit(
                    evt_tx,
                    notify,
                    NetEvent::SystemMessage(tr!("Could not send: {err}", "Не удалось отправить: {err}", "Не вдалося надіслати: {err}", "Slanje nije uspelo: {err}")),
                ),
            }
        }
        NetCommand::RestoreTimeouts { mutes } => {
            let now = Instant::now();
            for (id, left) in mutes {
                let Ok(peer) = PublicKey::from_str(&id) else { continue };
                let until = left.map(|secs| now + Duration::from_secs(secs).min(MAX_TIMEOUT));
                session.mutes.insert(peer, until);
            }
        }
        NetCommand::RestoreAdminState { cert, revoked } => {
            session.admin_cert = cert
                .as_deref()
                .and_then(admin::decode_cert)
                // Hand-editing the config is not a way to appoint yourself:
                // the root's signature over it is checked here exactly as it
                // is checked on the wire.
                .filter(|cert| {
                    admin::verify_cert(cert, now_millis())
                        && cert.key == secret_key.public().to_string()
                });
            for id in revoked {
                if let Ok(key) = PublicKey::from_str(&id) {
                    session.revoked.insert(key);
                }
            }
            if let Some(ledger) = session.ledger() {
                ledger.set_revoked(&session.revoked);
            }
            emit(
                evt_tx,
                notify,
                NetEvent::AdminRightsChanged {
                    is_admin: admin::is_root() || session.admin_cert.is_some(),
                    cert: session.admin_cert.clone(),
                },
            );
        }
        NetCommand::AdminOrder { profile, action } => {
            session.profile = profile;
            send_admin_order(evt_tx, notify, session, secret_key, action).await;
        }
        NetCommand::OfferPhoto { bytes } => {
            if let Some(node) = &session.node {
                node.photos.add(bytes);
            }
        }
        NetCommand::FetchPhoto { photo } => fetch_photo(evt_tx, notify, session, photo, None),
        NetCommand::AllowPhotos { allowed } => {
            let Some(topic) = session.topic.as_ref().map(|t| t.topic_id) else { return };
            let Some(policy) = admin::issue_policy(&topic, allowed, now_millis()) else {
                emit(
                    evt_tx,
                    notify,
                    NetEvent::SystemMessage(tr!("Only the root administrator can allow photos.",
                        "Разрешать фото может только главный администратор (root).",
                        "Дозволяти фото може лише головний адміністратор (root).",
                        "Samo glavni administrator (root) može da dozvoli fotografije.")),
                );
                return;
            };
            hear_policy(evt_tx, notify, session, &policy);
            say(session, secret_key, WireKind::Policy { policy }).await;
        }
        NetCommand::RestorePolicies { policies } => {
            for (topic, policy) in policies {
                let topic = HEXLOWER_PERMISSIVE
                    .decode(topic.as_bytes())
                    .ok()
                    .and_then(|bytes| <[u8; 32]>::try_from(bytes.as_slice()).ok())
                    .map(TopicId::from_bytes);
                let (Some(topic), Ok(policy)) = (topic, serde_json::from_str::<Policy>(&policy)) else { continue };
                if admin::verify_policy(&topic, &policy, now_millis()) {
                    session.policies.insert(topic, policy);
                }
            }
            emit(evt_tx, notify, NetEvent::PhotosAllowed(session.photos_allowed()));
        }
        NetCommand::AcceptLink { site } => {
            let Some(node) = &session.node else { return };
            let name = sanitize_line(&session.profile.nickname, MAX_NICKNAME_CHARS);
            let own = secret_key.public().to_string();
            // The root carries no certificate, so it writes itself one: that is
            // how its site proves whose it is.
            let cert = admin::issue_cert(&own, &name, LINK_CERT_LIFETIME, now_millis())
                .or_else(|| session.admin_cert.clone());
            node.desk.answer(Answer::Accepted { name, link: Link::sign(secret_key, &site), cert });
        }
        NetCommand::RefuseLink { not_admin } => {
            if let Some(node) = &session.node {
                node.desk.answer(if not_admin { Answer::NotAdmin } else { Answer::Declined });
            }
        }
        NetCommand::Announce { profile } => {
            session.hidden_due |= session.profile.hidden_nick != profile.hidden_nick;
            session.profile = profile;
            // A profile edit should reach everyone promptly, so skip the
            // heartbeat debounce for it.
            session.last_broadcast_announce = None;
            announce(session, secret_key, Reach::Everyone).await;
        }
    }
}

/// Longest timeout honoured, so a number typed (or forged) out of all
/// proportion cannot overflow the deadline it is turned into. Anything this
/// long is "until it is lifted" in every practical sense.
const MAX_TIMEOUT: Duration = Duration::from_secs(365 * 24 * 60 * 60);

/// Signs an administrative order, sends it to the group, and carries it out
/// here as well.
///
/// The local half is not an optimisation: a client ignores messages from
/// itself (they come back round the gossip overlay), so an admin would
/// otherwise be the one person in the room who does not see their own order
/// take effect.
async fn send_admin_order(
    evt_tx: &mpsc::Sender<NetEvent>,
    notify: &Notify,
    session: &mut Session,
    secret_key: &SecretKey,
    action: AdminAction,
) {
    let Some((_, sender, topic_id, _)) = session.handles() else {
        emit(
            evt_tx,
            notify,
            NetEvent::SystemMessage(tr!("You are not in a group - the order was not given.",
                "Вы не в группе, команда не отправлена.",
                "Ви не в групі, команду не надіслано.",
                "Niste u grupi, komanda nije poslata.").into()),
        );
        return;
    };
    // The order's own signature covers the moment it was given, so the
    // envelope has to declare that same moment (see `encode_message_at`).
    let ts = now_millis();

    // The root signs for itself; anyone else signs with the node key their
    // certificate names, and sends the certificate along so the chain can be
    // walked at the other end.
    let (cert, sig) = match admin::sign_as_root(&topic_id, ts, &action) {
        Some(sig) => (None, sig),
        None => {
            // A certificate that has run out since it was stored is no
            // authority, and the panel it still shows is stale - so say so
            // and put the client back where it belongs.
            let valid = session
                .admin_cert
                .as_ref()
                .is_some_and(|cert| admin::verify_cert(cert, ts));
            if !valid {
                if session.admin_cert.take().is_some() {
                    emit(
                        evt_tx,
                        notify,
                        NetEvent::AdminRightsChanged { is_admin: false, cert: None },
                    );
                }
                emit(
                    evt_tx,
                    notify,
                    NetEvent::SystemMessage(
                        tr!("You are not an administrator - the order was not given.",
                            "Вы не администратор, команда не отправлена.",
                            "Ви не адміністратор, команду не надіслано.",
                            "Niste administrator, komanda nije poslata.").into(),
                    ),
                );
                return;
            }
            if action.requires_root() {
                emit(
                    evt_tx,
                    notify,
                    NetEvent::SystemMessage(
                        tr!("Only the root administrator can appoint or remove administrators.",
                            "Назначать и снимать администраторов может только главный администратор (root).",
                            "Призначати й знімати адміністраторів може лише головний адміністратор (root).",
                            "Samo glavni administrator (root) može da postavlja i uklanja administratore.")
                            .into(),
                    ),
                );
                return;
            }
            let cert = session.admin_cert.clone();
            let sig = admin::sign_as_delegate(secret_key, &topic_id, ts, &action);
            (cert, sig)
        }
    };
    match encode_message_at(
        &topic_id,
        secret_key,
        &session.profile,
        session.send_session,
        // An order is not part of the chat stream, so it carries the
        // high-water mark the way presence does rather than a number of its
        // own: nobody must come looking for a "missing" message because of it.
        session.send_seq,
        WireKind::Admin {
            action: action.clone(),
            cert,
            sig,
        },
        ts,
    ) {
        Ok(bytes) => {
            if let Some(ledger) = session.ledger() {
                ledger.record(&topic_id, ts, None, &bytes);
            }
            if let Err(err) = sender.broadcast(bytes.into()).await {
                emit(
                    evt_tx,
                    notify,
                    NetEvent::SystemMessage(tr!("The order was not sent: {err}", "Команда не отправлена: {err}", "Команду не надіслано: {err}", "Komanda nije poslata: {err}")),
                );
                return;
            }
        }
        Err(err) => {
            emit(
                evt_tx,
                notify,
                NetEvent::SystemMessage(tr!("The order was not sent: {err}", "Команда не отправлена: {err}", "Команду не надіслано: {err}", "Komanda nije poslata: {err}")),
            );
            return;
        }
    }
    apply_admin_order(evt_tx, notify, session, secret_key.public(), &action);
}

/// Carries out an order whose admin signature has already been checked:
/// records a timeout or lifts one, and hands the rest to the UI.
fn apply_admin_order(
    evt_tx: &mpsc::Sender<NetEvent>,
    notify: &Notify,
    session: &mut Session,
    own: PublicKey,
    action: &AdminAction,
) {
    let mut targets_me = false;
    let mut target_label = String::new();

    if let Some(target) = action.target() {
        // Already known to parse - `admin_action_is_sane` would have thrown
        // the message away otherwise - but this runs on orders we gave
        // ourselves too, so it is checked rather than unwrapped.
        let Ok(target) = PublicKey::from_str(target) else { return };
        targets_me = target == own;
        target_label = session.peers.label(&target);
        match action {
            AdminAction::Timeout { seconds, .. } => {
                let until = (*seconds != admin::TIMEOUT_UNTIL_LIFTED).then(|| {
                    Instant::now() + Duration::from_secs(*seconds).min(MAX_TIMEOUT)
                });
                session.mutes.insert(target, until);
            }
            AdminAction::ClearTimeout { .. } => {
                session.mutes.remove(&target);
            }
            AdminAction::GrantAdmin { cert } => {
                // An appointment undoes an earlier revocation of the same
                // key: being appointed again is the way back.
                session.revoked.remove(&target);
                if targets_me {
                    session.admin_cert = Some(cert.clone());
                    emit(
                        evt_tx,
                        notify,
                        NetEvent::AdminRightsChanged {
                            is_admin: true,
                            cert: Some(cert.clone()),
                        },
                    );
                }
            }
            AdminAction::RevokeAdmin { .. } => {
                // Remembered even for a key this client has never heard an
                // order from: the revocation has to outlive the certificate
                // it cancels, and arrives while the holder may be silent.
                session.revoked.insert(target);
                if targets_me {
                    session.admin_cert = None;
                    emit(
                        evt_tx,
                        notify,
                        NetEvent::AdminRightsChanged {
                            // The root cannot be revoked: its authority is
                            // the key in the binary, not a record anyone
                            // keeps. An order saying otherwise changes
                            // nothing about what it can still sign.
                            is_admin: admin::is_root(),
                            cert: None,
                        },
                    );
                }
            }
            _ => {}
        }
    }
    if let Some(ledger) = session.ledger() {
        match action {
            AdminAction::DeleteMessage { mid } => {
                if let Some(topic) = &session.topic {
                    ledger.forget(&topic.topic_id, mid);
                }
            }
            AdminAction::GrantAdmin { .. } | AdminAction::RevokeAdmin { .. } => {
                ledger.set_revoked(&session.revoked);
            }
            _ => {}
        }
    }

    emit(
        evt_tx,
        notify,
        NetEvent::AdminApplied {
            action: action.clone(),
            targets_me,
            target_label,
        },
    );
}

/// Leaves the current room without joining another one.
///
/// The endpoint stays up: the Peer ID, the relay and anything the user pastes
/// into "Connect" all keep working, there is simply no room to talk in until
/// one is joined.
async fn leave_room(
    evt_tx: &mpsc::Sender<NetEvent>,
    notify: &Notify,
    session: &mut Session,
    secret_key: &SecretKey,
) {
    // Said goodbye before the subscription goes, so the room drops us
    // straight away rather than waiting for the prune timer.
    announce(session, secret_key, Reach::Leaving).await;
    session.topic = None;
    session.rendezvous = None;
    session.reset_room_state();
    emit(evt_tx, notify, NetEvent::RoomLeft);
    refresh_status(evt_tx, notify, session);
}

/// Leaves the current room and joins `room`, keeping the same endpoint.
async fn join_room(
    evt_tx: &mpsc::Sender<NetEvent>,
    notify: &Notify,
    session: &mut Session,
    secret_key: &SecretKey,
    room: &str,
    bootstrap: Vec<NodeId>,
) {
    announce(session, secret_key, Reach::Leaving).await;
    session.topic = None;
    session.reset_room_state();

    let Some(node) = session.node.as_ref() else { return };
    session.topic = Some(subscribe_topic(node, room, bootstrap));
    session.rendezvous = Some(Rendezvous::new(room));
    emit(
        evt_tx,
        notify,
        NetEvent::RoomSwitched {
            room: room.to_string(),
            invite_ticket: invite_ticket_for_room(room),
        },
    );
    emit(evt_tx, notify, NetEvent::PhotosAllowed(session.photos_allowed()));
    run_bootstrap(session);
    // Out of "NO GROUP" straight away, rather than at whatever the next
    // heartbeat or peer event happens to be.
    refresh_status(evt_tx, notify, session);
}

async fn handle_connect_target(
    evt_tx: &mpsc::Sender<NetEvent>,
    notify: &Notify,
    session: &mut Session,
    secret_key: &SecretKey,
    target: &str,
) {
    let trimmed = target.trim();
    if trimmed.is_empty() {
        return;
    }
    let Some(node) = session.node.as_ref() else {
        emit(evt_tx, notify, NetEvent::SystemMessage(tr!("Node is offline", "Нет подключения к сети", "Немає підключення до мережі", "Nema veze sa mrežom").into()));
        return;
    };
    let endpoint = node.endpoint.clone();
    let own = endpoint.node_id();

    match Ticket::decode(trimmed) {
        Ok(ticket) => {
            let peer_ids: Vec<NodeId> = ticket
                .peers
                .iter()
                .map(|addr| addr.node_id)
                .filter(|id| *id != own)
                .collect();
            for addr in ticket.peers {
                if addr.node_id != own {
                    let _ = endpoint.add_node_addr(addr);
                }
            }

            let same_room = session
                .topic
                .as_ref()
                .is_some_and(|t| room_key(&t.room) == room_key(&ticket.room));

            if same_room {
                if let Some((_, sender, _, _)) = session.handles() {
                    let _ = sender.join_peers(peer_ids).await;
                }
                emit(
                    evt_tx,
                    notify,
                    NetEvent::SystemMessage(tr!("Already in room '{}'.", "Вы уже в группе «{}».", "Ви вже в групі «{}».", "Već ste u grupi „{}”.", ticket.room)),
                );
                run_bootstrap(session);
                return;
            }

            join_room(evt_tx, notify, session, secret_key, &ticket.room, peer_ids).await;
            emit(
                evt_tx,
                notify,
                NetEvent::SystemMessage(tr!(
                    "Joined room '{}' via invite ticket.", "Вы вошли в группу «{}» по приглашению.", "Ви увійшли до групи «{}» за запрошенням.", "Ušli ste u grupu „{}” preko pozivnice.",
                    ticket.room
                )),
            );
        }
        Err(ticket_err) => match NodeId::from_str(trimmed) {
            Ok(peer_id) => {
                if peer_id == own {
                    emit(
                        evt_tx,
                        notify,
                        NetEvent::SystemMessage(tr!("That is your own Peer ID.", "Это ваш собственный Peer ID.", "Це ваш власний Peer ID.", "To je vaš Peer ID.").into()),
                    );
                    return;
                }
                let Some((_, sender, _, _)) = session.handles() else {
                    // A bare Peer ID says nothing about which room to meet
                    // in, so there is nothing to join it into yet.
                    emit(
                        evt_tx,
                        notify,
                        NetEvent::SystemMessage(
                            tr!("Join a group first, or paste an invite code instead - a Peer ID \
                             on its own does not say which group to meet in.",
                                "Сначала войдите в группу или вставьте код приглашения: по одному Peer ID непонятно, в какой группе встречаться.",
                                "Спершу увійдіть до групи або вставте код запрошення: за самим Peer ID незрозуміло, у якій групі зустрічатися.",
                                "Prvo uđite u grupu ili nalepite kod pozivnice: sam Peer ID ne govori u kojoj grupi da se nađete.")
                                .into(),
                        ),
                    );
                    return;
                };
                match sender.join_peers(vec![peer_id]).await {
                    Ok(()) => emit(
                        evt_tx,
                        notify,
                        NetEvent::SystemMessage(tr!(
                            "Connecting to peer {}...", "Подключаемся к {}...", "Підключаємося до {}...", "Povezujemo se sa {}...",
                            short_id(&peer_id.to_string())
                        )),
                    ),
                    Err(err) => emit(
                        evt_tx,
                        notify,
                        NetEvent::SystemMessage(tr!("Connect error: {err}", "Ошибка подключения: {err}", "Помилка підключення: {err}", "Greška pri povezivanju: {err}")),
                    ),
                }
            }
            Err(_) => emit(
                evt_tx,
                notify,
                NetEvent::SystemMessage(tr!(
                    "Not a Peer ID or invite ticket ({ticket_err}). Paste a NodeId or a p2pchat:... code.",
                        "Это не Peer ID и не приглашение ({ticket_err}). Вставьте NodeId или код вида p2pchat:...",
                        "Це не Peer ID і не запрошення ({ticket_err}). Вставте NodeId або код на кшталт p2pchat:...",
                        "Ovo nije ni Peer ID ni kod pozivnice ({ticket_err}). Nalepite Peer ID ili kod p2pchat:..."
                )),
            ),
        },
    }
}

async fn handle_gossip(
    evt_tx: &mpsc::Sender<NetEvent>,
    notify: &Notify,
    session: &mut Session,
    secret_key: &SecretKey,
    event: Event,
) {
    let now = Instant::now();
    let own = secret_key.public();
    let Some(topic_id) = session.topic.as_ref().map(|t| t.topic_id) else { return };

    match event {
        Event::Gossip(GossipEvent::Joined(peers)) => {
            for peer in peers {
                if peer != own {
                    session.peers.set_neighbor(peer, true, now);
                }
            }
            announce(session, secret_key, settling_reach(session)).await;
        }
        Event::Gossip(GossipEvent::NeighborUp(peer)) => {
            if peer != own {
                session.peers.set_neighbor(peer, true, now);
            }
            announce(session, secret_key, settling_reach(session)).await;
        }
        Event::Gossip(GossipEvent::NeighborDown(peer)) => {
            // Losing a direct neighbour says nothing about whether that peer
            // left the room: gossip keeps only a handful of direct links and
            // rotates them. Mark it indirect and let presence decide, instead
            // of announcing a departure that did not happen.
            session.peers.set_neighbor(peer, false, now);
        }
        Event::Gossip(GossipEvent::Received(msg)) => {
            // Order matters. Authenticate first, then charge the author's
            // rate budget, and only then record the digest for replay
            // suppression. Recording first let a peer sending a stream of
            // distinct junk evict real digests from a fixed-size cache, which
            // is exactly the state in which replay protection is wanted.
            let verified = match verify_message(&topic_id, &msg.content) {
                Ok(verified) => verified,
                Err(reason) => {
                    report_rejection(evt_tx, notify, session, reason);
                    return;
                }
            };
            if verified.author == own {
                return;
            }
            if !session.limits.allow(verified.author, now) {
                return;
            }
            if !session.seen.insert(&msg.content) {
                return;
            }

            let ledger = session.ledger().cloned().unwrap_or_default();
            let heard_at = now_millis();
            ledger.timed(&topic_id, verified.author, heard_at as f64 - verified.ts as f64);

            let nickname = (!verified.nickname.is_empty()).then(|| verified.nickname.clone());
            let is_hello = matches!(verified.kind, WireKind::Hello);
            match verified.kind {
                WireKind::Announce | WireKind::Hello => {
                    let was_known = session.peers.contains(&verified.author);
                    let renamed = nickname.is_some()
                        && session.peers.nickname(&verified.author) != nickname.as_deref();
                    // Arrivals and renames, not every heartbeat.
                    if !was_known || renamed {
                        ledger.record(&topic_id, heard_at, None, &msg.content);
                    }
                    session.peers.seen(verified.author, nickname, now);
                    session.delivery.note_high_water(
                        verified.author,
                        verified.session,
                        verified.seq,
                        now,
                    );
                    if !was_known {
                        let label = session.peers.label(&verified.author);
                        emit(
                            evt_tx,
                            notify,
                            NetEvent::SystemMessage(tr!("{label} joined the room", "{label} теперь в группе", "{label} тепер у групі", "{label} ulazi u grupu")),
                        );
                    }
                    // Somebody just arrived and asked who is here. Answer,
                    // subject to the broadcast debounce - which is what keeps
                    // thirty simultaneous arrivals from turning into nine
                    // hundred floods.
                    if is_hello {
                        session.hidden_due = true;
                        if session.policies.contains_key(&topic_id) {
                            let wait = Duration::from_millis(rand::random::<u64>() % 3000);
                            session.policy_due.get_or_insert(now + wait);
                        }
                        announce(session, secret_key, Reach::Everyone).await;
                    }
                }
                WireKind::Leave => {
                    session.delivery.forget(&verified.author);
                    ledger.left(&topic_id, &verified.author);
                    if let Some(state) = session.peers.remove(&verified.author) {
                        ledger.record(&topic_id, heard_at, None, &msg.content);
                        let label = label_for(&verified.author, state.nickname.as_deref());
                        emit(
                            evt_tx,
                            notify,
                            NetEvent::SystemMessage(tr!("{label} left the room", "{label} выходит из группы", "{label} виходить з групи", "{label} izlazi iz grupe")),
                        );
                    }
                }
                WireKind::Chat { text, mid } => {
                    if text.is_empty() {
                        return;
                    }
                    session.peers.seen(verified.author, nickname, now);
                    // Under a timeout, and still talking: a client that had
                    // the check taken out of it. Its presence is still
                    // honoured above - it is in the room - but nothing it
                    // says is shown.
                    if session.is_muted(&verified.author) {
                        return;
                    }
                    // Exact de-duplication, and the point at which a gap in
                    // this author's stream gets noticed.
                    if session.delivery.accept(
                        verified.author,
                        verified.session,
                        verified.seq,
                        now,
                    ) == Delivery::Drop
                    {
                        return;
                    }
                    let photo = PhotoRef::parse(&text);
                    if photo.is_some() && !session.photos_allowed() {
                        // Not allowed here, whatever the sender's build thinks.
                        return;
                    }
                    ledger.record(&topic_id, heard_at, Some(&mid), &msg.content);
                    let author = label_for(&verified.author, Some(&verified.nickname));
                    emit(
                        evt_tx,
                        notify,
                        NetEvent::MessageReceived {
                            author,
                            author_id: verified.author.to_string(),
                            mid,
                            text,
                            visual: PeerVisual {
                                nick_color: verified.nick_color,
                                role: verified.role.clone(),
                            },
                        },
                    );
                    if let Some(photo) = photo {
                        fetch_photo(evt_tx, notify, session, photo, Some(verified.author));
                    }
                }
                WireKind::Resend {
                    author,
                    session: wanted_session,
                    seq,
                } => {
                    session.peers.seen(verified.author, nickname, now);
                    // Only the author can answer, and only for the run the
                    // request names - otherwise a stale request would make us
                    // re-send an unrelated message.
                    if author != own.to_string() || wanted_session != session.send_session {
                        return;
                    }
                    let Some(bytes) = session.sent.get(seq).cloned() else { return };
                    if let Some((_, sender, _, _)) = session.handles() {
                        trace(|| format!("re-sending message {seq} on request"));
                        let _ = sender.broadcast(bytes.into()).await;
                    }
                }
                WireKind::Admin { action, cert, .. } => {
                    // The chain was checked in `verify_message`: the root
                    // signed this, or signed a certificate that was in force
                    // and whose key signed it. What is left is the one thing
                    // a certificate cannot carry - whether it has since been
                    // taken back.
                    session.peers.seen(verified.author, nickname, now);
                    if let Some(cert) = &cert {
                        if cert
                            .public_key()
                            .is_some_and(|key| session.revoked.contains(&key))
                        {
                            return;
                        }
                    }
                    ledger.record(&topic_id, heard_at, None, &msg.content);
                    apply_admin_order(evt_tx, notify, session, own, &action);
                }
                WireKind::HiddenNick { nickname: hidden } => {
                    session.peers.seen(verified.author, nickname, now);
                    emit(
                        evt_tx,
                        notify,
                        NetEvent::HiddenNick { author_id: verified.author.to_string(), nickname: hidden },
                    );
                }
                WireKind::Policy { policy } => {
                    session.peers.seen(verified.author, nickname, now);
                    hear_policy(evt_tx, notify, session, &policy);
                    match session.policies.get(&topic_id) {
                        // Somebody else has said it already.
                        Some(ours) if ours.issued == policy.issued => session.policy_due = None,
                        // They are behind: tell them.
                        Some(ours) if ours.issued > policy.issued => session.policy_due = Some(now),
                        _ => {}
                    }
                }
            }
        }
        Event::Lagged => {
            // The subscription stays alive and resumes once we have drained
            // it; only the skipped messages are lost.
            emit(
                evt_tx,
                notify,
                NetEvent::SystemMessage(tr!("Busy room - some messages were skipped.", "В группе слишком много сообщений, часть пропущена.", "У групі забагато повідомлень, частину пропущено.", "U grupi je previše poruka, neke su preskočene.").into()),
            );
        }
    }
}

/// Fetches a photo in the background: from whoever sent it, or from anybody
/// else in the room.
fn fetch_photo(
    evt_tx: &mpsc::Sender<NetEvent>,
    notify: &Notify,
    session: &Session,
    photo: PhotoRef,
    author: Option<PublicKey>,
) {
    let Some(node) = &session.node else { return };
    let (endpoint, photos) = (node.endpoint.clone(), node.photos.clone());
    let mut providers: Vec<PublicKey> = author.into_iter().collect();
    providers.extend(session.peers.ids().into_iter().filter(|id| Some(*id) != author));
    let (evt_tx, notify) = (evt_tx.clone(), notify.clone());
    tokio::spawn(async move {
        let bytes = photos.fetch(&endpoint, photo.hash, providers).await;
        emit(&evt_tx, &notify, NetEvent::PhotoFetched { hash: photo.hash, bytes });
    });
}

/// Roughly how far off a clock is, in words.
fn approx_offset(millis: u64) -> String {
    let secs = millis / 1000;
    match secs {
        0..=90 => tr!("{secs} seconds", "{secs} с", "{secs} с", "{secs} s"),
        91..=5400 => tr!("{} minutes", "{} мин", "{} хв", "{} min", (secs + 30) / 60),
        _ => tr!("{} hours", "{} ч", "{} год", "{} h", (secs + 1800) / 3600),
    }
}

/// Tells the user about a dropped message when the reason is something only
/// they can fix.
///
/// Both of these used to be silent `return`s, which is the worst possible
/// behaviour for them: the client joins the room, reports itself online, and
/// then ignores every message it receives - so it reads as "it connects but
/// nothing works", with nothing anywhere to say why. Throttled, because the
/// cause applies to every message from the peer in question, not just one.
fn report_rejection(
    evt_tx: &mpsc::Sender<NetEvent>,
    notify: &Notify,
    session: &mut Session,
    reason: Reject,
) {
    let now = Instant::now();
    let due = |last: &Option<Instant>| {
        !last.is_some_and(|t| now.saturating_duration_since(t) < REJECTION_NOTICE_INTERVAL)
    };
    match reason {
        Reject::Invalid => {}
        Reject::Version(theirs) => {
            if !due(&session.last_version_notice) {
                return;
            }
            session.last_version_notice = Some(now);
            emit(
                evt_tx,
                notify,
                NetEvent::SystemMessage(tr!(
                    "Someone in this room runs a different version of the app \
                     (theirs speaks protocol v{theirs}, this one v{PROTOCOL_VERSION}). \
                     You cannot see each other's messages until you both update.",
                        "У кого-то в группе другая версия приложения (у них протокол v{theirs}, у вас v{PROTOCOL_VERSION}). Вы не увидите сообщения друг друга, пока оба не обновитесь.",
                        "У когось у групі інша версія застосунку (у них протокол v{theirs}, у вас v{PROTOCOL_VERSION}). Ви не бачитимете повідомлень одне одного, доки обоє не оновитеся.",
                        "Neko u grupi ima drugu verziju aplikacije (njihov protokol je v{theirs}, vaš v{PROTOCOL_VERSION}). Nećete videti poruke jedno drugog dok oboje ne ažurirate."
                )),
            );
        }
        Reject::Skew(millis) => {
            if !due(&session.last_skew_notice) {
                return;
            }
            session.last_skew_notice = Some(now);
            emit(
                evt_tx,
                notify,
                NetEvent::SystemMessage(tr!(
                    "Ignoring messages from this room: their timestamps are about {} \
                     away from this computer's clock. Check the system date, time and \
                     time zone - until the clock is right, nothing you send will be \
                     accepted either.",
                        "Сообщения из группы не принимаются: их время расходится с часами этого компьютера (примерно {}). Проверьте дату, время и часовой пояс: пока часы неверны, ваши сообщения тоже не примут.",
                        "Повідомлення з групи не приймаються: їхній час розходиться з годинником цього комп'ютера (приблизно {}). Перевірте дату, час і часовий пояс: доки годинник неправильний, ваших повідомлень теж не приймуть.",
                        "Poruke iz grupe se ne primaju: njihovo vreme odstupa od sata ovog računara (oko {}). Proverite datum, vreme i vremensku zonu: dok sat nije tačan, ni vaše poruke neće biti primljene.",
                    approx_offset(millis)
                )),
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Status
// ---------------------------------------------------------------------------

fn publish_status(
    evt_tx: &mpsc::Sender<NetEvent>,
    notify: &Notify,
    session: &mut Session,
    online: bool,
    text: &str,
) {
    if session
        .last_status
        .as_ref()
        .is_some_and(|(o, t)| *o == online && t == text)
    {
        return;
    }
    session.last_status = Some((online, text.to_string()));
    emit(
        evt_tx,
        notify,
        NetEvent::StatusChanged {
            online,
            status_text: text.to_string(),
        },
    );
}

/// Reports what is actually true of the connection.
///
/// The previous build said "ONLINE (INTERNET P2P)" once at startup and never
/// revised it, so a client sitting alone in a room - or one that had lost its
/// relay entirely - still claimed to be online.
fn refresh_status(evt_tx: &mpsc::Sender<NetEvent>, notify: &Notify, session: &mut Session) {
    let Some(node) = session.node.as_ref() else {
        publish_status(evt_tx, notify, session, false, &tr!("OFFLINE", "НЕ В СЕТИ", "НЕ В МЕРЕЖІ", "VAN MREŽE"));
        return;
    };
    // In no group there is nothing to be connected *to*: peer counts and the
    // relay are beside the point until one is joined, and saying "WAITING FOR
    // PEERS" would promise peers that are never coming.
    if session.topic.is_none() {
        publish_status(evt_tx, notify, session, false, &tr!("NO GROUP", "НЕТ ГРУППЫ", "НЕМАЄ ГРУПИ", "NEMA GRUPE"));
        return;
    }
    let has_relay = node.endpoint.home_relay().get().ok().flatten().is_some();
    let neighbors = session.peers.neighbor_count();
    let known = session.peers.len();

    // A relay normally comes up in a second or two. When it does not come up
    // at all - a firewall that only lets TCP 80/443 out, a corporate proxy, a
    // VPN with no UDP - nothing else can work either, and the only thing the
    // old build did about it was say "CONNECTING..." for ever. Say it once,
    // in words that point at the cause.
    if !has_relay
        && !session.warned_no_relay
        && session
            .bound_at
            .is_some_and(|t| t.elapsed() >= RELAY_WARNING_DELAY)
    {
        session.warned_no_relay = true;
        emit(
            evt_tx,
            notify,
            NetEvent::SystemMessage(
                tr!("Still no connection to a relay server. A firewall, VPN or proxy on this \
                 network is probably blocking it - the app needs outbound UDP, and falls \
                 back to HTTPS on port 443.",
                    "Всё ещё нет связи с relay-сервером. Скорее всего, его блокирует файрвол, VPN или прокси: приложению нужен исходящий UDP, а запасной путь — HTTPS на порту 443.",
                    "Досі немає зв'язку з relay-сервером. Найімовірніше, його блокує фаєрвол, VPN або проксі: застосунку потрібен вихідний UDP, а запасний шлях — HTTPS на порту 443.",
                    "Još nema veze sa relay serverom. Verovatno je blokira zaštitni zid, VPN ili proksi: aplikaciji treba odlazni UDP, a kao rezerva HTTPS na portu 443.")
                    .into(),
            ),
        );
    }

    let (online, text) = match (has_relay, neighbors) {
        (false, 0) => (false, tr!("CONNECTING...", "ПОДКЛЮЧЕНИЕ...", "ПІДКЛЮЧЕННЯ...", "POVEZIVANJE...").to_string()),
        (_, 0) => (false, tr!("ONLINE - WAITING FOR PEERS", "В СЕТИ - ЖДЁМ УЧАСТНИКОВ", "У МЕРЕЖІ - ЧЕКАЄМО УЧАСНИКІВ", "NA MREŽI - ČEKAMO UČESNIKE").to_string()),
        (_, n) => (true, tr!("ONLINE - {known} PEER(S), {n} DIRECT", "В СЕТИ - УЧАСТНИКОВ: {known}, НАПРЯМУЮ: {n}", "У МЕРЕЖІ - УЧАСНИКІВ: {known}, НАПРЯМУ: {n}", "NA MREŽI - UČESNIKA: {known}, DIREKTNO: {n}")),
    };
    publish_status(evt_tx, notify, session, online, &text);
}

#[cfg(test)]
mod tests;
