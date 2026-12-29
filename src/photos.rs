//! Photos: how one gets from the person who sent it to everybody else.
//!
//! The room's gossip carries messages of a few kilobytes, so a photo does not
//! travel in it. What does is an ordinary chat line naming one - its hash and
//! its size, between markers, the way a reply or a forwarded log travels - and
//! whoever hears that line fetches the photo itself over a direct connection:
//! from its author, or from anybody else in the room who already has it. The
//! hash is what makes "anybody" safe to ask.
//!
//! A peer on a build without this sees the line with its markers.
//!
//! Whether photos are allowed at all is the root's to say, for each group (see
//! `admin::Policy`), and the answer until it has said anything is no.
//!
//! Everything is kept in memory, bounded, and gone with the app.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use anyhow::{Result, bail};
use data_encoding::{HEXLOWER, HEXLOWER_PERMISSIVE};
use futures_lite::future::Boxed;
use iroh::endpoint::Connection;
use iroh::protocol::ProtocolHandler;
use iroh::{Endpoint, NodeId};
use sha2::{Digest, Sha256};

pub const PHOTO_ALPN: &[u8] = b"cdb/photo/1";

/// Most bytes a photo may be. The sender shrinks theirs to well under it (see
/// `picture::prepare`); a receiver stops reading here.
pub const MAX_PHOTO_BYTES: usize = 2 * 1024 * 1024;
/// Largest side a photo may claim to have.
pub const MAX_PHOTO_SIDE: u32 = 4096;
/// How much is kept at once, the oldest going first.
const MAX_STORED_BYTES: usize = 64 * 1024 * 1024;
/// How many people are asked for a photo before it is given up on.
const MAX_PROVIDERS: usize = 6;
const FETCH_TIMEOUT: Duration = Duration::from_secs(60);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// Most photos being fetched at once, so that a room full of them cannot open
/// a connection each.
const MAX_FETCHES: usize = 6;

const OPEN: &str = "[photo]";
const CLOSE: &str = "[/photo]";

pub type Hash = [u8; 32];

/// What a chat line says about a photo.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PhotoRef {
    pub hash: Hash,
    pub width: u32,
    pub height: u32,
}

impl PhotoRef {
    pub fn encode(&self) -> String {
        format!("{OPEN}{} {}x{}{CLOSE}", HEXLOWER.encode(&self.hash), self.width, self.height)
    }

    /// The photo a line names, if that is what the line is. Anything else in
    /// it, or a size no photo has, and it is only text.
    pub fn parse(text: &str) -> Option<Self> {
        let inner = text.trim().strip_prefix(OPEN)?.strip_suffix(CLOSE)?;
        let (hash, size) = inner.split_once(' ')?;
        let (width, height) = size.split_once('x')?;
        let hash = parse_hash(hash)?;
        let (width, height) = (width.parse().ok()?, height.parse().ok()?);
        let sane = |side: u32| (1..=MAX_PHOTO_SIDE).contains(&side);
        (sane(width) && sane(height)).then_some(Self { hash, width, height })
    }
}

pub fn parse_hash(hex: &str) -> Option<Hash> {
    Hash::try_from(HEXLOWER_PERMISSIVE.decode(hex.as_bytes()).ok()?.as_slice()).ok()
}

pub fn hash(bytes: &[u8]) -> Hash {
    Sha256::digest(bytes).into()
}

#[derive(Default)]
struct Inner {
    photos: HashMap<Hash, Arc<Vec<u8>>>,
    order: VecDeque<Hash>,
    bytes: usize,
    fetching: HashSet<Hash>,
}

/// The photos this client has, which are also the ones it can hand on.
#[derive(Clone, Default)]
pub struct Photos(Arc<Mutex<Inner>>);

impl std::fmt::Debug for Photos {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Photos({})", self.lock().photos.len())
    }
}

impl Photos {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn get(&self, hash: &Hash) -> Option<Arc<Vec<u8>>> {
        self.lock().photos.get(hash).cloned()
    }

    pub fn add(&self, bytes: Vec<u8>) -> Hash {
        let hash = hash(&bytes);
        let mut inner = self.lock();
        if !inner.photos.contains_key(&hash) {
            inner.bytes += bytes.len();
            inner.photos.insert(hash, Arc::new(bytes));
            inner.order.push_back(hash);
            while inner.bytes > MAX_STORED_BYTES {
                let Some(oldest) = inner.order.pop_front() else { break };
                if let Some(gone) = inner.photos.remove(&oldest) {
                    inner.bytes -= gone.len();
                }
            }
        }
        hash
    }

    /// Fetches a photo from the first of `providers` that has it, or `None` if
    /// nobody did.
    pub async fn fetch(&self, endpoint: &Endpoint, wanted: Hash, providers: Vec<NodeId>) -> Option<Arc<Vec<u8>>> {
        if let Some(have) = self.get(&wanted) {
            return Some(have);
        }
        // Waits its turn rather than giving up: whoever asked is looking at an
        // empty frame.
        loop {
            {
                let mut inner = self.lock();
                if inner.photos.contains_key(&wanted) {
                    break;
                }
                if inner.fetching.len() < MAX_FETCHES && inner.fetching.insert(wanted) {
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
        if let Some(have) = self.get(&wanted) {
            return Some(have);
        }
        let own = endpoint.node_id();
        for peer in providers.into_iter().filter(|id| *id != own).take(MAX_PROVIDERS) {
            let asked = tokio::time::timeout(FETCH_TIMEOUT, ask(endpoint, peer, &wanted)).await;
            if let Ok(Ok(bytes)) = asked {
                self.add(bytes);
                break;
            }
        }
        self.lock().fetching.remove(&wanted);
        self.get(&wanted)
    }

    async fn serve(&self, conn: Connection) -> Result<()> {
        let limit = Duration::from_secs(20);
        let (mut send, mut recv) = tokio::time::timeout(limit, conn.accept_bi()).await??;
        let wanted = tokio::time::timeout(limit, recv.read_to_end(32)).await??;
        // An empty answer is "I do not have it".
        if let Some(photo) = Hash::try_from(wanted.as_slice()).ok().and_then(|hash| self.get(&hash)) {
            tokio::time::timeout(FETCH_TIMEOUT, send.write_all(&photo)).await??;
        }
        send.finish()?;
        // The other end hangs up once it has read everything.
        let _ = tokio::time::timeout(FETCH_TIMEOUT, conn.closed()).await;
        Ok(())
    }
}

async fn ask(endpoint: &Endpoint, peer: NodeId, wanted: &Hash) -> Result<Vec<u8>> {
    let conn = tokio::time::timeout(CONNECT_TIMEOUT, endpoint.connect(peer, PHOTO_ALPN)).await??;
    let (mut send, mut recv) = conn.open_bi().await?;
    send.write_all(wanted).await?;
    send.finish()?;
    let bytes = recv.read_to_end(MAX_PHOTO_BYTES).await?;
    conn.close(0u32.into(), b"");
    if hash(&bytes) != *wanted {
        bail!("not the photo that was asked for");
    }
    Ok(bytes)
}

impl ProtocolHandler for Photos {
    fn accept(&self, conn: Connection) -> Boxed<Result<()>> {
        let photos = self.clone();
        Box::pin(async move { photos.serve(conn).await })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_naming_a_photo_reads_back() {
        let photo = PhotoRef { hash: hash(b"x"), width: 640, height: 480 };
        assert_eq!(PhotoRef::parse(&photo.encode()), Some(photo));
        let hex = HEXLOWER.encode(&photo.hash);
        for text in [
            "[photo][/photo]".to_string(),
            format!("[photo]{hex} 0x480[/photo]"),
            format!("[photo]{hex} 99999x480[/photo]"),
            format!("[photo]{hex} 640x480[/photo] look"),
            format!("[photo]{}zz 640x480[/photo]", &hex[2..]),
            "hello".into(),
        ] {
            assert_eq!(PhotoRef::parse(&text), None, "{text}");
        }
        assert!(photo.encode().chars().count() < crate::net::MAX_MESSAGE_CHARS);
    }

    #[test]
    fn the_oldest_photos_go_first() {
        let photos = Photos::default();
        let first = photos.add(vec![0; MAX_PHOTO_BYTES]);
        for i in 1..=(MAX_STORED_BYTES / MAX_PHOTO_BYTES) as u8 {
            photos.add(vec![i; MAX_PHOTO_BYTES]);
        }
        assert!(photos.get(&first).is_none());
        assert!(photos.lock().bytes <= MAX_STORED_BYTES);
        // The same photo twice is one photo.
        let before = photos.lock().bytes;
        photos.add(vec![5; MAX_PHOTO_BYTES]);
        assert_eq!(photos.lock().bytes, before);
    }
}
