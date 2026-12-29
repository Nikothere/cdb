//! Registering CSAP, the administration site, to the person who runs it.
//!
//! CSAP sits in the chats under a key of its own, so nothing says whose it is.
//! The first time it is opened it asks for the Peer ID of its owner's client
//! and calls that client over a direct connection ([`LINK_ALPN`]). The client
//! puts up a window; a yes there is signed with the client's own key
//! ([`Link`]). A Peer ID is no secret, so typing one in proves nothing - the
//! answer from its holder does.
//!
//! What the link is good for is telling one CSAP from another: an
//! administrator's site may join the staff chat on the strength of its owner's
//! certificate. It gives no right to order anybody about.
//!
//! Not everyone can be asked. The window only opens in an administrator's own
//! client, or for a site the root has already appointed; anybody else's request
//! is refused without a word on the screen.

use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use data_encoding::BASE32_NOPAD;
use futures_lite::future::Boxed;
use iroh::endpoint::Connection;
use iroh::protocol::ProtocolHandler;
use iroh::{PublicKey, SecretKey};
use iroh_base::Signature;
use serde::{Deserialize, Serialize};
use tokio::sync::oneshot;

use crate::admin::{self, AdminCert};

pub const LINK_ALPN: &[u8] = b"cdb/link/1";
const MAX_REQUEST: usize = 4 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
/// How long the window waits for an answer.
pub const ANSWER_TIMEOUT: Duration = Duration::from_secs(120);
/// How long after a "no" nobody may ask again.
const DECLINED_PAUSE: Duration = Duration::from_secs(60);

#[derive(Debug, Serialize, Deserialize)]
pub struct Request {
    /// The site's own appointment, if it has one.
    pub cert: Option<AdminCert>,
}

#[derive(Debug, Serialize, Deserialize)]
pub enum Answer {
    Accepted {
        /// The owner's nickname, which the site goes by among the staff.
        name: String,
        link: Link,
        /// The owner's own appointment, if they are an administrator.
        cert: Option<AdminCert>,
    },
    Declined,
    /// Neither end is an administrator.
    NotAdmin,
    /// The window is up for somebody else, or was closed a moment ago.
    Busy,
}

/// The owner's statement that a site is theirs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Link {
    /// Hex node ids of the client and of the site.
    pub owner: String,
    pub site: String,
    /// Base32 ed25519 signature by the owner's node key.
    pub sig: String,
}

fn link_bytes(owner: &str, site: &str) -> Vec<u8> {
    let mut out = b"cdb/csap-link/v1".to_vec();
    for field in [owner, site] {
        out.extend_from_slice(&(field.len() as u64).to_le_bytes());
        out.extend_from_slice(field.as_bytes());
    }
    out
}

impl Link {
    pub fn sign(owner: &SecretKey, site: &PublicKey) -> Self {
        let (id, site) = (owner.public().to_string(), site.to_string());
        let sig = BASE32_NOPAD.encode(&owner.sign(&link_bytes(&id, &site)).to_bytes());
        Self { owner: id, site, sig }
    }

    /// For the site, which is the one that is shown it.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn verify(&self) -> bool {
        let check = || -> Option<()> {
            let owner: PublicKey = self.owner.parse().ok()?;
            let sig = <[u8; 64]>::try_from(BASE32_NOPAD.decode(self.sig.as_bytes()).ok()?.as_slice()).ok()?;
            owner.verify(&link_bytes(&self.owner, &self.site), &Signature::from_bytes(&sig)).ok()
        };
        self.sig.len() <= 128 && check().is_some()
    }
}

/// What the window is told: which site asks, and whether the root appointed it.
/// `None` closes the window again.
pub type Ask = Arc<dyn Fn(Option<(PublicKey, bool)>) + Send + Sync>;

#[derive(Default)]
struct Inner {
    ask: Option<Ask>,
    waiting: Option<oneshot::Sender<Answer>>,
    declined: Option<Instant>,
}

/// Where requests come in and answers go out.
#[derive(Clone, Default)]
pub struct Desk(Arc<Mutex<Inner>>);

impl std::fmt::Debug for Desk {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Desk")
    }
}

impl Desk {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Until this is called every request is refused.
    pub fn open(&self, ask: Ask) {
        self.lock().ask = Some(ask);
    }

    pub fn answer(&self, answer: Answer) {
        let mut inner = self.lock();
        if matches!(answer, Answer::Declined) {
            inner.declined = Some(Instant::now());
        }
        if let Some(waiting) = inner.waiting.take() {
            let _ = waiting.send(answer);
        }
    }

    /// Takes the one place there is, or says why not.
    fn enter(&self) -> Result<(Ask, oneshot::Receiver<Answer>), Answer> {
        let mut inner = self.lock();
        let Some(ask) = inner.ask.clone() else { return Err(Answer::NotAdmin) };
        let taken = inner.waiting.as_ref().is_some_and(|waiting| !waiting.is_closed());
        if taken || inner.declined.is_some_and(|at| at.elapsed() < DECLINED_PAUSE) {
            return Err(Answer::Busy);
        }
        let (tx, rx) = oneshot::channel();
        inner.waiting = Some(tx);
        Ok((ask, rx))
    }

    async fn serve(&self, conn: Connection) -> Result<()> {
        let site = conn.remote_node_id()?;
        let (mut send, mut recv) = tokio::time::timeout(REQUEST_TIMEOUT, conn.accept_bi()).await??;
        let raw = tokio::time::timeout(REQUEST_TIMEOUT, recv.read_to_end(MAX_REQUEST)).await??;
        let request: Request = serde_json::from_slice(&raw).context("malformed request")?;
        let appointed = request
            .cert
            .is_some_and(|cert| cert.key == site.to_string() && admin::verify_cert(&cert, crate::net::now_millis()));
        let answer = match self.enter() {
            Err(refusal) => refusal,
            Ok((ask, answered)) => {
                ask(Some((site, appointed)));
                let answer = tokio::select! {
                    answer = answered => answer.ok(),
                    _ = tokio::time::sleep(ANSWER_TIMEOUT) => None,
                    _ = conn.closed() => None,
                };
                if answer.is_none() {
                    // Nobody is waiting any more, so there is nothing to ask.
                    ask(None);
                }
                answer.unwrap_or(Answer::Declined)
            }
        };
        send.write_all(&serde_json::to_vec(&answer)?).await?;
        send.finish()?;
        let _ = tokio::time::timeout(REQUEST_TIMEOUT, conn.closed()).await;
        Ok(())
    }
}

impl ProtocolHandler for Desk {
    fn accept(&self, conn: Connection) -> Boxed<Result<()>> {
        let desk = self.clone();
        Box::pin(async move { desk.serve(conn).await })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_link_holds_for_the_pair_it_names_and_no_other() {
        let owner = SecretKey::from_bytes(&[1; 32]);
        let site = SecretKey::from_bytes(&[2; 32]).public();
        let link = Link::sign(&owner, &site);
        assert!(link.verify());
        let other = SecretKey::from_bytes(&[3; 32]).public().to_string();
        assert!(!Link { site: other.clone(), ..link.clone() }.verify());
        assert!(!Link { owner: other, ..link.clone() }.verify());
        assert!(!Link { sig: "x".repeat(500), ..link }.verify());
    }

    #[test]
    fn one_question_at_a_time_and_a_no_is_not_asked_again() {
        let desk = Desk::default();
        assert!(matches!(desk.enter(), Err(Answer::NotAdmin)));
        desk.open(Arc::new(|_| {}));
        let first = desk.enter().ok().expect("the first");
        assert!(matches!(desk.enter(), Err(Answer::Busy)));
        // The one who asked hung up: the place is free again.
        drop(first);
        let (_, mut answered) = desk.enter().ok().expect("free again");
        desk.answer(Answer::Declined);
        assert!(matches!(answered.try_recv(), Ok(Answer::Declined)));
        assert!(matches!(desk.enter(), Err(Answer::Busy)));
    }
}
