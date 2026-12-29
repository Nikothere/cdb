//! What this client has heard in its room, kept for the administrators of
//! that room to ask about.
//!
//! There is no server: whoever was in the room is the only record of what
//! happened there. CSAP, the administration site, arrives like any other
//! participant and would otherwise know nothing from before that moment. So
//! an administrator may ask a client two things, over a direct connection of
//! its own ([`ADMIN_ALPN`]) rather than through the room:
//!
//! - how long other people's messages took to get here, which nobody but the
//!   receiving end can measure;
//! - the messages, orders and arrivals it has heard, as the bytes their
//!   authors signed. The one asking checks those signatures again, so a
//!   client can leave something out but cannot make anything up.
//!
//! Only somebody holding a certificate the root signed for the very key the
//! connection is authenticated with is answered. Everything here lives in
//! memory, for the current room only, and a message an administrator deleted
//! is dropped from here too.
//!
//! This is an addition beside the gossip protocol, not a change to it: a
//! client without it simply refuses the connection.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use anyhow::{Context, Result};
use futures_lite::future::Boxed;
use iroh::PublicKey;
use iroh::endpoint::Connection;
use iroh::protocol::ProtocolHandler;
use iroh_gossip::proto::TopicId;
use serde::{Deserialize, Serialize};

use crate::admin::{self, AdminCert};

pub const ADMIN_ALPN: &[u8] = b"cdb/admin/1";
/// Longest request accepted: a topic and a certificate, with room to spare.
const MAX_REQUEST: usize = 4 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);

/// How much of a room is remembered, by count and by size.
const MAX_RECORDS: usize = 2000;
const MAX_BYTES: usize = 2 * 1024 * 1024;
/// How many recent messages an author's delivery time is taken over.
const DELAY_SAMPLES: usize = 20;
/// Most authors timed at once: anybody can mint identities.
const MAX_AUTHORS: usize = 512;

#[derive(Debug, Serialize, Deserialize)]
pub struct Request {
    pub topic: TopicId,
    pub cert: AdminCert,
    pub history: bool,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Answer {
    /// This client's clock, so the times below can be put on the asker's.
    pub now: u64,
    /// Node id of an author, and the milliseconds between the time their
    /// messages declare and their arrival here. The two clocks' difference
    /// is still in it.
    pub delays: Vec<(String, f64)>,
    /// When each message was heard, and the message as it was signed.
    pub history: Vec<(u64, String)>,
}

#[derive(Debug)]
struct Record {
    at: u64,
    /// The chat message's id, so that deleting it can find it.
    mid: Option<String>,
    raw: Vec<u8>,
}

#[derive(Debug, Default)]
struct Room {
    records: VecDeque<Record>,
    bytes: usize,
    delays: HashMap<PublicKey, VecDeque<f64>>,
    /// How this client last announced itself, so that only a change of it is
    /// written down.
    own: Option<(String, u32, String)>,
    greeted: bool,
}

#[derive(Debug, Default)]
struct Inner {
    rooms: HashMap<TopicId, Room>,
    revoked: HashSet<PublicKey>,
}

/// Shared between the network loop, which writes, and the connections of
/// administrators, which read.
#[derive(Debug, Clone, Default)]
pub struct Ledger(Arc<Mutex<Inner>>);

impl Ledger {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Starts remembering a room. Nothing is kept for any other.
    pub fn open(&self, topic: TopicId) {
        self.lock().rooms.entry(topic).or_default();
    }

    pub fn clear(&self) {
        self.lock().rooms.clear();
    }

    pub fn set_revoked(&self, revoked: &HashSet<PublicKey>) {
        self.lock().revoked.clone_from(revoked);
    }

    /// Notes how long one message of `author`'s took to get here.
    pub fn timed(&self, topic: &TopicId, author: PublicKey, millis: f64) {
        let mut inner = self.lock();
        let Some(room) = inner.rooms.get_mut(topic) else { return };
        if room.delays.len() >= MAX_AUTHORS && !room.delays.contains_key(&author) {
            return;
        }
        let samples = room.delays.entry(author).or_default();
        samples.push_back(millis);
        if samples.len() > DELAY_SAMPLES {
            samples.pop_front();
        }
    }

    pub fn left(&self, topic: &TopicId, author: &PublicKey) {
        if let Some(room) = self.lock().rooms.get_mut(topic) {
            room.delays.remove(author);
        }
    }

    /// Keeps one message, as it was signed.
    pub fn record(&self, topic: &TopicId, at: u64, mid: Option<&str>, raw: &[u8]) {
        if let Some(room) = self.lock().rooms.get_mut(topic) {
            room.push(Record { at, mid: mid.map(str::to_string), raw: raw.to_vec() });
        }
    }

    /// Keeps this client's own announcement if it says something new: the
    /// first greeting, or another nickname, colour or role.
    pub fn record_own(&self, topic: &TopicId, at: u64, profile: (String, u32, String), hello: bool, raw: &[u8]) {
        let mut inner = self.lock();
        let Some(room) = inner.rooms.get_mut(topic) else { return };
        let greeting = hello && !room.greeted;
        if !greeting && room.own.as_ref() == Some(&profile) {
            return;
        }
        room.greeted |= hello;
        room.own = Some(profile);
        room.push(Record { at, mid: None, raw: raw.to_vec() });
    }

    /// Drops a message an administrator deleted.
    pub fn forget(&self, topic: &TopicId, mid: &str) {
        if let Some(room) = self.lock().rooms.get_mut(topic) {
            room.records.retain(|r| r.mid.as_deref() != Some(mid));
            room.bytes = room.records.iter().map(|r| r.raw.len()).sum();
        }
    }

    /// What `asker` gets, or `None` if they are no administrator or ask about
    /// a room this client is not in.
    pub fn answer(&self, asker: PublicKey, request: &Request, now: u64) -> Option<Answer> {
        let inner = self.lock();
        if request.cert.key != asker.to_string()
            || !admin::verify_cert(&request.cert, now)
            || inner.revoked.contains(&asker)
        {
            return None;
        }
        let room = inner.rooms.get(&request.topic)?;
        let history = room.records.iter().filter(|_| request.history);
        Some(Answer {
            now,
            delays: room.delays.iter().map(|(id, samples)| (id.to_string(), median(samples))).collect(),
            history: history
                .filter_map(|r| Some((r.at, String::from_utf8(r.raw.clone()).ok()?)))
                .collect(),
        })
    }

    async fn serve(&self, conn: Connection) -> Result<()> {
        let asker = conn.remote_node_id()?;
        // One stream per question, until the asker hangs up.
        while let Ok(Ok((mut send, mut recv))) = tokio::time::timeout(REQUEST_TIMEOUT, conn.accept_bi()).await {
            let raw = tokio::time::timeout(REQUEST_TIMEOUT, recv.read_to_end(MAX_REQUEST)).await??;
            let request: Request = serde_json::from_slice(&raw).context("malformed request")?;
            let Some(answer) = self.answer(asker, &request, crate::net::now_millis()) else {
                conn.close(1u32.into(), b"not an administrator");
                return Ok(());
            };
            send.write_all(&serde_json::to_vec(&answer)?).await?;
            send.finish()?;
        }
        Ok(())
    }
}

impl ProtocolHandler for Ledger {
    fn accept(&self, conn: Connection) -> Boxed<Result<()>> {
        let ledger = self.clone();
        Box::pin(async move { ledger.serve(conn).await })
    }
}

impl Room {
    fn push(&mut self, record: Record) {
        self.bytes += record.raw.len();
        self.records.push_back(record);
        while self.records.len() > MAX_RECORDS || self.bytes > MAX_BYTES {
            let Some(old) = self.records.pop_front() else { return };
            self.bytes -= old.raw.len();
        }
    }
}

/// The middle value: a message that had to be sent again arrives late by
/// seconds and would pull an average with it.
fn median(samples: &VecDeque<f64>) -> f64 {
    let mut sorted: Vec<f64> = samples.iter().copied().collect();
    sorted.sort_by(f64::total_cmp);
    sorted.get(sorted.len() / 2).copied().unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use iroh::SecretKey;

    const NOW: u64 = 1_800_000_000_000;

    fn key(seed: u8) -> PublicKey {
        SecretKey::from_bytes(&[seed; 32]).public()
    }

    fn topic() -> TopicId {
        TopicId::from_bytes([1; 32])
    }

    fn request(to: u8) -> Request {
        let cert = admin::issue_cert(&key(to).to_string(), "CSAP", 60, NOW).expect("test root");
        Request { topic: topic(), cert, history: true }
    }

    #[test]
    fn only_a_certified_administrator_is_answered() {
        let ledger = Ledger::default();
        ledger.open(topic());
        ledger.record(&topic(), 5, Some("m1"), b"signed");
        let answer = ledger.answer(key(9), &request(9), NOW).expect("an administrator");
        assert_eq!(answer.history, vec![(5, "signed".to_string())]);

        // Somebody else's certificate, a lapsed one, one that was edited, and
        // one that has been revoked.
        assert!(ledger.answer(key(8), &request(9), NOW).is_none());
        assert!(ledger.answer(key(9), &request(9), NOW + 61_000).is_none());
        let mut edited = request(9);
        edited.cert.expires = 0;
        assert!(ledger.answer(key(9), &edited, NOW).is_none());
        ledger.set_revoked(&HashSet::from([key(9)]));
        assert!(ledger.answer(key(9), &request(9), NOW).is_none());
    }

    #[test]
    fn a_room_that_was_left_is_not_talked_about() {
        let ledger = Ledger::default();
        ledger.record(&topic(), 5, None, b"never opened");
        assert!(ledger.answer(key(9), &request(9), NOW).is_none());
        ledger.open(topic());
        ledger.record(&topic(), 5, None, b"x");
        ledger.clear();
        assert!(ledger.answer(key(9), &request(9), NOW).is_none());
    }

    #[test]
    fn a_deleted_message_is_forgotten() {
        let ledger = Ledger::default();
        ledger.open(topic());
        ledger.record(&topic(), 1, Some("m1"), b"one");
        ledger.record(&topic(), 2, Some("m2"), b"two");
        ledger.forget(&topic(), "m1");
        let answer = ledger.answer(key(9), &request(9), NOW).unwrap();
        assert_eq!(answer.history, vec![(2, "two".to_string())]);
    }

    #[test]
    fn what_is_kept_is_bounded() {
        let ledger = Ledger::default();
        ledger.open(topic());
        for at in 0..3000 {
            ledger.record(&topic(), at, None, &[b'x'; 2000]);
        }
        let answer = ledger.answer(key(9), &request(9), NOW).unwrap();
        assert!(answer.history.len() * 2000 <= MAX_BYTES);
        assert_eq!(answer.history.last().unwrap().0, 2999);
    }

    #[test]
    fn one_late_message_does_not_change_the_delivery_time() {
        let ledger = Ledger::default();
        ledger.open(topic());
        for millis in [40.0, 42.0, 9000.0, 41.0, 43.0] {
            ledger.timed(&topic(), key(3), millis);
        }
        let answer = ledger.answer(key(9), &request(9), NOW).unwrap();
        assert_eq!(answer.delays, vec![(key(3).to_string(), 42.0)]);
    }
}
