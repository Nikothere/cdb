//! Administrative authority: who may give orders, where that right comes
//! from, and how both are checked.
//!
//! There are two levels, and they are deliberately different in kind.
//!
//! **The root.** One ed25519 key pair. Its public half is compiled into every
//! build ([`ROOT_PUBLIC_KEY_HEX`]); its private half into one binary only,
//! from `admin_key.hex` (see `build.rs`). That binary signs orders directly,
//! and they are obeyed with no further question: root authority never
//! expires, and there is nothing that can revoke it - it is not a record
//! anybody keeps, it is knowledge of a key. That is the owner's permanent
//! administrator.
//!
//! **Delegated administrators.** Anyone else the root appoints, by signing a
//! certificate ([`AdminCert`]) that names their node id and the date it runs
//! out. They sign their orders with the node key they already have, and carry
//! the certificate with each one, so every client can walk the chain:
//!
//! ```text
//! compiled-in root key --verifies--> certificate --names--> the key that signed the order
//! ```
//!
//! Appointing somebody therefore costs nothing but a signature - no rebuild,
//! no key to send, nothing for anyone else to install - and removing them is
//! a matter of letting the certificate lapse, or revoking it outright
//! ([`AdminAction::RevokeAdmin`]).
//!
//! The root key is deliberately not a node identity: a node key changes
//! whenever the user re-seeds their Peer ID, while the root has to outlive
//! that, and must never be handed out with an ordinary admin build.

use std::str::FromStr;
use std::sync::OnceLock;

use data_encoding::BASE32_NOPAD;
use iroh::{PublicKey, SecretKey};
use iroh_base::Signature;
use iroh_gossip::proto::TopicId;
use serde::{Deserialize, Serialize};

/// The root's public key, hex-encoded: the one key every build trusts on
/// sight. Present in every build, root or not.
pub const ROOT_PUBLIC_KEY_HEX: &str =
    "dc9e7ecf7408a859e0aa81e0538e53d4786f32823bf324fd6ea1ac4fb68e3db2";

/// Longest reason accepted on a timeout, on lifting one, or on removing an
/// administrator.
pub const MAX_REASON_CHARS: usize = 200;
/// Longest message id accepted (see `net::new_message_id`).
pub const MAX_MESSAGE_ID_CHARS: usize = 32;
/// Longest name a certificate may carry.
pub const MAX_ADMIN_NAME_CHARS: usize = 32;
/// Longest role tag accepted, in characters. Every tag in [`ROLES`] is well
/// inside it; the limit is what a stranger's claim is held to before
/// anything else is done with it.
pub const MAX_ROLE_CHARS: usize = 8;

/// A rank an administrator can put on somebody: the pill drawn before their
/// nickname in the chat.
///
/// The set is fixed and compiled in, rather than free text, so that a role
/// means the same thing in everyone's client and nobody can write themselves
/// a pill saying whatever they like. A tag this build does not know is
/// treated as no role at all (see [`canonical_role`]), which is what keeps a
/// future addition from drawing a blank badge here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Role {
    /// What goes on the wire, in the config, and on the pill itself.
    pub tag: &'static str,
    /// What it is called in the Admin panel and in the chat line announcing
    /// it.
    pub name: &'static str,
    /// The pill's background, `0xRRGGBB`. The tag on it is always white.
    pub color: u32,
}

impl Role {
    /// The name in the language the user reads. `name` stays the English
    /// one, and neither goes on the wire - the tag does.
    pub fn label(&self) -> String {
        match self.tag {
            "OWNR" => tr!("Owner", "Владелец", "Власник", "Vlasnik"),
            "CWNR" => tr!("Co-owner", "Совладелец", "Співвласник", "Suvlasnik"),
            "DEV" => tr!("Developer", "Разработчик", "Розробник", "Programer"),
            "TECH" => tr!("Technician", "Техник", "Технік", "Tehničar"),
            "SPRV" => tr!("Supervisor", "Куратор", "Куратор", "Supervizor"),
            "GM" => tr!("Game master", "Гейм-мастер", "Гейм-майстер", "Gejm master"),
            "MOD" => tr!("Moderator", "Модератор", "Модератор", "Moderator"),
            "CM" => tr!("Community manager", "Комьюнити-менеджер", "Ком'юніті-менеджер", "Menadžer zajednice"),
            _ => self.name.to_string(),
        }
    }
}

/// Every role there is, highest first - which is the order the Admin panel
/// offers them in.
pub const ROLES: &[Role] = &[
    Role { tag: "OWNR", name: "Owner", color: 0x210567 },
    Role { tag: "CWNR", name: "Co-owner", color: 0x00C8F0 },
    Role { tag: "DEV", name: "Developer", color: 0x00D9FF },
    Role { tag: "TECH", name: "Technician", color: 0x9C27B0 },
    Role { tag: "SPRV", name: "Supervisor", color: 0x4F378A },
    Role { tag: "GM", name: "Game master", color: 0x210567 },
    Role { tag: "MOD", name: "Moderator", color: 0x5C0B0B },
    Role { tag: "CM", name: "Community manager", color: 0x5C0B0B },
];

/// The role `tag` names, or `None` for no role and for a tag this build does
/// not know.
pub fn role(tag: &str) -> Option<&'static Role> {
    ROLES.iter().find(|role| role.tag == tag)
}

/// A role tag as this build will carry it: the tag itself if it names a
/// role, and no role at all otherwise.
///
/// Applied to what a peer claims about itself before it is drawn, so an
/// invented tag shows as nothing rather than as a pill of its own.
pub fn canonical_role(tag: &str) -> String {
    match role(tag) {
        Some(role) => role.tag.to_string(),
        None => String::new(),
    }
}

/// Whether `tag` is a role an order may name: one of [`ROLES`], or the empty
/// tag that takes a role off again.
pub fn is_role_tag(tag: &str) -> bool {
    tag.is_empty() || role(tag).is_some()
}

/// `seconds` on a timeout that lasts until an admin lifts it.
pub const TIMEOUT_UNTIL_LIFTED: u64 = 0;
/// `expires` on a certificate that runs until it is revoked.
pub const CERT_UNTIL_REVOKED: u64 = 0;

/// How far a certificate's start may be in the future before it is refused,
/// in milliseconds. The same slack `net::MAX_CLOCK_SKEW` gives a message:
/// two clocks are never exactly together, and a certificate issued seconds
/// ago must not look like one from the future.
const CERT_CLOCK_SLACK: u64 = 5 * 60 * 1000;

/// The root's statement that somebody is an administrator.
///
/// Public by design - it travels with every order its holder gives, and says
/// nothing that needs keeping secret. What it is worth comes entirely from
/// [`AdminCert::sig`], which only the root key can produce.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdminCert {
    /// Hex node id of the administrator. Their node key is what signs their
    /// orders, so there is no second key for anyone to generate, send or
    /// lose.
    pub key: String,
    /// How they are named in the chat when an order of theirs is carried
    /// out. Fixed at the moment they were appointed, so renaming themselves
    /// afterwards does not rewrite what they did.
    pub name: String,
    /// When it was issued, in milliseconds since the Unix epoch.
    pub issued: u64,
    /// When it runs out, or [`CERT_UNTIL_REVOKED`].
    pub expires: u64,
    /// Base32 ed25519 signature by the root key.
    pub sig: String,
}

impl AdminCert {
    /// Whether this certificate is in force at `at` (Unix milliseconds) -
    /// the dates alone, with no signature checked. See [`verify_cert`] for
    /// the whole of the test.
    pub fn is_current(&self, at: u64) -> bool {
        if self.issued > at.saturating_add(CERT_CLOCK_SLACK) {
            return false;
        }
        self.expires == CERT_UNTIL_REVOKED || self.expires > at
    }

    /// The node id it names, if it is a node id at all.
    pub fn public_key(&self) -> Option<PublicKey> {
        PublicKey::from_str(&self.key).ok()
    }

    /// Within every length this protocol allows. Checked before any
    /// signature work, so a stranger cannot make us hash a megabyte.
    pub fn is_sane(&self) -> bool {
        self.key.len() == 64
            && self.public_key().is_some()
            && self.name.chars().count() <= MAX_ADMIN_NAME_CHARS
            && self.sig.len() <= 128
    }
}

/// One administrative order.
///
/// Carried inside an ordinary gossip message (see `net::WireKind::Admin`),
/// so it travels the room the same way chat does, and is applied by every
/// client that can check its authority - including the client it names,
/// which is what makes a nickname change or a timeout stick at the source.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum AdminAction {
    /// Take one message out of everyone's chat, by its id.
    DeleteMessage { mid: String },
    /// Rename the user whose node id is `target`.
    SetNickname { target: String, nickname: String },
    /// Re-colour the nickname of the user whose node id is `target`.
    SetNickColor { target: String, color: u32 },
    /// Put a role on `target`, or take the one they have off again with an
    /// empty tag (see [`ROLES`]).
    ///
    /// Any administrator may give this order, not only the root: a role is a
    /// label on a nickname, and nothing in the protocol is decided by it.
    SetRole { target: String, role: String },
    /// Change what `target`'s nickname turns into while somebody points at it
    /// (see `net::Profile::hidden_nick`). Empty takes it off.
    SetHiddenNick { target: String, nickname: String },
    /// Have every client that hears this fetch the newest release and restart
    /// into it, without asking. Root only.
    ///
    /// Names no version and no address on purpose: a client goes to where it
    /// always looks and installs only what the root signed (see
    /// `verify_release`), so all this order decides is when.
    ForceUpdate {},
    /// Stop `target` from talking for `seconds`
    /// ([`TIMEOUT_UNTIL_LIFTED`] for "until an admin says otherwise").
    Timeout {
        target: String,
        seconds: u64,
        reason: String,
    },
    /// Let `target` talk again.
    ClearTimeout { target: String, reason: String },
    /// Appoint an administrator, by publishing the certificate the root has
    /// just signed for them. Everyone hears it; the client it names keeps it
    /// and starts showing the Admin panel.
    ///
    /// Root only (see [`AdminAction::requires_root`]): an administrator who
    /// could appoint administrators would make revoking any of them
    /// pointless.
    GrantAdmin { cert: AdminCert },
    /// Take the Admin panel away from `target` before their certificate runs
    /// out. Root only, for the same reason.
    RevokeAdmin { target: String, reason: String },
}

impl AdminAction {
    /// The node id this order is about, if it is about a user rather than a
    /// message.
    pub fn target(&self) -> Option<&str> {
        match self {
            AdminAction::DeleteMessage { .. } | AdminAction::ForceUpdate {} => None,
            AdminAction::GrantAdmin { cert } => Some(&cert.key),
            AdminAction::SetNickname { target, .. }
            | AdminAction::SetNickColor { target, .. }
            | AdminAction::SetRole { target, .. }
            | AdminAction::SetHiddenNick { target, .. }
            | AdminAction::Timeout { target, .. }
            | AdminAction::ClearTimeout { target, .. }
            | AdminAction::RevokeAdmin { target, .. } => Some(target),
        }
    }

    /// Whether only the root may give this order, rather than any
    /// administrator it appointed.
    pub fn requires_root(&self) -> bool {
        matches!(
            self,
            AdminAction::GrantAdmin { .. }
                | AdminAction::RevokeAdmin { .. }
                | AdminAction::ForceUpdate {}
        )
    }
}

/// How long a timeout or an appointment lasts, in words - what the chat line
/// says.
pub fn duration_label(seconds: u64) -> String {
    use crate::i18n::Language;
    match seconds {
        TIMEOUT_UNTIL_LIFTED => tr!("until it is lifted", "до снятия", "до зняття", "dok se ne skine"),
        s if crate::i18n::current() != Language::English => {
            let (n, unit) = match s {
                s if s % 86_400 == 0 => (s / 86_400, 0),
                s if s % 3600 == 0 => (s / 3600, 1),
                s if s % 60 == 0 => (s / 60, 2),
                s => (s, 3),
            };
            let words = match crate::i18n::current() {
                Language::Ukrainian => [
                    ("день", "дні", "днів"),
                    ("година", "години", "годин"),
                    ("хвилина", "хвилини", "хвилин"),
                    ("секунда", "секунди", "секунд"),
                ],
                Language::Serbian => [
                    ("dan", "dana", "dana"),
                    ("sat", "sata", "sati"),
                    ("minut", "minuta", "minuta"),
                    ("sekunda", "sekunde", "sekundi"),
                ],
                _ => [
                    ("день", "дня", "дней"),
                    ("час", "часа", "часов"),
                    ("минута", "минуты", "минут"),
                    ("секунда", "секунды", "секунд"),
                ],
            };
            let (one, few, many) = words[unit];
            format!("{n} {}", crate::i18n::plural(n, one, few, many))
        }
        60 => "1 minute".to_string(),
        3600 => "1 hour".to_string(),
        86_400 => "1 day".to_string(),
        s if s % 86_400 == 0 => format!("{} days", s / 86_400),
        s if s % 3600 == 0 => format!("{} hours", s / 3600),
        s if s % 60 == 0 => format!("{} minutes", s / 60),
        s => format!("{s} seconds"),
    }
}

fn push_field(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
    out.extend_from_slice(bytes);
}

/// The certificate laid out unambiguously, as the root's signature covers it.
fn cert_bytes(cert: &AdminCert) -> Vec<u8> {
    let mut out = Vec::with_capacity(128);
    out.extend_from_slice(b"p2p-chat/admin-cert/v1");
    push_field(&mut out, cert.key.as_bytes());
    push_field(&mut out, cert.name.as_bytes());
    out.extend_from_slice(&cert.issued.to_le_bytes());
    out.extend_from_slice(&cert.expires.to_le_bytes());
    out
}

/// The order laid out unambiguously, as both signatures cover it.
///
/// Built by hand rather than from the serialized JSON, for the same reason
/// the chat envelope's signing input is (see `net::signing_input`):
/// verification must not depend on re-serializing to byte-identical output.
pub fn action_bytes(action: &AdminAction) -> Vec<u8> {
    let mut out = Vec::with_capacity(96);
    match action {
        AdminAction::DeleteMessage { mid } => {
            out.push(0);
            push_field(&mut out, mid.as_bytes());
        }
        AdminAction::SetNickname { target, nickname } => {
            out.push(1);
            push_field(&mut out, target.as_bytes());
            push_field(&mut out, nickname.as_bytes());
        }
        AdminAction::SetNickColor { target, color } => {
            out.push(2);
            push_field(&mut out, target.as_bytes());
            out.extend_from_slice(&color.to_le_bytes());
        }
        AdminAction::Timeout {
            target,
            seconds,
            reason,
        } => {
            out.push(3);
            push_field(&mut out, target.as_bytes());
            out.extend_from_slice(&seconds.to_le_bytes());
            push_field(&mut out, reason.as_bytes());
        }
        AdminAction::ClearTimeout { target, reason } => {
            out.push(4);
            push_field(&mut out, target.as_bytes());
            push_field(&mut out, reason.as_bytes());
        }
        AdminAction::GrantAdmin { cert } => {
            out.push(5);
            push_field(&mut out, &cert_bytes(cert));
            push_field(&mut out, cert.sig.as_bytes());
        }
        AdminAction::RevokeAdmin { target, reason } => {
            out.push(6);
            push_field(&mut out, target.as_bytes());
            push_field(&mut out, reason.as_bytes());
        }
        AdminAction::SetRole { target, role } => {
            out.push(7);
            push_field(&mut out, target.as_bytes());
            push_field(&mut out, role.as_bytes());
        }
        AdminAction::SetHiddenNick { target, nickname } => {
            out.push(8);
            push_field(&mut out, target.as_bytes());
            push_field(&mut out, nickname.as_bytes());
        }
        AdminAction::ForceUpdate {} => out.push(9),
    }
    out
}

/// Everything an order's signature covers.
///
/// The topic is mixed in so an order captured in one group cannot be
/// replayed into another, and the timestamp is the one the carrying envelope
/// declares - which `net::verify_message` has already held to the replay
/// window by the time this is checked.
fn order_bytes(topic: &TopicId, ts: u64, action: &AdminAction) -> Vec<u8> {
    let mut out = Vec::with_capacity(160);
    out.extend_from_slice(b"p2p-chat/admin/v1");
    push_field(&mut out, topic.as_bytes());
    out.extend_from_slice(&ts.to_le_bytes());
    push_field(&mut out, &action_bytes(action));
    out
}

/// A fixed key pair the tests act as the root with.
///
/// The crypto has to be exercised whether or not this checkout holds the
/// real private key - and with the key now opt-in at build time (see
/// `build.rs`), an ordinary `cargo test` holds none. Without this the
/// signature tests would "pass" by returning early, which is the one way a
/// test suite can be worse than no test suite at all.
#[cfg(test)]
const TEST_ROOT_SECRET: [u8; 32] = [42u8; 32];

/// The root's public key, parsed once.
fn root_public_key() -> Option<&'static PublicKey> {
    static KEY: OnceLock<Option<PublicKey>> = OnceLock::new();
    #[cfg(test)]
    return KEY
        .get_or_init(|| Some(SecretKey::from_bytes(&TEST_ROOT_SECRET).public()))
        .as_ref();
    #[cfg(not(test))]
    KEY.get_or_init(|| PublicKey::from_str(ROOT_PUBLIC_KEY_HEX).ok())
        .as_ref()
}

/// The root's private key, if this build was given one.
///
/// `option_env!` rather than a runtime lookup on purpose: the key is part of
/// the binary, so an ordinary build cannot be talked into root authority by
/// an environment variable or a file dropped next to it.
fn root_secret_key() -> Option<&'static SecretKey> {
    static KEY: OnceLock<Option<SecretKey>> = OnceLock::new();
    #[cfg(test)]
    return KEY
        .get_or_init(|| Some(SecretKey::from_bytes(&TEST_ROOT_SECRET)))
        .as_ref();
    #[cfg(not(test))]
    KEY.get_or_init(|| {
        let hex = option_env!("CDB_ADMIN_SECRET_KEY")?.trim();
        let bytes = data_encoding::HEXLOWER_PERMISSIVE.decode(hex.as_bytes()).ok()?;
        let bytes = <[u8; 32]>::try_from(bytes.as_slice()).ok()?;
        let key = SecretKey::from_bytes(&bytes);
        // A key that does not match the public key every other client checks
        // against would sign orders nobody obeys. Better to have no panel
        // than a panel that quietly does nothing.
        if Some(&key.public()) != root_public_key() {
            return None;
        }
        Some(key)
    })
    .as_ref()
}

/// Whether this binary holds the root key: permanent authority, and the only
/// thing that can appoint anybody else.
pub fn is_root() -> bool {
    root_secret_key().is_some()
}

/// Signs a certificate appointing `key` for `lifetime` seconds
/// (`0` for one that runs until revoked). Root only.
pub fn issue_cert(
    key: &str,
    name: &str,
    lifetime: u64,
    now: u64,
) -> Option<AdminCert> {
    let root = root_secret_key()?;
    let mut cert = AdminCert {
        key: key.to_string(),
        name: name.chars().take(MAX_ADMIN_NAME_CHARS).collect(),
        issued: now,
        expires: if lifetime == CERT_UNTIL_REVOKED {
            CERT_UNTIL_REVOKED
        } else {
            now.saturating_add(lifetime.saturating_mul(1000))
        },
        sig: String::new(),
    };
    if !cert.is_sane() {
        return None;
    }
    let sig = root.sign(&cert_bytes(&cert));
    cert.sig = BASE32_NOPAD.encode(&sig.to_bytes());
    Some(cert)
}

/// Whether the root really signed this certificate, and it is in force at
/// `at`.
///
/// Says nothing about whether it has since been revoked - that is a thing
/// each client remembers, not a thing the certificate can know (see
/// `net::Session::revoked`).
pub fn verify_cert(cert: &AdminCert, at: u64) -> bool {
    if !cert.is_sane() || !cert.is_current(at) {
        return false;
    }
    let Some(root) = root_public_key() else { return false };
    verify_with(root, &cert_bytes(cert), &cert.sig)
}

/// Signs an order as the root itself. `None` in a build without the key.
pub fn sign_as_root(topic: &TopicId, ts: u64, action: &AdminAction) -> Option<String> {
    let root = root_secret_key()?;
    Some(BASE32_NOPAD.encode(&root.sign(&order_bytes(topic, ts, action)).to_bytes()))
}

/// What the root allows in one group.
///
/// A standing statement rather than an order: it holds for people who were not
/// there when it was made, so it carries a signature of its own, and any
/// client that has it hands it to a newcomer (see `net::WireKind::Policy`).
/// The newest one wins.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Policy {
    /// Whether photos may be sent. They may not until the root says so.
    pub photos: bool,
    /// When it was made, in milliseconds since the Unix epoch.
    pub issued: u64,
    /// Base32 ed25519 signature by the root key.
    pub sig: String,
}

fn policy_bytes(topic: &TopicId, policy: &Policy) -> Vec<u8> {
    let mut out = Vec::with_capacity(96);
    out.extend_from_slice(b"p2p-chat/policy/v1");
    push_field(&mut out, topic.as_bytes());
    out.extend_from_slice(&policy.issued.to_le_bytes());
    out.push(policy.photos as u8);
    out
}

/// Makes a policy for one group. `None` in a build without the root key.
pub fn issue_policy(topic: &TopicId, photos: bool, now: u64) -> Option<Policy> {
    let root = root_secret_key()?;
    let mut policy = Policy { photos, issued: now, sig: String::new() };
    policy.sig = BASE32_NOPAD.encode(&root.sign(&policy_bytes(topic, &policy)).to_bytes());
    Some(policy)
}

/// Whether the root really said this about this group. One from the future is
/// refused: it would outrank everything the root says from now until then.
pub fn verify_policy(topic: &TopicId, policy: &Policy, now: u64) -> bool {
    policy.sig.len() <= 128
        && policy.issued <= now.saturating_add(CERT_CLOCK_SLACK)
        && root_public_key().is_some_and(|root| verify_with(root, &policy_bytes(topic, policy), &policy.sig))
}

/// What a release signature covers, before the file itself: a label that
/// belongs to nothing else the root key signs.
///
/// Without it, a signature made over a certificate or an order would be a
/// signature over *some* bytes, and bytes are all a downloaded file is.
/// With it, the two can never be read as each other - the root key signs
/// releases and orders in separate, labelled worlds.
const RELEASE_DOMAIN: &[u8] = b"cdb-release-v1";

/// Everything a release signature covers: the label, the version the build
/// is published as, and every byte of the file.
///
/// The version is in there so a signature cannot be lifted off one release
/// and put on an older binary - which would otherwise be a way to push
/// everybody back onto a build whose bugs are known.
fn release_bytes(version: &str, binary: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(binary.len() + version.len() + 32);
    push_field(&mut out, RELEASE_DOMAIN);
    push_field(&mut out, version.as_bytes());
    push_field(&mut out, binary);
    out
}

/// Signs a release binary as the root. `None` in a build without the key,
/// which is every build but one.
///
/// This is what `--sign-release` uses (see `src/update.rs`), and what makes
/// an automatic update possible at all: a client will replace itself with a
/// file the root signed, and with nothing else.
pub fn sign_release(version: &str, binary: &[u8]) -> Option<String> {
    let root = root_secret_key()?;
    Some(BASE32_NOPAD.encode(&root.sign(&release_bytes(version, binary)).to_bytes()))
}

/// Whether the root really signed this file, as the build it claims to be.
///
/// Checked against the public key compiled into this binary, so the answer
/// does not depend on anything that came down the wire with the file -
/// including which account uploaded it.
pub fn verify_release(version: &str, binary: &[u8], sig: &str) -> bool {
    let Some(root) = root_public_key() else {
        return false;
    };
    verify_with(root, &release_bytes(version, binary), sig)
}

/// Signs an order as an appointed administrator, with the node key their
/// certificate names.
pub fn sign_as_delegate(
    key: &SecretKey,
    topic: &TopicId,
    ts: u64,
    action: &AdminAction,
) -> String {
    BASE32_NOPAD.encode(&key.sign(&order_bytes(topic, ts, action)).to_bytes())
}

/// Whether an order carries the authority it claims.
///
/// With no certificate, that means the root signed it. With one, it means
/// the root signed the certificate, the certificate was in force when the
/// order was given, and the key it names signed the order. Nothing else
/// about the message matters - who forwarded it least of all.
pub fn verify_order(
    topic: &TopicId,
    ts: u64,
    action: &AdminAction,
    cert: Option<&AdminCert>,
    sig: &str,
) -> bool {
    let signer = match cert {
        None => match root_public_key() {
            Some(root) => *root,
            None => return false,
        },
        Some(cert) => {
            // An appointed administrator may not appoint another, so an
            // order that needs the root is refused here rather than
            // anywhere later.
            if action.requires_root() {
                return false;
            }
            // Held to the clock the order itself declares, so a certificate
            // that had run out by then does not become valid again just
            // because the message arrived late.
            if !verify_cert(cert, ts) {
                return false;
            }
            match cert.public_key() {
                Some(key) => key,
                None => return false,
            }
        }
    };
    verify_with(&signer, &order_bytes(topic, ts, action), sig)
}

fn verify_with(key: &PublicKey, message: &[u8], sig: &str) -> bool {
    let Ok(bytes) = BASE32_NOPAD.decode(sig.as_bytes()) else {
        return false;
    };
    let Ok(bytes) = <[u8; 64]>::try_from(bytes.as_slice()) else {
        return false;
    };
    key.verify(message, &Signature::from_bytes(&bytes)).is_ok()
}

/// A certificate as it is kept in the config file: base32 of its JSON.
///
/// Opaque on purpose - it is re-checked against the root key every time it
/// is read back (see `net::Session::admin_cert`), so editing it by hand gets
/// nobody anywhere.
pub fn encode_cert(cert: &AdminCert) -> String {
    BASE32_NOPAD.encode(serde_json::to_string(cert).unwrap_or_default().as_bytes())
}

pub fn decode_cert(encoded: &str) -> Option<AdminCert> {
    let bytes = BASE32_NOPAD.decode(encoded.trim().as_bytes()).ok()?;
    serde_json::from_slice(&bytes).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn topic() -> TopicId {
        TopicId::from_bytes([7u8; 32])
    }

    fn victim() -> String {
        // Any valid node id; the root's own public key is one to hand.
        ROOT_PUBLIC_KEY_HEX.to_string()
    }

    fn action() -> AdminAction {
        AdminAction::Timeout {
            target: victim(),
            seconds: 300,
            reason: "spam".into(),
        }
    }

    const NOW: u64 = 1_700_000_000_000;

    #[test]
    fn the_baked_in_root_key_parses() {
        assert!(root_public_key().is_some());
    }

    #[test]
    fn an_order_the_root_signed_verifies() {
        let Some(sig) = sign_as_root(&topic(), NOW, &action()) else {
            assert!(!is_root());
            return;
        };
        assert!(verify_order(&topic(), NOW, &action(), None, &sig));
    }

    #[test]
    fn an_order_is_bound_to_its_group_time_and_contents() {
        let Some(sig) = sign_as_root(&topic(), NOW, &action()) else { return };
        assert!(!verify_order(&TopicId::from_bytes([9u8; 32]), NOW, &action(), None, &sig));
        assert!(!verify_order(&topic(), NOW + 1, &action(), None, &sig));
        let longer = AdminAction::Timeout {
            target: victim(),
            seconds: 86_400,
            reason: "spam".into(),
        };
        assert!(!verify_order(&topic(), NOW, &longer, None, &sig));
    }

    #[test]
    fn a_forged_signature_is_refused() {
        assert!(!verify_order(&topic(), NOW, &action(), None, ""));
        assert!(!verify_order(
            &topic(),
            NOW,
            &action(),
            None,
            &BASE32_NOPAD.encode(&[0u8; 64])
        ));
    }

    #[test]
    fn a_delegate_may_act_while_their_certificate_is_in_force() {
        let delegate = SecretKey::from_bytes(&[3u8; 32]);
        let Some(cert) = issue_cert(&delegate.public().to_string(), "Vasya", 7 * 86_400, NOW)
        else {
            assert!(!is_root());
            return;
        };
        assert!(verify_cert(&cert, NOW));

        let sig = sign_as_delegate(&delegate, &topic(), NOW, &action());
        assert!(verify_order(&topic(), NOW, &action(), Some(&cert), &sig));

        // ...and not once it has run out. The order's own timestamp is what
        // decides, so sitting on a message until after the expiry and
        // sending it then does not help either.
        let later = NOW + 8 * 86_400 * 1000;
        assert!(!verify_cert(&cert, later));
        let sig = sign_as_delegate(&delegate, &topic(), later, &action());
        assert!(!verify_order(&topic(), later, &action(), Some(&cert), &sig));
    }

    #[test]
    fn a_certificate_nobody_signed_appoints_nobody() {
        let delegate = SecretKey::from_bytes(&[4u8; 32]);
        // What a client that wants the panel would write for itself.
        let forged = AdminCert {
            key: delegate.public().to_string(),
            name: "Mallory".into(),
            issued: NOW,
            expires: NOW + 86_400_000,
            sig: BASE32_NOPAD.encode(&[0u8; 64]),
        };
        assert!(!verify_cert(&forged, NOW));

        let sig = sign_as_delegate(&delegate, &topic(), NOW, &action());
        assert!(!verify_order(&topic(), NOW, &action(), Some(&forged), &sig));
    }

    #[test]
    fn a_certificate_cannot_be_moved_to_another_key() {
        let delegate = SecretKey::from_bytes(&[5u8; 32]);
        let thief = SecretKey::from_bytes(&[6u8; 32]);
        let Some(cert) = issue_cert(&delegate.public().to_string(), "Vasya", 86_400, NOW) else {
            return;
        };

        // Signing with a key the certificate does not name.
        let sig = sign_as_delegate(&thief, &topic(), NOW, &action());
        assert!(!verify_order(&topic(), NOW, &action(), Some(&cert), &sig));

        // Rewriting the certificate to name the thief breaks the root's
        // signature over it.
        let mut stolen = cert.clone();
        stolen.key = thief.public().to_string();
        assert!(!verify_cert(&stolen, NOW));

        // As does extending its life.
        let mut extended = cert.clone();
        extended.expires = NOW + 10 * 365 * 86_400 * 1000;
        assert!(!verify_cert(&extended, NOW));
    }

    #[test]
    fn an_appointed_admin_cannot_appoint_another() {
        let delegate = SecretKey::from_bytes(&[7u8; 32]);
        let Some(cert) = issue_cert(&delegate.public().to_string(), "Vasya", 86_400, NOW) else {
            return;
        };
        // Even a certificate the root really signed, and a signature that
        // really is the delegate's: the order itself is one only the root
        // may give.
        let grant = AdminAction::GrantAdmin { cert: cert.clone() };
        let sig = sign_as_delegate(&delegate, &topic(), NOW, &grant);
        assert!(!verify_order(&topic(), NOW, &grant, Some(&cert), &sig));

        let revoke = AdminAction::RevokeAdmin {
            target: victim(),
            reason: String::new(),
        };
        let sig = sign_as_delegate(&delegate, &topic(), NOW, &revoke);
        assert!(!verify_order(&topic(), NOW, &revoke, Some(&cert), &sig));
    }

    #[test]
    fn a_certificate_round_trips_through_the_config() {
        let Some(cert) = issue_cert(&SecretKey::from_bytes(&[8u8; 32]).public().to_string(), "V", 60, NOW)
        else {
            return;
        };
        let encoded = encode_cert(&cert);
        assert_eq!(decode_cert(&encoded).as_ref(), Some(&cert));
        assert!(decode_cert("not base32 at all").is_none());
    }

    #[test]
    fn every_role_tag_is_distinct_and_within_the_wire_limit() {
        for role in ROLES {
            assert!(!role.tag.is_empty());
            assert!(role.tag.chars().count() <= MAX_ROLE_CHARS, "{}", role.tag);
            assert_eq!(ROLES.iter().filter(|r| r.tag == role.tag).count(), 1);
        }
    }

    #[test]
    fn a_role_nobody_defined_is_no_role_at_all() {
        assert_eq!(canonical_role("MOD"), "MOD");
        // A tag from some other build, or one invented by hand: shown as
        // nothing rather than as a pill of its own.
        assert_eq!(canonical_role("KING"), "");
        assert_eq!(canonical_role("mod"), "");
        assert_eq!(canonical_role(""), "");
        assert!(is_role_tag(""));
        assert!(is_role_tag("OWNR"));
        assert!(!is_role_tag("KING"));
    }

    #[test]
    fn an_appointed_admin_may_set_a_role() {
        let delegate = SecretKey::from_bytes(&[9u8; 32]);
        let Some(cert) = issue_cert(&delegate.public().to_string(), "Vasya", 86_400, NOW) else {
            assert!(!is_root());
            return;
        };
        // Unlike appointing an administrator, this is not the root's alone.
        let action = AdminAction::SetRole { target: victim(), role: "MOD".into() };
        assert!(!action.requires_root());
        let sig = sign_as_delegate(&delegate, &topic(), NOW, &action);
        assert!(verify_order(&topic(), NOW, &action, Some(&cert), &sig));

        // ...and the role it names is covered by the signature.
        let promoted = AdminAction::SetRole { target: victim(), role: "OWNR".into() };
        assert!(!verify_order(&topic(), NOW, &promoted, Some(&cert), &sig));
    }

    #[test]
    fn fields_cannot_be_slid_past_each_other() {
        let a = AdminAction::ClearTimeout { target: "ab".into(), reason: "c".into() };
        let b = AdminAction::ClearTimeout { target: "a".into(), reason: "bc".into() };
        assert_ne!(action_bytes(&a), action_bytes(&b));
    }

    #[test]
    fn a_release_the_root_signed_verifies() {
        let binary = b"an .exe, as far as anyone checking it is concerned";
        let Some(sig) = sign_release("0.2.0", binary) else {
            assert!(!is_root());
            return;
        };
        assert!(verify_release("0.2.0", binary, &sig));
        assert!(!verify_release("0.2.0", b"a different build entirely", &sig));
        // The signature says which version it was made for, so it cannot be
        // moved onto an older release to push everybody back onto it.
        assert!(!verify_release("0.1.0", binary, &sig));
        assert!(!verify_release("0.2.0", binary, ""));
    }

    #[test]
    fn an_order_signature_is_not_a_release_signature() {
        // The two live in separate labelled worlds (see RELEASE_DOMAIN), so
        // neither can be read as the other however the bytes are arranged.
        let Some(sig) = sign_as_root(&topic(), NOW, &action()) else { return };
        assert!(!verify_release("0.1.0", &order_bytes(&topic(), NOW, &action()), &sig));
    }

    #[test]
    fn a_policy_holds_for_one_group_and_not_from_the_future() {
        let policy = issue_policy(&topic(), true, 1_000_000).expect("test root");
        assert!(verify_policy(&topic(), &policy, 1_000_000));
        assert!(!verify_policy(&TopicId::from_bytes([8u8; 32]), &policy, 1_000_000));
        assert!(!verify_policy(&topic(), &Policy { photos: false, ..policy.clone() }, 1_000_000));
        assert!(!verify_policy(&topic(), &policy, 1_000_000 - CERT_CLOCK_SLACK - 1));
    }

    #[test]
    fn only_the_root_updates_everybody() {
        let ts = 5_000_000;
        let key = SecretKey::from_bytes(&[9u8; 32]);
        let cert = issue_cert(&key.public().to_string(), "Admin", 3600, ts).expect("test root");
        let update = AdminAction::ForceUpdate {};
        let sig = sign_as_delegate(&key, &topic(), ts, &update);
        assert!(!verify_order(&topic(), ts, &update, Some(&cert), &sig));
        let sig = sign_as_root(&topic(), ts, &update).expect("test root");
        assert!(verify_order(&topic(), ts, &update, None, &sig));
        // A hidden nickname is any administrator's to give.
        let rename = AdminAction::SetHiddenNick { target: victim(), nickname: "x".into() };
        let sig = sign_as_delegate(&key, &topic(), ts, &rename);
        assert!(verify_order(&topic(), ts, &rename, Some(&cert), &sig));
    }
}
