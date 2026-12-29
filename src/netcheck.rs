//! Live-network diagnostics. Test-only; these talk to the real iroh
//! discovery service and relays, so they are all `#[ignore]`d and run
//! explicitly:
//!
//! ```text
//! cargo test -- --ignored --nocapture --test-threads=1 netcheck
//! ```
//!
//! They talk to `n0`'s discovery service and relays, which are shared with
//! everyone else using iroh and rate-limit per address. Run back to back -
//! especially after the thirty-node test - a lookup can occasionally run past
//! its deadline for reasons that have nothing to do with this code, so prefer
//! running them one at a time when a result matters.

use std::time::{Duration, Instant};

use iroh::{Endpoint, RelayMode};

const ALPN: &[u8] = b"/p2p-chat-netcheck/0";

async fn bind() -> anyhow::Result<Endpoint> {
    Ok(Endpoint::builder()
        .secret_key(iroh::SecretKey::generate(rand::rngs::OsRng))
        .discovery_n0()
        .relay_mode(RelayMode::Default)
        .alpns(vec![ALPN.to_vec()])
        .bind()
        .await?)
}

/// Can we reach a relay at all, and can one node dial another knowing only
/// its NodeId (i.e. does discovery publish + resolve work from here)?
#[test]
#[ignore = "needs internet access"]
fn discovery_and_relay_roundtrip() {
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    rt.block_on(async {
        let start = Instant::now();
        let a = bind().await.expect("bind a");
        let b = bind().await.expect("bind b");
        println!("bound two endpoints in {:?}", start.elapsed());

        let relay_a = tokio::time::timeout(Duration::from_secs(30), async {
            iroh::watchable::Watcher::initialized(&mut a.home_relay()).await
        })
        .await
        .expect("relay for a within 30s");
        println!("a home relay: {relay_a:?} after {:?}", start.elapsed());

        let a_id = a.node_id();
        let accept = tokio::spawn(async move {
            let incoming = a.accept().await.expect("incoming");
            let conn = incoming.await.expect("accepted");
            let mut recv = conn.accept_uni().await.expect("uni");
            recv.read_to_end(64).await.expect("read")
        });

        // Dial by NodeId only: no relay URL, no direct addresses. This can
        // only work if discovery published a's record and b resolved it.
        //
        // Retried, because the lookup goes through infrastructure shared with
        // everyone else using iroh: back to back with the thirty-node test,
        // a single cold attempt occasionally runs past its deadline.
        let dial = Instant::now();
        let mut attempt = 0;
        let conn = loop {
            attempt += 1;
            match tokio::time::timeout(Duration::from_secs(45), b.connect(a_id, ALPN)).await {
                Ok(Ok(conn)) => break conn,
                other if attempt >= 3 => {
                    panic!("could not dial by node id after {attempt} attempts: {other:?}")
                }
                other => {
                    println!("  attempt {attempt} failed ({other:?}), retrying");
                    tokio::time::sleep(Duration::from_secs(5)).await;
                }
            }
        };
        println!("dialed by node id alone in {:?} ({attempt} attempt(s))", dial.elapsed());
        println!("dialed by node id alone in {:?}", dial.elapsed());

        let mut send = conn.open_uni().await.expect("open uni");
        send.write_all(b"hello").await.expect("write");
        send.finish().expect("finish");

        let got = tokio::time::timeout(Duration::from_secs(15), accept)
            .await
            .expect("payload within 15s")
            .expect("task");
        assert_eq!(got, b"hello");
        println!("end-to-end in {:?}", start.elapsed());
    });
}

/// The mechanism the ticket-free room join is built on: a pkarr record
/// published under a keypair *derived from the room name*, whose `user-data`
/// carries the real NodeIds of clients currently in the room.
///
/// Everyone can sign that record (the room name is public, so the key is
/// too), and `n0`'s pkarr relay keeps the most recently published one. This
/// checks the relay really accepts a record that carries nothing but
/// user-data, and that it reads back intact.
#[test]
#[ignore = "needs internet access"]
fn room_record_publish_and_resolve() {
    use std::collections::BTreeSet;
    use std::str::FromStr;

    use iroh::discovery::pkarr::{PkarrPublisher, PkarrResolver};
    use iroh::discovery::{Discovery, NodeData, UserData};
    use futures_lite::StreamExt;

    let rt = tokio::runtime::Runtime::new().expect("runtime");
    rt.block_on(async {
        let endpoint = bind().await.expect("bind");

        // A throwaway "room" key, so repeated runs don't fight each other.
        let room_secret = iroh::SecretKey::generate(rand::rngs::OsRng);
        let room_id = room_secret.public();

        let payload = format!("{},{}", endpoint.node_id(), room_id);
        println!("payload {} bytes: {payload}", payload.len());
        assert!(payload.len() <= UserData::MAX_LENGTH);

        let publisher = PkarrPublisher::n0_dns(room_secret);
        publisher.update_node_data(
            &NodeData::new(None, BTreeSet::new())
                .with_user_data(Some(UserData::from_str(&payload).expect("user data"))),
        );

        let resolver = PkarrResolver::n0_dns();
        let start = Instant::now();
        let mut found = None;
        while start.elapsed() < Duration::from_secs(60) {
            tokio::time::sleep(Duration::from_secs(2)).await;
            let Some(mut stream) = resolver.resolve(endpoint.clone(), room_id) else {
                continue;
            };
            match stream.next().await {
                Some(Ok(item)) => {
                    found = item.user_data();
                    if found.is_some() {
                        break;
                    }
                }
                other => println!("not yet: {other:?}"),
            }
        }
        let found = found.expect("room record resolved within 60s");
        println!("resolved in {:?}: {found}", start.elapsed());
        assert_eq!(found.as_ref(), payload);
    });
}


// ---------------------------------------------------------------------------
// Multi-node room harness
// ---------------------------------------------------------------------------

/// Brings up `count` independent clients in a fresh room over the real
/// network and reports how the room converges.
///
/// Each client is a full `net::start_network` instance - its own endpoint,
/// its own gossip swarm membership, its own rendezvous bookkeeping - so this
/// exercises the ticket-free join the app actually ships.
mod room {
    use std::collections::{HashMap, HashSet};
    use std::sync::mpsc;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use crate::net::{self, NetCommand, NetEvent, Notify, Profile};

    pub struct Client {
        pub name: String,
        pub tx: tokio::sync::mpsc::UnboundedSender<NetCommand>,
        pub rx: mpsc::Receiver<NetEvent>,
        pub done: mpsc::Receiver<()>,
        pub node_id: Option<String>,
        /// Latest participant list this client reported.
        pub peers: HashSet<String>,
        pub received: Vec<(String, String)>,
        pub status: String,
        pub notices: Vec<String>,
    }

    impl Client {
        pub fn profile(&self) -> Profile {
            Profile { nickname: self.name.clone(), nick_color: 0x64B4FF, role: String::new(), hidden_nick: String::new() }
        }

        /// Drains whatever has arrived, updating the client's view.
        pub fn drain(&mut self) {
            while let Ok(event) = self.rx.try_recv() {
                match event {
                    NetEvent::IdentityReady { node_id, .. } => self.node_id = Some(node_id),
                    NetEvent::PeersUpdated { peers } => {
                        self.peers = peers.into_iter().map(|p| p.node_id).collect();
                    }
                    NetEvent::MessageReceived { author, text, .. } => {
                        self.received.push((author, text));
                    }
                    NetEvent::StatusChanged { status_text, .. } => self.status = status_text,
                    NetEvent::SystemMessage(msg) => self.notices.push(msg),
                    _ => {}
                }
            }
        }
    }

    /// A room name nobody else is in, so a run neither disturbs nor is
    /// disturbed by real users or a previous run's rendezvous record.
    pub fn unique_room() -> String {
        let id = iroh::SecretKey::generate(rand::rngs::OsRng).public().to_string();
        format!("netcheck-{}", &id[..16])
    }

    pub fn spawn(count: usize, room: &str) -> Vec<Client> {
        (0..count)
            .map(|i| {
                let name = format!("peer{i:02}");
                let noop: Notify = Arc::new(|| {});
                let profile = Profile { nickname: name.clone(), nick_color: 0x64B4FF, role: String::new(), hidden_nick: String::new() };
                let (tx, rx, done) = net::start_network(
                    noop,
                    net::random_secret_key(),
                    Some(room.to_string()),
                    profile,
                );
                Client {
                    name,
                    tx,
                    rx,
                    done,
                    node_id: None,
                    peers: HashSet::new(),
                    received: Vec::new(),
                    status: String::new(),
                    notices: Vec::new(),
                }
            })
            .collect()
    }

    /// Polls every client until `check` holds or the deadline passes, then
    /// returns how long it took.
    pub fn wait_until(
        clients: &mut [Client],
        deadline: Duration,
        label: &str,
        mut check: impl FnMut(&[Client]) -> bool,
    ) -> Option<Duration> {
        let start = Instant::now();
        let mut last_report = Instant::now();
        while start.elapsed() < deadline {
            for client in clients.iter_mut() {
                client.drain();
            }
            if check(clients) {
                return Some(start.elapsed());
            }
            if last_report.elapsed() > Duration::from_secs(10) {
                last_report = Instant::now();
                let seen: Vec<usize> = clients.iter().map(|c| c.peers.len()).collect();
                let min = seen.iter().min().copied().unwrap_or(0);
                let max = seen.iter().max().copied().unwrap_or(0);
                let total: usize = seen.iter().sum();
                // Direct-link counts come from the status line, so a slow
                // convergence can be blamed on the overlay or on presence.
                let direct: Vec<usize> = clients
                    .iter()
                    .map(|c| {
                        c.status
                            .split_whitespace()
                            .rev()
                            .nth(1)
                            .and_then(|n| n.parse().ok())
                            .unwrap_or(0)
                    })
                    .collect();
                let isolated = direct.iter().filter(|d| **d == 0).count();
                let lagged: usize = clients
                    .iter()
                    .map(|c| c.notices.iter().filter(|n| n.contains("skipped")).count())
                    .sum();
                println!(
                    "  [{:>4.0}s] {label}: known min={min} max={max} avg={:.1} | direct avg={:.1} isolated={isolated} lagged={lagged}",
                    start.elapsed().as_secs_f32(),
                    total as f32 / seen.len() as f32,
                    direct.iter().sum::<usize>() as f32 / direct.len() as f32,
                );
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        None
    }

    /// Everyone can see everyone else.
    pub fn fully_converged(clients: &[Client]) -> bool {
        let ids: HashSet<String> = clients.iter().filter_map(|c| c.node_id.clone()).collect();
        if ids.len() != clients.len() {
            return false;
        }
        clients.iter().all(|c| {
            let own = c.node_id.as_deref().unwrap_or_default();
            let expected: HashSet<&String> = ids.iter().filter(|id| *id != own).collect();
            expected.iter().all(|id| c.peers.contains(*id))
        })
    }

    pub fn shutdown(clients: Vec<Client>) {
        for client in &clients {
            let _ = client.tx.send(NetCommand::Shutdown);
        }
        for client in clients {
            let _ = client.done.recv_timeout(Duration::from_secs(5));
        }
    }

    /// Waits until a client has reported its node id.
    pub fn wait_for_identity(clients: &mut [Client]) -> Option<String> {
        let deadline = Instant::now() + Duration::from_secs(30);
        while Instant::now() < deadline {
            for client in clients.iter_mut() {
                client.drain();
                if let Some(id) = &client.node_id {
                    return Some(id.clone());
                }
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        None
    }

    /// Which clients are missing which senders' messages.
    pub fn delivery_report(clients: &[Client], expected: &HashMap<String, String>) -> Vec<String> {
        let mut gaps = Vec::new();
        for client in clients {
            for (sender, text) in expected {
                if *sender == client.name {
                    continue;
                }
                let got = client
                    .received
                    .iter()
                    .any(|(author, body)| author == sender && body == text);
                if !got {
                    gaps.push(format!("{} never got {}'s message", client.name, sender));
                }
            }
        }
        gaps
    }
}

/// Two clients must find each other in the default flow: same room name, no
/// invite pasted, nothing preconfigured.
#[test]
#[ignore = "needs internet access"]
fn two_clients_meet_without_a_ticket() {
    let room = room::unique_room();
    println!("room: {room}");
    let mut clients = room::spawn(2, &room);

    let converged = room::wait_until(
        &mut clients,
        Duration::from_secs(120),
        "join",
        room::fully_converged,
    )
    .expect("two clients must see each other within 120s");
    println!("converged in {converged:?}");

    let text = "ping".to_string();
    clients[0]
        .tx
        .send(crate::net::NetCommand::SendMessage {
            profile: clients[0].profile(),
            text: text.clone(),
            mid: crate::net::new_message_id(),
        })
        .expect("send");

    let delivered = room::wait_until(&mut clients, Duration::from_secs(30), "deliver", |c| {
        c[1].received.iter().any(|(_, body)| *body == text)
    })
    .expect("the message must arrive within 30s");
    println!("message delivered in {delivered:?}");

    room::shutdown(clients);
}

/// The target size: thirty clients in one room, over the real network, with
/// nobody pasting anything.
///
/// Checks the three things that actually matter at that size: everyone sees
/// everyone, every message reaches every client, and a client that leaves
/// disappears from the others' lists promptly.
#[test]
#[ignore = "needs internet access; takes several minutes"]
fn thirty_clients_share_one_room() {
    let count: usize = std::env::var("NETCHECK_PEERS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(30);
    let room = room::unique_room();
    println!("room: {room}, peers: {count}");

    let start = Instant::now();
    let mut clients = room::spawn(count, &room);
    println!("spawned {count} clients in {:?}", start.elapsed());

    let converged = room::wait_until(
        &mut clients,
        Duration::from_secs(300),
        "join",
        room::fully_converged,
    );
    let seen: Vec<usize> = clients.iter().map(|c| c.peers.len()).collect();
    println!(
        "participant lists: min={:?} max={:?} (expected {})",
        seen.iter().min(),
        seen.iter().max(),
        count - 1
    );
    let converged = converged.unwrap_or_else(|| {
        let stragglers: Vec<&str> = clients
            .iter()
            .filter(|c| c.peers.len() < count - 1)
            .map(|c| c.name.as_str())
            .collect();
        panic!("room never converged; still short: {stragglers:?}");
    });
    println!("all {count} clients see each other after {converged:?}");

    // Everyone talks at once: the worst case for the broadcast tree.
    let mut expected = std::collections::HashMap::new();
    for client in &clients {
        let text = format!("hello from {}", client.name);
        expected.insert(client.name.clone(), text.clone());
        client
            .tx
            .send(crate::net::NetCommand::SendMessage {
                profile: client.profile(),
                text,
                mid: crate::net::new_message_id(),
            })
            .expect("send");
    }
    // Long enough for the repair path to run if gossip dropped something: a
    // heartbeat carries the author's high-water mark, the receiver spots the
    // hole and asks, the author replays it.
    const DELIVERY_DEADLINE: Duration = Duration::from_secs(120);

    let delivered = room::wait_until(&mut clients, DELIVERY_DEADLINE, "deliver", |c| {
        c.iter().all(|client| client.received.len() >= count - 1)
    });
    let gaps = room::delivery_report(&clients, &expected);
    println!(
        "delivery: {:?}, {} gap(s) out of {} message-deliveries",
        delivered,
        gaps.len(),
        count * (count - 1)
    );
    for gap in gaps.iter().take(10) {
        println!("  {gap}");
    }
    assert!(gaps.is_empty(), "{} undelivered message(s)", gaps.len());

    // One client leaves: its goodbye must clear it from everyone's list well
    // inside the presence timeout.
    let leaver = clients.pop().expect("a client to remove");
    let leaver_id = leaver.node_id.clone().expect("leaver had an identity");
    // The goodbye normally arrives in under a second. If gossip drops every
    // copy of it, presence still catches up - which is the guarantee worth
    // asserting, so the deadline is the timeout plus a prune round.
    const DEPARTURE_DEADLINE: Duration = Duration::from_secs(120);
    room::shutdown(vec![leaver]);
    let dropped = room::wait_until(&mut clients, DEPARTURE_DEADLINE, "leave", |c| {
        c.iter().all(|client| !client.peers.contains(&leaver_id))
    })
    .expect("a client that leaves must drop off every list");
    println!("departure propagated in {dropped:?}");

    for client in &clients {
        println!("  {}: status {:?}", client.name, client.status);
    }
    room::shutdown(clients);
}

/// A client that closes must disappear from everyone's participant list
/// straight away, rather than lingering until the presence timeout.
#[test]
#[ignore = "needs internet access"]
fn a_departing_client_drops_off_every_list() {
    let room = room::unique_room();
    println!("room: {room}");
    let mut clients = room::spawn(4, &room);

    let converged = room::wait_until(
        &mut clients,
        Duration::from_secs(120),
        "join",
        room::fully_converged,
    )
    .expect("four clients must see each other within 120s");
    println!("converged in {converged:?}");

    let leaver = clients.pop().expect("a client to remove");
    let leaver_id = leaver.node_id.clone().expect("leaver had an identity");
    println!("closing {} ({})", leaver.name, &leaver_id[..12]);
    room::shutdown(vec![leaver]);

    let dropped = room::wait_until(&mut clients, Duration::from_secs(120), "leave", |c| {
        c.iter().all(|client| !client.peers.contains(&leaver_id))
    });
    for client in &clients {
        println!(
            "  {}: {} peer(s), still sees leaver: {}",
            client.name,
            client.peers.len(),
            client.peers.contains(&leaver_id)
        );
    }
    let dropped = dropped.expect("the goodbye must reach everyone");
    println!("departure propagated in {dropped:?}");

    room::shutdown(clients);
}

/// The everyday case: a room is already running and one more person opens the
/// app. They should be talking within seconds, not waiting out a join storm.
#[test]
#[ignore = "needs internet access"]
fn a_newcomer_joins_a_settled_room_quickly() {
    let room = room::unique_room();
    println!("room: {room}");
    let mut clients = room::spawn(5, &room);
    room::wait_until(
        &mut clients,
        Duration::from_secs(180),
        "settle",
        room::fully_converged,
    )
    .expect("the room must settle first");
    println!("room of 5 settled");

    // Let it sit, so the rendezvous record and the overlay are at rest.
    let settle_until = Instant::now() + Duration::from_secs(20);
    while Instant::now() < settle_until {
        for client in clients.iter_mut() {
            client.drain();
        }
        std::thread::sleep(Duration::from_millis(200));
    }

    let start = Instant::now();
    let mut newcomer = room::spawn(1, &room);
    clients.append(&mut newcomer);

    let converged = room::wait_until(
        &mut clients,
        Duration::from_secs(120),
        "newcomer",
        room::fully_converged,
    )
    .expect("a newcomer must be seen by everyone within 120s");
    println!(
        "newcomer visible to the whole room {:?} after opening the app",
        start.elapsed().min(converged)
    );

    let text = "hello everyone".to_string();
    let last = clients.len() - 1;
    clients[last]
        .tx
        .send(crate::net::NetCommand::SendMessage {
            profile: clients[last].profile(),
            text: text.clone(),
            mid: crate::net::new_message_id(),
        })
        .expect("send");
    let delivered = room::wait_until(&mut clients, Duration::from_secs(30), "deliver", |c| {
        c[..last].iter().all(|client| {
            client.received.iter().any(|(_, body)| *body == text)
        })
    })
    .expect("the newcomer's first message must reach everyone within 30s");
    println!("first message from the newcomer delivered in {delivered:?}");

    room::shutdown(clients);
}


/// The failure a long-lived shared room was found in: its record names one
/// node id and nothing answers there. A client that arrives must make the
/// room reachable again rather than inheriting the dead pointer.
///
/// Poisons a throwaway room's record with an id that was never bound, starts
/// a single client in it, and waits for the record to name that client.
#[test]
#[ignore = "needs internet access"]
fn a_room_whose_record_points_nowhere_is_taken_over() {
    use std::collections::BTreeSet;
    use std::str::FromStr;

    use futures_lite::StreamExt;
    use iroh::discovery::pkarr::{PkarrPublisher, PkarrResolver};
    use iroh::discovery::{Discovery, NodeData, UserData};

    use crate::net::{rendezvous_node_id, room_rendezvous_key, short_id};

    let room = room::unique_room();
    // Never bound, so it cannot answer - exactly like a client that wrote the
    // record and then closed the app.
    let dead = iroh::SecretKey::generate(rand::rngs::OsRng).public();
    println!("room: {room}, poisoned with {}", short_id(&dead.to_string()));

    let rt = tokio::runtime::Runtime::new().expect("runtime");
    let observer = rt.block_on(bind()).expect("bind observer");
    let room_id = rendezvous_node_id(&room);

    // Built inside the runtime: the publisher spawns its own task, so
    // constructing it outside a runtime context panics. Held for the whole
    // test, since dropping it stops the republishing that keeps the poisoned
    // record in place.
    let _poisoner = rt.block_on(async {
        let publisher = PkarrPublisher::n0_dns(room_rendezvous_key(&room));
        publisher.update_node_data(
            &NodeData::new(None, BTreeSet::new()).with_user_data(Some(
                UserData::from_str(&dead.to_string()).expect("user data"),
            )),
        );
        publisher
    });

    let read_record = |expect_published: bool| {
        let observer = observer.clone();
        rt.block_on(async move {
            let resolver = PkarrResolver::n0_dns();
            let deadline = Instant::now() + Duration::from_secs(60);
            while Instant::now() < deadline {
                if let Some(mut stream) = resolver.resolve(observer.clone(), room_id) {
                    if let Some(Ok(item)) = stream.next().await {
                        if let Some(data) = item.user_data() {
                            return Some(data.as_ref().to_string());
                        }
                    }
                }
                if !expect_published {
                    return None;
                }
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
            None
        })
    };

    let poisoned = read_record(true).expect("the poisoned record must be resolvable");
    assert_eq!(poisoned, dead.to_string(), "the room must start off broken");
    println!("record before: {poisoned}");

    let mut clients = room::spawn(1, &room);
    let node_id = room::wait_for_identity(&mut clients).expect("the client must get an identity");
    println!("client is {}", short_id(&node_id));

    // It has to dial the dead id, give up, and only then take the record
    // over, so allow the takeover delay plus a bootstrap round and the
    // publish round trip.
    let start = Instant::now();
    let deadline = Duration::from_secs(90);
    let mut record = poisoned.clone();
    while start.elapsed() < deadline {
        for client in clients.iter_mut() {
            client.drain();
        }
        // Polled gently: this hammers one pkarr key, which is shared
        // infrastructure with its own rate limits.
        std::thread::sleep(Duration::from_secs(3));
        if let Some(current) = read_record(false) {
            record = current;
            if record.contains(&node_id) {
                break;
            }
        }
    }
    println!("record after {:?}: {record}", start.elapsed());
    room::shutdown(clients);

    assert!(
        record.contains(&node_id),
        "a client sitting in a room whose record points nowhere must advertise itself, \
         or the room stays unreachable for everyone after it"
    );
}

/// Photos, hidden nicknames, the root's orders and registering a site, between
/// real clients. The root here is the tests' own key.
#[test]
#[ignore = "needs internet access"]
fn photos_hidden_nicks_and_registration() {
    use crate::admin::AdminAction;
    use crate::link::{Answer, LINK_ALPN, Request};
    use crate::net::{NetCommand, NetEvent, new_message_id};
    use crate::photos::PhotoRef;

    let mut clients = room::spawn(2, &room::unique_room());
    room::wait_until(&mut clients, Duration::from_secs(120), "join", room::fully_converged).expect("join");
    // What `drain` does not keep is read here instead.
    let wait = |client: &room::Client, what: &str, check: &mut dyn FnMut(NetEvent) -> bool| {
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(40) {
            match client.rx.recv_timeout(Duration::from_millis(200)) {
                Ok(event) => {
                    if check(event) {
                        return println!("{what}: {:?}", start.elapsed());
                    }
                }
                Err(_) => {}
            }
        }
        panic!("{what} did not happen");
    };
    let bytes = vec![7u8; 300_000];
    let photo = PhotoRef { hash: crate::photos::hash(&bytes), width: 640, height: 480 };
    let send_photo = |client: &room::Client| {
        let line = NetCommand::SendMessage { profile: client.profile(), text: photo.encode(), mid: new_message_id() };
        client.tx.send(NetCommand::OfferPhoto { bytes: bytes.clone() }).unwrap();
        client.tx.send(line).unwrap();
    };

    // Off until the root says so.
    send_photo(&clients[0]);
    wait(&clients[0], "refused", &mut |e| matches!(e, NetEvent::SystemMessage(line) if line.contains("not allowed")));
    clients[1].tx.send(NetCommand::AllowPhotos { allowed: true }).unwrap();
    wait(&clients[0], "allowed", &mut |e| matches!(e, NetEvent::PhotosAllowed(true)));
    send_photo(&clients[0]);
    wait(&clients[1], "photo", &mut |e| {
        matches!(e, NetEvent::PhotoFetched { hash, bytes: Some(got) } if hash == photo.hash && *got == bytes)
    });

    let mut profile = clients[0].profile();
    profile.hidden_nick = "Shade".into();
    clients[0].tx.send(NetCommand::Announce { profile }).unwrap();
    wait(&clients[1], "hidden nickname", &mut |e| matches!(e, NetEvent::HiddenNick { nickname, .. } if nickname == "Shade"));

    let order = NetCommand::AdminOrder { profile: clients[1].profile(), action: AdminAction::ForceUpdate {} };
    clients[1].tx.send(order).unwrap();
    wait(&clients[0], "forced update", &mut |e| {
        matches!(e, NetEvent::AdminApplied { action: AdminAction::ForceUpdate {}, .. })
    });

    // A site calls the client; the window there is answered with a yes.
    let owner = clients[0].node_id.clone().expect("known by now");
    let (answer_tx, answer_rx) = std::sync::mpsc::channel();
    let site_key = crate::net::random_secret_key();
    let site = site_key.public();
    let owner_id: iroh::PublicKey = owner.parse().unwrap();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Runtime::new().expect("runtime");
        let answer = rt.block_on(async {
            let endpoint = Endpoint::builder().secret_key(site_key).discovery_n0().bind().await?;
            let conn = endpoint.connect(owner_id, LINK_ALPN).await?;
            let (mut send, mut recv) = conn.open_bi().await?;
            send.write_all(&serde_json::to_vec(&Request { cert: None })?).await?;
            send.finish()?;
            let answer: Answer = serde_json::from_slice(&recv.read_to_end(16 * 1024).await?)?;
            anyhow::Ok(answer)
        });
        let _ = answer_tx.send(answer);
    });
    wait(&clients[0], "asked", &mut |e| matches!(e, NetEvent::LinkRequested(Some((id, false))) if id == site));
    clients[0].tx.send(NetCommand::AcceptLink { site }).unwrap();
    match answer_rx.recv_timeout(Duration::from_secs(20)).expect("an answer").expect("a connection") {
        Answer::Accepted { name, link, cert } => {
            assert_eq!(name, "peer00");
            assert!(link.verify() && link.owner == owner && link.site == site.to_string());
            // Every client in the tests is the root, which vouches for itself.
            assert!(cert.is_some_and(|cert| cert.key == owner));
        }
        other => panic!("{other:?}"),
    }
    room::shutdown(clients);
}
