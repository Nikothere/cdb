//! Unit checks for key derivation, room naming, the invite ticket and - most
//! importantly - the signed wire format.

use super::*;

/// A room name to exercise the room plumbing with. Nothing special about it:
/// there is no default room any more, so every test picks its own.
const TEST_ROOM: &str = "Dev";

fn profile(nickname: &str) -> Profile {
    Profile { nickname: nickname.into(), nick_color: 0x64B4FF, role: String::new(), hidden_nick: String::new() }
}

// ---------------------------------------------------------------------------
// Identity
// ---------------------------------------------------------------------------

#[test]
fn seed_derivation_is_deterministic_and_changeable() {
    let k1 = secret_key_from_seed("niko-home");
    let k2 = secret_key_from_seed("niko-home");
    let k3 = secret_key_from_seed("niko-work");
    assert_eq!(k1.public(), k2.public());
    assert_ne!(k1.public(), k3.public());
}

#[test]
fn hex_seed_is_parsed_directly() {
    let hex_key = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    let k1 = secret_key_from_seed(hex_key);
    let k2 = secret_key_from_seed(&hex_key.to_uppercase());
    assert_eq!(k1.public(), k2.public());
    assert_eq!(secret_key_to_hex(&k1), hex_key);
}

#[test]
fn random_keys_are_not_derived_from_the_clock() {
    // Two keys minted back to back must differ. The old build derived its
    // "random" key from the time, the pid and a thread id, which is both
    // guessable and collides for calls inside the same nanosecond.
    let a = random_secret_key();
    let b = random_secret_key();
    assert_ne!(a.public(), b.public());
}

#[test]
fn a_generated_identity_is_handed_back_for_persisting() {
    // No seed and nothing stored: a key is generated and returned so the
    // caller can write it down, or the user's Peer ID would change on every
    // launch.
    let (key, to_persist) = resolve_identity("", "");
    let hex = to_persist.expect("a freshly generated key must be persisted");
    assert_eq!(secret_key_from_hex(&hex).map(|k| k.public()), Some(key.public()));

    // Next launch reuses it and has nothing new to save.
    let (same, to_persist) = resolve_identity("", &hex);
    assert_eq!(same.public(), key.public());
    assert!(to_persist.is_none());

    // An explicit seed always wins over the stored key.
    let (seeded, to_persist) = resolve_identity("my-seed", &hex);
    assert_eq!(seeded.public(), secret_key_from_seed("my-seed").public());
    assert!(to_persist.is_none());
}

#[test]
fn key_derivation_is_domain_separated() {
    // Same text, different purposes, unrelated keys - so knowing a room name
    // tells you nothing about anyone's identity key.
    assert_ne!(
        secret_key_from_seed(TEST_ROOM).public(),
        rendezvous_node_id(TEST_ROOM)
    );
    assert_ne!(
        topic_id_from_room(TEST_ROOM).as_bytes(),
        rendezvous_node_id(TEST_ROOM).as_bytes()
    );
}

// ---------------------------------------------------------------------------
// Rooms
// ---------------------------------------------------------------------------

#[test]
fn rooms_are_matched_case_and_whitespace_insensitively() {
    // Three spellings that look the same in the participant list must not be
    // three silently separate rooms.
    for name in ["Dev", "  dev  ", "DEV"] {
        assert_eq!(topic_id_from_room(name), topic_id_from_room(TEST_ROOM), "{name}");
        assert_eq!(rendezvous_node_id(name), rendezvous_node_id(TEST_ROOM), "{name}");
    }
    assert_ne!(topic_id_from_room("Other"), topic_id_from_room(TEST_ROOM));
}

#[test]
fn an_empty_name_is_no_room_at_all() {
    // There is no room to fall back to: a client with no room joins no
    // topic, and the UI says so rather than quietly putting everyone
    // together in a shared one.
    assert_eq!(normalize_room(""), "");
    assert_eq!(normalize_room("   "), "");
    assert_eq!(room_or_none(None), None);
    assert_eq!(room_or_none(Some("   ")), None);
    assert_eq!(room_or_none(Some("  Dev  ")), Some("Dev".to_string()));
}

#[test]
fn a_room_name_cannot_be_overlong_or_carry_control_characters() {
    let hostile = format!("ro\u{1b}[2Jom\n{}", "x".repeat(500));
    let normalized = normalize_room(&hostile);
    assert!(normalized.chars().count() <= MAX_ROOM_CHARS);
    assert!(!normalized.chars().any(char::is_control));
}

// ---------------------------------------------------------------------------
// Invite tickets
// ---------------------------------------------------------------------------

#[test]
fn the_invite_code_is_the_same_every_time() {
    // Same spelling, same code - including across restarts, since nothing in
    // it depends on this node's identity or addresses.
    let code = invite_ticket_for_room(TEST_ROOM);
    assert_eq!(code, invite_ticket_for_room(TEST_ROOM));
    assert_eq!(code, invite_ticket_for_room("  Dev  "));
    assert_ne!(code, invite_ticket_for_room("Other"));

    let decoded = Ticket::decode(&code).expect("decode invite");
    assert_eq!(decoded.room, TEST_ROOM);
    assert_eq!(decoded.topic, topic_id_from_room(TEST_ROOM));
}

#[test]
fn codes_for_differently_spelled_names_land_in_the_same_room() {
    // A code carries the inviter's spelling, so "dev" and "Dev" give
    // different strings - but they must put everyone in one room, not two.
    let a = Ticket::decode(&invite_ticket_for_room("Dev")).expect("decode");
    let b = Ticket::decode(&invite_ticket_for_room("  dev ")).expect("decode");
    assert_eq!(a.topic, b.topic);
    assert_eq!(room_key(&a.room), room_key(&b.room));
}

#[test]
fn a_ticket_whose_topic_contradicts_its_room_is_refused() {
    // Otherwise a crafted ticket could put someone in a topic that has
    // nothing to do with the room name their UI shows them.
    let ticket = Ticket {
        v: PROTOCOL_VERSION,
        topic: topic_id_from_room("somewhere-else"),
        room: TEST_ROOM.into(),
        peers: Vec::new(),
    };
    let encoded = ticket.encode().expect("encode");
    assert!(Ticket::decode(&encoded).is_err());
}

#[test]
fn a_ticket_cannot_make_us_dial_an_unbounded_number_of_peers() {
    let peers: Vec<NodeAddr> = (0..30)
        .map(|i| NodeAddr::new(secret_key_from_seed(&format!("peer-{i}")).public()))
        .collect();
    let ticket = Ticket {
        v: PROTOCOL_VERSION,
        topic: topic_id_from_room(TEST_ROOM),
        room: TEST_ROOM.into(),
        peers,
    };
    let decoded = Ticket::decode(&ticket.encode().expect("encode")).expect("decode");
    assert_eq!(decoded.peers.len(), MAX_TICKET_PEERS);
}

#[test]
fn garbage_tickets_are_rejected_without_panicking() {
    for input in [
        "",
        "p2pchat:",
        "p2pchat:!!!!",
        "not a ticket at all",
        &format!("p2pchat:{}", "A".repeat(MAX_TICKET_CHARS + 10)),
    ] {
        assert!(Ticket::decode(input).is_err(), "{input:?} should not decode");
    }
}

// ---------------------------------------------------------------------------
// The signed wire format
// ---------------------------------------------------------------------------

#[test]
fn a_signed_message_round_trips() {
    let topic = topic_id_from_room(TEST_ROOM);
    let key = secret_key_from_seed("author");
    let bytes = encode_message(&topic, &key, &profile("Niko"), 1, 1, WireKind::Chat { text: "hello".into(), mid: String::new() })
        .expect("encode");

    let verified = verify_message(&topic, &bytes).expect("verify");
    assert_eq!(verified.author, key.public());
    assert_eq!(verified.nickname, "Niko");
    assert!(matches!(verified.kind, WireKind::Chat { ref text, .. } if text == "hello"));
}

#[test]
fn a_peer_cannot_post_under_someone_elses_node_id() {
    // The whole point of the signature. The old build read `sender_id`
    // straight off the wire, so any participant could speak as anyone.
    let topic = topic_id_from_room(TEST_ROOM);
    let victim = secret_key_from_seed("victim").public();
    let attacker = secret_key_from_seed("attacker");

    let bytes =
        encode_message(&topic, &attacker, &profile("Mallory"), 1, 1, WireKind::Chat { text: "hi".into(), mid: String::new() })
            .expect("encode");
    let mut envelope: Envelope = serde_json::from_slice(&bytes).expect("parse");

    // Claim the victim's id, keeping the (valid, but wrong-key) signature.
    envelope.from = victim.to_string();
    let forged = serde_json::to_vec(&envelope).expect("re-encode");
    assert!(verify_message(&topic, &forged).is_err());

    // Tampering with the body is caught too.
    let mut envelope: Envelope = serde_json::from_slice(&bytes).expect("parse");
    envelope.kind = WireKind::Chat { text: "transfer all your money".into(), mid: String::new() };
    let tampered = serde_json::to_vec(&envelope).expect("re-encode");
    assert!(verify_message(&topic, &tampered).is_err());

    // ...as is a nickname swap, which the display name is taken from.
    let mut envelope: Envelope = serde_json::from_slice(&bytes).expect("parse");
    envelope.nickname = "Niko".into();
    let renamed = serde_json::to_vec(&envelope).expect("re-encode");
    assert!(verify_message(&topic, &renamed).is_err());
}

#[test]
fn a_message_cannot_be_replayed_into_another_room() {
    let key = secret_key_from_seed("author");
    let bytes = encode_message(
        &topic_id_from_room(TEST_ROOM),
        &key,
        &profile("Niko"),
        1,
        1,
        WireKind::Chat { text: "secret".into(), mid: String::new() },
    )
    .expect("encode");

    // The signature covers the topic, so the same bytes do not verify
    // elsewhere.
    assert!(verify_message(&topic_id_from_room("Other"), &bytes).is_err());
}

#[test]
fn a_stale_message_is_dropped() {
    let topic = topic_id_from_room(TEST_ROOM);
    let key = secret_key_from_seed("author");
    let bytes =
        encode_message(&topic, &key, &profile("Niko"), 1, 1, WireKind::Chat { text: "old news".into(), mid: String::new() })
            .expect("encode");
    let mut envelope: Envelope = serde_json::from_slice(&bytes).expect("parse");

    // Re-sign it with a timestamp well outside the accepted window, so this
    // tests the freshness check rather than the signature check.
    envelope.ts = now_millis() - (MAX_CLOCK_SKEW.as_millis() as u64) - 60_000;
    let input = signing_input(&Signed {
        topic: &topic,
        v: envelope.v,
        from: &envelope.from,
        ts: envelope.ts,
        session: envelope.session,
        seq: envelope.seq,
        nickname: &envelope.nickname,
        nick_color: envelope.nick_color,
        role: &envelope.role,
        kind: &envelope.kind,
    });
    envelope.sig = BASE32_NOPAD.encode(&key.sign(&input).to_bytes());

    let stale = serde_json::to_vec(&envelope).expect("re-encode");
    assert!(verify_message(&topic, &stale).is_err());
}

#[test]
fn a_message_from_another_protocol_version_is_ignored() {
    let topic = topic_id_from_room(TEST_ROOM);
    let key = secret_key_from_seed("author");
    let bytes = encode_message(&topic, &key, &profile("Niko"), 1, 0, WireKind::Announce).expect("encode");
    let mut envelope: Envelope = serde_json::from_slice(&bytes).expect("parse");
    envelope.v = PROTOCOL_VERSION + 1;
    let other = serde_json::to_vec(&envelope).expect("re-encode");
    assert!(verify_message(&topic, &other).is_err());
}

#[test]
fn oversized_nicknames_and_messages_are_refused() {
    let topic = topic_id_from_room(TEST_ROOM);
    let key = secret_key_from_seed("author");

    // Oversized input is trimmed on the way out...
    let long_nick = "n".repeat(MAX_NICKNAME_CHARS * 4);
    let bytes = encode_message(
        &topic,
        &key,
        &Profile { nickname: long_nick, nick_color: 1, role: String::new(), hidden_nick: String::new() },
        1,
        0,
        WireKind::Announce,
    )
    .expect("encode");
    let verified = verify_message(&topic, &bytes).expect("verify");
    assert_eq!(verified.nickname.chars().count(), MAX_NICKNAME_CHARS);

    // ...and a hand-built oversized message is rejected on the way in,
    // rather than reaching the renderer.
    let mut envelope: Envelope = serde_json::from_slice(&bytes).expect("parse");
    envelope.kind = WireKind::Chat { text: "x".repeat(MAX_TEXT_CHARS + 1), mid: String::new() };
    let huge = serde_json::to_vec(&envelope).expect("re-encode");
    assert!(verify_message(&topic, &huge).is_err());
}

#[test]
fn control_characters_never_reach_the_chat_log() {
    let topic = topic_id_from_room(TEST_ROOM);
    let key = secret_key_from_seed("author");
    let bytes = encode_message(
        &topic,
        &key,
        &Profile { nickname: "Ni\nko\u{1b}[31m".into(), nick_color: 1, role: String::new(), hidden_nick: String::new() },
        1,
        1,
        WireKind::Chat { text: "line one\nline two\u{7}".into(), mid: String::new() },
    )
    .expect("encode");

    let verified = verify_message(&topic, &bytes).expect("verify");
    assert!(!verified.nickname.chars().any(char::is_control), "{:?}", verified.nickname);
    match verified.kind {
        WireKind::Chat { text, .. } => assert!(!text.chars().any(char::is_control), "{text:?}"),
        other => panic!("expected chat, got {other:?}"),
    }
}

#[test]
fn a_signed_message_still_cannot_exceed_the_gossip_limit() {
    // A full-length message plus the envelope has to fit in what gossip will
    // carry, or the longest messages the UI allows would never be delivered.
    let topic = topic_id_from_room(TEST_ROOM);
    let key = secret_key_from_seed("author");
    let text: String = std::iter::repeat('\u{4e2d}').take(MAX_TEXT_CHARS).collect();
    let bytes = encode_message(
        &topic,
        &key,
        &Profile { nickname: "n".repeat(MAX_NICKNAME_CHARS), nick_color: 0xFFFFFF, role: String::new(), hidden_nick: String::new() },
        1,
        1,
        // With an id on it, as a real message has: the ceiling has to hold
        // for what actually goes on the wire.
        WireKind::Chat { text, mid: new_message_id() },
    )
    .expect("a maximum-length message must be encodable");
    assert!(
        bytes.len() <= MAX_GOSSIP_MESSAGE_SIZE,
        "{} bytes exceeds the {MAX_GOSSIP_MESSAGE_SIZE} gossip limit",
        bytes.len()
    );
}

#[test]
fn malformed_payloads_are_rejected_without_panicking() {
    let topic = topic_id_from_room(TEST_ROOM);
    for raw in [
        b"".as_slice(),
        b"{",
        b"null",
        b"{\"v\":2}",
        br#"{"v":2,"from":"zzz","ts":0,"nickname":"","nick_color":0,"kind":"Announce","sig":"!"}"#,
        &vec![0xffu8; 64],
    ] {
        assert!(verify_message(&topic, raw).is_err(), "{raw:?} should not verify");
    }
}

// ---------------------------------------------------------------------------
// Abuse limits
// ---------------------------------------------------------------------------

#[test]
fn a_replayed_message_is_only_accepted_once() {
    let mut seen = SeenCache::new();
    let payload = b"identical bytes";
    assert!(seen.insert(payload));
    assert!(!seen.insert(payload));
    assert!(seen.insert(b"something else"));
}

#[test]
fn the_replay_cache_stays_bounded() {
    let mut seen = SeenCache::new();
    for i in 0..(SEEN_CACHE_CAPACITY + 500) {
        assert!(seen.insert(format!("message {i}").as_bytes()));
    }
    assert!(seen.set.len() <= SEEN_CACHE_CAPACITY);
    assert_eq!(seen.set.len(), seen.order.len());
}

#[test]
fn a_flooding_peer_is_throttled_without_affecting_others() {
    let mut limits = RateLimiter::new();
    let flooder = secret_key_from_seed("flooder").public();
    let innocent = secret_key_from_seed("innocent").public();
    let now = Instant::now();

    let accepted = (0..100).filter(|_| limits.allow(flooder, now)).count();
    assert_eq!(accepted, INBOUND_BURST as usize, "burst allowance should be the cap");
    assert!(!limits.allow(flooder, now));

    // Somebody else's traffic is untouched.
    assert!(limits.allow(innocent, now));

    // And the bucket refills with time.
    assert!(limits.allow(flooder, now + Duration::from_secs(5)));
}

#[test]
fn the_rate_limiter_does_not_grow_without_bound() {
    let mut limits = RateLimiter::new();
    let now = Instant::now();
    for i in 0..(MAX_TRACKED_AUTHORS * 2) {
        let id = secret_key_from_seed(&format!("peer-{i}")).public();
        limits.allow(id, now + Duration::from_millis(i as u64));
    }
    assert!(limits.buckets.len() <= MAX_TRACKED_AUTHORS + 1);
}

// ---------------------------------------------------------------------------
// Presence
// ---------------------------------------------------------------------------

#[test]
fn a_quiet_peer_is_eventually_dropped_but_a_neighbour_is_not() {
    let mut book = PeerBook::default();
    let quiet = secret_key_from_seed("quiet").public();
    let neighbour = secret_key_from_seed("neighbour").public();
    let start = Instant::now();

    book.seen(quiet, Some("Quiet".into()), start);
    book.set_neighbor(neighbour, true, start);
    assert_eq!(book.len(), 2);

    assert!(book.prune(start + Duration::from_secs(1)).is_empty());

    let dropped = book.prune(start + PEER_TIMEOUT + Duration::from_secs(1));
    assert_eq!(dropped, vec!["Quiet".to_string()]);
    // A direct neighbour is live by definition, whatever its last heartbeat.
    assert_eq!(book.len(), 1);
    assert!(book.contains(&neighbour));
}

#[test]
fn losing_a_direct_link_does_not_remove_a_peer() {
    // Gossip rotates its handful of direct neighbours constantly; treating
    // NeighborDown as "left the room" (as the old build did) made people
    // flicker out of a room they were still in.
    let mut book = PeerBook::default();
    let peer = secret_key_from_seed("peer").public();
    let now = Instant::now();

    book.set_neighbor(peer, true, now);
    book.set_neighbor(peer, false, now);
    assert!(book.contains(&peer));
    assert_eq!(book.neighbor_count(), 0);
    // Still listed until it actually goes quiet.
    assert!(book.prune(now + Duration::from_secs(1)).is_empty());
    assert!(!book.prune(now + PEER_TIMEOUT + Duration::from_secs(1)).is_empty());
}

#[test]
fn the_participant_list_only_reports_real_changes() {
    let mut book = PeerBook::default();
    let peer = secret_key_from_seed("peer").public();
    let now = Instant::now();

    book.seen(peer, Some("Niko".into()), now);
    assert!(book.dirty, "a new peer is a change");
    book.dirty = false;

    // A heartbeat from a peer we already know, with the same nickname, must
    // not make the UI rebuild its model.
    book.seen(peer, Some("Niko".into()), now + Duration::from_secs(1));
    assert!(!book.dirty);

    book.seen(peer, Some("Niko2".into()), now + Duration::from_secs(2));
    assert!(book.dirty, "a rename is a change");
}

#[test]
fn a_peer_without_a_nickname_is_labelled_by_its_id() {
    let id = secret_key_from_seed("anon").public();
    let text = id.to_string();
    assert_eq!(label_for(&id, None), short_id(&text));
    assert_eq!(label_for(&id, Some("   ")), short_id(&text));
    assert_eq!(label_for(&id, Some("Niko")), "Niko");
}

// ---------------------------------------------------------------------------
// Rendezvous bookkeeping
// ---------------------------------------------------------------------------

#[test]
fn the_peer_list_record_round_trips_and_fits_the_record_limit() {
    let ids: Vec<PublicKey> = (0..PUBLISHER_SLOTS)
        .map(|i| secret_key_from_seed(&format!("peer-{i}")).public())
        .collect();
    let encoded = encode_peer_list(&ids).expect("encode");
    assert!(encoded.as_ref().len() <= UserData::MAX_LENGTH);
    assert_eq!(decode_peer_list(encoded.as_ref()), ids);
}

#[test]
fn an_overlong_peer_list_is_truncated_to_what_fits() {
    let ids: Vec<PublicKey> = (0..50)
        .map(|i| secret_key_from_seed(&format!("peer-{i}")).public())
        .collect();
    let encoded = encode_peer_list(&ids).expect("encode");
    assert!(encoded.as_ref().len() <= UserData::MAX_LENGTH);
    let decoded = decode_peer_list(encoded.as_ref());
    assert!(!decoded.is_empty());
    assert_eq!(decoded, ids[..decoded.len()]);
}

#[test]
fn a_corrupt_peer_list_yields_no_peers_rather_than_an_error() {
    assert!(decode_peer_list("").is_empty());
    assert!(decode_peer_list("not,a,node,id").is_empty());
    // One good entry among junk is still usable.
    let good = secret_key_from_seed("good").public();
    assert_eq!(decode_peer_list(&format!("junk,{good},more junk")), vec![good]);
}

#[tokio::test]
async fn only_a_few_peers_take_on_publishing_the_room_record() {
    // Everyone computes the same answer locally, so roughly PUBLISHER_SLOTS
    // clients write the record instead of all thirty.
    let everyone: Vec<PublicKey> = (0..30)
        .map(|i| secret_key_from_seed(&format!("member-{i}")).public())
        .collect();
    let mut sorted = everyone.clone();
    sorted.sort_by_key(|k| *k.as_bytes());

    let publishers: Vec<PublicKey> = everyone
        .iter()
        .copied()
        .filter(|me| {
            let others: Vec<PublicKey> = everyone.iter().copied().filter(|p| p != me).collect();
            let mut r = Rendezvous::new(TEST_ROOM);
            r.update(*me, &others, Advertise::Ranked, &[]);
            r.publisher.is_some()
        })
        .collect();

    assert_eq!(publishers.len(), PUBLISHER_SLOTS);
    for id in &publishers {
        assert!(sorted[..PUBLISHER_SLOTS].contains(id));
    }
}

#[tokio::test]
async fn a_peer_with_nobody_to_talk_to_publishes_anyway() {
    // The record may list only peers that have since left; without this the
    // room would stay unreachable for everyone who arrives later.
    let me = secret_key_from_seed("newcomer").public();
    let others: Vec<PublicKey> = (0..30)
        .map(|i| secret_key_from_seed(&format!("stranger-{i}")).public())
        .collect();

    let mut connected = Rendezvous::new(TEST_ROOM);
    connected.update(me, &others, Advertise::Ranked, &[]);

    let mut isolated = Rendezvous::new(TEST_ROOM);
    isolated.update(me, &others, Advertise::Fallback, &[]);

    assert!(isolated.publisher.is_some(), "an isolated peer must advertise itself");
    // Sanity: this id does not hold a slot, so the difference is the
    // isolation, not the ranking.
    assert!(connected.publisher.is_none());
}

#[tokio::test]
async fn a_lone_peer_publishes_itself() {
    let me = secret_key_from_seed("first").public();
    let mut r = Rendezvous::new(TEST_ROOM);
    r.update(me, &[], Advertise::Fallback, &[]);
    assert!(r.publisher.is_some());
    assert_eq!(
        r.published.as_ref().map(|p| decode_peer_list(p.as_ref())),
        Some(vec![me])
    );
}

// ---------------------------------------------------------------------------
// Display helpers
// ---------------------------------------------------------------------------

#[test]
fn short_id_shortens_only_what_needs_it() {
    assert_eq!(short_id("abc"), "abc");
    let long = secret_key_from_seed("x").public().to_string();
    let short = short_id(&long);
    assert_eq!(short.len(), 13);
    assert!(short.starts_with(&long[..6]));
    assert!(short.ends_with(&long[long.len() - 4..]));
}

#[test]
fn a_connectivity_blip_is_reported_once_not_once_per_peer() {
    // The threshold the prune tick uses to decide between individual
    // departure notices and one summary line.
    let mut book = PeerBook::default();
    let now = Instant::now();
    for i in 0..10 {
        book.seen(
            secret_key_from_seed(&format!("member-{i}")).public(),
            Some(format!("member{i}")),
            now,
        );
    }
    let dropped = book.prune(now + PEER_TIMEOUT + Duration::from_secs(1));
    assert_eq!(dropped.len(), 10);
    assert!(
        dropped.len() > MAX_INDIVIDUAL_DEPARTURE_NOTICES,
        "ten peers timing out at once must be summarised, not listed"
    );
}

// ---------------------------------------------------------------------------
// Reliable delivery
// ---------------------------------------------------------------------------

fn author(name: &str) -> PublicKey {
    secret_key_from_seed(name).public()
}

#[test]
fn messages_in_order_are_all_shown_once() {
    let mut tracker = DeliveryTracker::default();
    let niko = author("niko");
    let now = Instant::now();
    for seq in 1..=10 {
        assert_eq!(tracker.accept(niko, 7, seq, now), Delivery::Show, "seq {seq}");
    }
    // ...and never twice, however often a peer re-sends them.
    for seq in 1..=10 {
        assert_eq!(tracker.accept(niko, 7, seq, now), Delivery::Drop, "seq {seq}");
    }
}

#[test]
fn a_gap_is_noticed_chased_and_then_filled() {
    let mut tracker = DeliveryTracker::default();
    let niko = author("niko");
    let start = Instant::now();

    assert_eq!(tracker.accept(niko, 7, 1, start), Delivery::Show);
    // 2 never arrives; 3 does.
    assert_eq!(tracker.accept(niko, 7, 3, start), Delivery::Show);

    // Nothing is chased straight away - gossip delivers out of order, so
    // most gaps fill themselves.
    assert!(tracker.due_repairs(start).is_empty());

    let due = tracker.due_repairs(start + REPAIR_REQUEST_DELAY);
    assert_eq!(due, vec![(niko, 7, 2)]);

    // Having just asked, we do not ask again on the next tick.
    assert!(tracker
        .due_repairs(start + REPAIR_REQUEST_DELAY + Duration::from_secs(1))
        .is_empty());
    // But we do try again after a while.
    assert_eq!(
        tracker.due_repairs(start + REPAIR_REQUEST_DELAY + REPAIR_RETRY_INTERVAL),
        vec![(niko, 7, 2)]
    );

    // The repair arrives and is shown, late but shown.
    assert_eq!(
        tracker.accept(niko, 7, 2, start + Duration::from_secs(5)),
        Delivery::Show
    );
    assert!(tracker.due_repairs(start + Duration::from_secs(20)).is_empty());
    // And it is not shown a second time.
    assert_eq!(
        tracker.accept(niko, 7, 2, start + Duration::from_secs(6)),
        Delivery::Drop
    );
}

#[test]
fn a_gap_nobody_fills_is_written_off_and_reported_once() {
    let mut tracker = DeliveryTracker::default();
    let niko = author("niko");
    let start = Instant::now();

    assert_eq!(tracker.accept(niko, 7, 1, start), Delivery::Show);
    // Three messages lost in a row.
    assert_eq!(tracker.accept(niko, 7, 5, start), Delivery::Show);

    assert!(tracker.abandon_stale(start + Duration::from_secs(1)).is_empty());

    // One entry for the author, carrying the count - not one notice per
    // missing message.
    let lost = tracker.abandon_stale(start + REPAIR_GIVE_UP);
    assert_eq!(lost, vec![(niko, 3)]);
    // And it is only reported once.
    assert!(tracker
        .abandon_stale(start + REPAIR_GIVE_UP + Duration::from_secs(10))
        .is_empty());
}

#[test]
fn a_restart_resets_the_senders_numbering() {
    let mut tracker = DeliveryTracker::default();
    let niko = author("niko");
    let now = Instant::now();

    for seq in 1..=5 {
        assert_eq!(tracker.accept(niko, 7, seq, now), Delivery::Show);
    }
    // Niko relaunches: a new session, numbering from the start again. These
    // must not be mistaken for replays of the previous run.
    for seq in 1..=5 {
        assert_eq!(tracker.accept(niko, 8, seq, now), Delivery::Show, "seq {seq}");
    }
}

#[test]
fn a_huge_claimed_jump_does_not_allocate_a_gap_per_number() {
    let mut tracker = DeliveryTracker::default();
    let niko = author("niko");
    let now = Instant::now();

    assert_eq!(tracker.accept(niko, 7, 1, now), Delivery::Show);
    // A peer claiming sequence number four billion must not make us build
    // four billion gap records.
    assert_eq!(tracker.accept(niko, 7, u64::MAX / 2, now), Delivery::Show);
    assert!(tracker.streams[&niko].missing.len() <= MAX_TRACKED_GAPS);
}

#[test]
fn the_delivery_tracker_does_not_grow_without_bound() {
    let mut tracker = DeliveryTracker::default();
    let now = Instant::now();
    for i in 0..(MAX_TRACKED_AUTHORS * 2) {
        tracker.accept(author(&format!("peer-{i}")), 1, i as u64 + 1, now);
    }
    assert!(tracker.streams.len() <= MAX_TRACKED_AUTHORS);
}

#[test]
fn a_repair_replays_the_original_bytes() {
    // Re-signing would change the gossip message id, so every peer's
    // de-duplication would treat the repair as a brand-new message and the
    // author would get pruned from their broadcast tree for the duplicate.
    let topic = topic_id_from_room(TEST_ROOM);
    let key = secret_key_from_seed("author");
    let bytes = encode_message(
        &topic,
        &key,
        &profile("Niko"),
        42,
        7,
        WireKind::Chat { text: "important".into(), mid: String::new() },
    )
    .expect("encode");

    let mut history = SentHistory::default();
    history.remember(7, bytes.clone());
    assert_eq!(history.get(7), Some(&bytes));
    assert_eq!(history.get(8), None);

    // And the replay still verifies, as the same message from the same
    // author at the same position.
    let verified = verify_message(&topic, history.get(7).expect("stored")).expect("verify");
    assert_eq!(verified.author, key.public());
    assert_eq!((verified.session, verified.seq), (42, 7));
}

#[test]
fn the_sent_history_stays_bounded() {
    let topic = topic_id_from_room(TEST_ROOM);
    let key = secret_key_from_seed("author");
    let mut history = SentHistory::default();
    for seq in 1..=(SENT_HISTORY_LEN as u64 * 2) {
        let bytes = encode_message(
            &topic,
            &key,
            &profile("Niko"),
            1,
            seq,
            WireKind::Chat { text: format!("message {seq}"), mid: String::new() },
        )
        .expect("encode");
        history.remember(seq, bytes);
    }
    assert_eq!(history.messages.len(), SENT_HISTORY_LEN);
    // The oldest have been dropped; the newest are still available.
    assert!(history.get(1).is_none());
    assert!(history.get(SENT_HISTORY_LEN as u64 * 2).is_some());
}

#[test]
fn a_repair_request_cannot_be_forged_onto_another_peer() {
    // The request names the author being asked, and the whole thing is
    // signed - so the only thing a hostile request can do is ask for a
    // message that peer really did send.
    let topic = topic_id_from_room(TEST_ROOM);
    let attacker = secret_key_from_seed("attacker");
    let victim = author("victim");

    let bytes = encode_message(
        &topic,
        &attacker,
        &profile("Mallory"),
        1,
        0,
        WireKind::Resend { author: victim.to_string(), session: 5, seq: 3 },
    )
    .expect("encode");
    let verified = verify_message(&topic, &bytes).expect("verify");
    assert_eq!(verified.author, attacker.public(), "the requester is still identified");

    // Tampering with which message is wanted breaks the signature.
    let mut envelope: Envelope = serde_json::from_slice(&bytes).expect("parse");
    envelope.kind = WireKind::Resend { author: victim.to_string(), session: 5, seq: 999 };
    let tampered = serde_json::to_vec(&envelope).expect("re-encode");
    assert!(verify_message(&topic, &tampered).is_err());
}

#[test]
fn a_resend_naming_a_nonsense_author_is_refused() {
    let topic = topic_id_from_room(TEST_ROOM);
    let key = secret_key_from_seed("author");
    let bytes = encode_message(
        &topic,
        &key,
        &profile("Niko"),
        1,
        0,
        WireKind::Resend { author: "x".repeat(4096), session: 1, seq: 1 },
    )
    .expect("encode");
    assert!(verify_message(&topic, &bytes).is_err());
}

#[test]
fn sequence_numbers_are_covered_by_the_signature() {
    let topic = topic_id_from_room(TEST_ROOM);
    let key = secret_key_from_seed("author");
    let bytes = encode_message(
        &topic,
        &key,
        &profile("Niko"),
        9,
        4,
        WireKind::Chat { text: "hello".into(), mid: String::new() },
    )
    .expect("encode");

    // Renumbering a captured message would otherwise let a peer re-inject it
    // as a different message, or shift someone else's stream.
    for (session, seq) in [(9u64, 5u64), (10, 4)] {
        let mut envelope: Envelope = serde_json::from_slice(&bytes).expect("parse");
        envelope.session = session;
        envelope.seq = seq;
        let altered = serde_json::to_vec(&envelope).expect("re-encode");
        assert!(verify_message(&topic, &altered).is_err(), "session={session} seq={seq}");
    }
}

#[test]
fn a_lost_last_message_is_still_noticed() {
    // The case sequence numbers alone cannot see: nothing arrives after the
    // lost message, so there is no gap between messages to reveal it. The
    // author's presence messages carry its high-water mark for exactly this.
    let mut tracker = DeliveryTracker::default();
    let niko = author("niko");
    let start = Instant::now();

    assert_eq!(tracker.accept(niko, 7, 1, start), Delivery::Show);
    // Message 2 is lost and nothing follows it - but Niko's next heartbeat
    // says it has sent two.
    tracker.note_high_water(niko, 7, 2, start);

    assert_eq!(
        tracker.due_repairs(start + REPAIR_REQUEST_DELAY),
        vec![(niko, 7, 2)]
    );
    // And when it is supplied, it is shown.
    assert_eq!(tracker.accept(niko, 7, 2, start + Duration::from_secs(3)), Delivery::Show);
    assert!(tracker.due_repairs(start + Duration::from_secs(20)).is_empty());
}

#[test]
fn a_high_water_mark_for_an_unknown_sender_asks_for_nothing() {
    // Joining a room that has been talking for an hour must not make us pull
    // the whole backlog.
    let mut tracker = DeliveryTracker::default();
    let niko = author("niko");
    let start = Instant::now();

    tracker.note_high_water(niko, 7, 5_000, start);
    assert!(tracker.due_repairs(start + REPAIR_REQUEST_DELAY).is_empty());

    // Their next actual message becomes our baseline, and only losses from
    // there on are chased.
    assert_eq!(tracker.accept(niko, 7, 5_001, start), Delivery::Show);
    tracker.note_high_water(niko, 7, 5_002, start);
    assert_eq!(
        tracker.due_repairs(start + REPAIR_REQUEST_DELAY),
        vec![(niko, 7, 5_002)]
    );
}

#[test]
fn a_high_water_mark_cannot_be_used_to_demand_a_huge_backlog() {
    // A hostile peer claiming an enormous high-water mark must not make us
    // allocate a gap per number, nor emit thousands of requests.
    let mut tracker = DeliveryTracker::default();
    let niko = author("niko");
    let start = Instant::now();

    assert_eq!(tracker.accept(niko, 7, 1, start), Delivery::Show);
    tracker.note_high_water(niko, 7, u64::MAX, start);
    assert!(tracker.streams[&niko].missing.len() <= MAX_TRACKED_GAPS);
    assert!(
        tracker.due_repairs(start + REPAIR_REQUEST_DELAY).len()
            <= MAX_REPAIR_REQUESTS_PER_ROUND
    );
}

#[test]
fn a_restart_seen_only_through_presence_resets_cleanly() {
    let mut tracker = DeliveryTracker::default();
    let niko = author("niko");
    let start = Instant::now();

    assert_eq!(tracker.accept(niko, 7, 9, start), Delivery::Show);
    // Niko relaunches and its heartbeat reports the new run at zero. We must
    // not read that as "missing messages 10 through nothing".
    tracker.note_high_water(niko, 8, 0, start);
    assert!(tracker.due_repairs(start + REPAIR_REQUEST_DELAY).is_empty());
    assert_eq!(tracker.accept(niko, 8, 1, start), Delivery::Show);
}

// ---------------------------------------------------------------------------
// Why a message was dropped
// ---------------------------------------------------------------------------

/// A room record that still names reachable peers must survive a client that
/// cannot connect to any of them - otherwise one such client blanks the
/// record and nobody else can find the room either.
#[tokio::test]
async fn an_isolated_peer_keeps_whoever_the_record_already_named() {
    let me = secret_key_from_seed("newcomer").public();
    let already: Vec<PublicKey> = (0..3)
        .map(|i| secret_key_from_seed(&format!("in-room-{i}")).public())
        .collect();

    let mut r = Rendezvous::new(TEST_ROOM);
    r.update(me, &[], Advertise::Fallback, &already);

    let published = r
        .published
        .as_ref()
        .map(|p| decode_peer_list(p.as_ref()))
        .expect("an isolated peer advertises the room");
    assert_eq!(published[0], me, "we must advertise ourselves");
    assert!(
        published.len() > 1,
        "the peers already in the record must be kept, not replaced by us"
    );
    assert!(published[1..].iter().all(|id| already.contains(id)));
}

#[test]
fn a_version_mismatch_reports_which_version_the_peer_speaks() {
    let topic = topic_id_from_room(TEST_ROOM);
    let key = secret_key_from_seed("author");
    let bytes =
        encode_message(&topic, &key, &profile("Niko"), 1, 0, WireKind::Announce).expect("encode");
    let mut envelope: Envelope = serde_json::from_slice(&bytes).expect("parse");
    envelope.v = PROTOCOL_VERSION + 1;
    let other = serde_json::to_vec(&envelope).expect("re-encode");

    assert_eq!(
        verify_message(&topic, &other).err(),
        Some(Reject::Version(PROTOCOL_VERSION + 1)),
    );
}

/// Re-signs `kind` with a timestamp `offset` milliseconds in the past, so the
/// freshness check is what rejects it rather than the signature check.
fn skewed_message(topic: &TopicId, key: &SecretKey, offset: u64) -> Vec<u8> {
    let bytes = encode_message(topic, key, &profile("Niko"), 1, 1, WireKind::Announce)
        .expect("encode");
    let mut envelope: Envelope = serde_json::from_slice(&bytes).expect("parse");
    envelope.ts = now_millis() - offset;
    let input = signing_input(&Signed {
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
    });
    envelope.sig = BASE32_NOPAD.encode(&key.sign(&input).to_bytes());
    serde_json::to_vec(&envelope).expect("re-encode")
}

#[test]
fn a_wrong_clock_is_named_as_the_reason_rather_than_dropped_in_silence() {
    let topic = topic_id_from_room(TEST_ROOM);
    let key = secret_key_from_seed("author");
    let offset = MAX_CLOCK_SKEW.as_millis() as u64 + 600_000;

    match verify_message(&topic, &skewed_message(&topic, &key, offset)) {
        Err(Reject::Skew(millis)) => {
            assert!(millis >= MAX_CLOCK_SKEW.as_millis() as u64);
            assert_eq!(approx_offset(millis), "15 minutes");
        }
        other => panic!("expected a clock-skew rejection, got {:?}", other.err()),
    }
}

#[test]
fn the_clock_warning_cannot_be_triggered_by_a_stranger() {
    // The same message, but with the timestamp moved without re-signing. It
    // must be refused as forged, not reported to the user as a clock problem:
    // the notice tells them to change their system clock, so nobody outside
    // the room gets to provoke it.
    let topic = topic_id_from_room(TEST_ROOM);
    let key = secret_key_from_seed("author");
    let bytes = encode_message(&topic, &key, &profile("Niko"), 1, 1, WireKind::Announce)
        .expect("encode");
    let mut envelope: Envelope = serde_json::from_slice(&bytes).expect("parse");
    envelope.ts = now_millis() - MAX_CLOCK_SKEW.as_millis() as u64 - 600_000;
    let tampered = serde_json::to_vec(&envelope).expect("re-encode");

    assert_eq!(verify_message(&topic, &tampered).err(), Some(Reject::Invalid));
}

#[test]
fn a_message_within_the_window_still_verifies() {
    let topic = topic_id_from_room(TEST_ROOM);
    let key = secret_key_from_seed("author");
    let fresh = skewed_message(&topic, &key, MAX_CLOCK_SKEW.as_millis() as u64 / 2);
    assert!(verify_message(&topic, &fresh).is_ok());
}

#[test]
fn an_offset_is_described_in_units_a_person_can_act_on() {
    assert_eq!(approx_offset(4_000), "4 seconds");
    assert_eq!(approx_offset(305_000), "5 minutes");
    assert_eq!(approx_offset(7_200_000), "2 hours");
}

// ---------------------------------------------------------------------------
// Who advertises the room
// ---------------------------------------------------------------------------

#[test]
fn a_client_with_neighbours_advertises_by_ranking() {
    let me = secret_key_from_seed("me").public();
    assert_eq!(
        advertise_mode(me, 2, None, Duration::ZERO),
        Advertise::Ranked
    );
}

/// The one that mattered: a fresh client must not write the record before it
/// has read it, or every newcomer replaces the room's bootstrap peers with
/// its own id and locks the room up behind a node nobody can reach yet.
#[test]
fn a_client_that_has_not_read_the_record_leaves_it_alone() {
    let me = secret_key_from_seed("me").public();
    assert_eq!(advertise_mode(me, 0, None, Duration::ZERO), Advertise::Hold);
    assert_eq!(
        advertise_mode(me, 0, None, ISOLATED_TAKEOVER * 2),
        Advertise::Hold
    );
}

#[test]
fn the_first_client_in_a_room_advertises_itself_at_once() {
    let me = secret_key_from_seed("me").public();
    // No record at all...
    assert_eq!(
        advertise_mode(me, 0, Some(&[]), Duration::ZERO),
        Advertise::Fallback
    );
    // ...and a record naming nobody but us is just as empty.
    assert_eq!(
        advertise_mode(me, 0, Some(&[me]), Duration::ZERO),
        Advertise::Fallback
    );
}

#[test]
fn a_record_naming_other_people_is_given_time_to_work() {
    let me = secret_key_from_seed("me").public();
    let others: Vec<PublicKey> = (0..3)
        .map(|i| secret_key_from_seed(&format!("other-{i}")).public())
        .collect();

    assert_eq!(
        advertise_mode(me, 0, Some(&others), Duration::from_secs(1)),
        Advertise::Hold,
        "a newcomer must not take the record over while its dials are in flight"
    );
    assert_eq!(
        advertise_mode(me, 0, Some(&others), ISOLATED_TAKEOVER),
        Advertise::Fallback,
        "but a record that never leads anywhere has to be replaced"
    );
}

// ---------------------------------------------------------------------------
// Administrative orders
// ---------------------------------------------------------------------------

/// Builds an admin message the way the real path does: the order signed by
/// the admin authority, carried in an envelope signed by `carrier`, both over
/// the same timestamp.
///
/// `None` when this build holds no admin key, which is every build but the
/// one that is handed it (see `src/admin.rs`).
fn admin_message(
    topic: &TopicId,
    carrier: &SecretKey,
    action: &AdminAction,
    ts: u64,
) -> Option<Vec<u8>> {
    let sig = admin::sign_as_root(topic, ts, action)?;
    Some(order_message(topic, carrier, action, None, sig, ts))
}

/// The same, for an order given by an appointed administrator: signed with
/// their node key and carrying the certificate that appointed them.
fn delegate_message(
    topic: &TopicId,
    delegate: &SecretKey,
    cert: &AdminCert,
    action: &AdminAction,
    ts: u64,
) -> Vec<u8> {
    let sig = admin::sign_as_delegate(delegate, topic, ts, action);
    order_message(topic, delegate, action, Some(cert.clone()), sig, ts)
}

fn order_message(
    topic: &TopicId,
    carrier: &SecretKey,
    action: &AdminAction,
    cert: Option<AdminCert>,
    sig: String,
    ts: u64,
) -> Vec<u8> {
    encode_message_at(
        topic,
        carrier,
        &profile("Admin"),
        1,
        0,
        WireKind::Admin { action: action.clone(), cert, sig },
        ts,
    )
    .expect("encode")
}

/// Re-signs a hand-edited envelope with `key`, so a test can change a field
/// and still have the sender's own signature check out - which is what an
/// attacker who captured a message and re-sent it can do.
fn re_sign(topic: &TopicId, key: &SecretKey, mut envelope: Envelope) -> Vec<u8> {
    let input = signing_input(&Signed {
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
    });
    envelope.sig = BASE32_NOPAD.encode(&key.sign(&input).to_bytes());
    serde_json::to_vec(&envelope).expect("re-encode")
}

fn timeout_order() -> AdminAction {
    AdminAction::Timeout {
        target: secret_key_from_seed("victim").public().to_string(),
        seconds: 300,
        reason: "spam".into(),
    }
}

#[test]
fn a_chat_message_carries_the_id_a_deletion_names() {
    let topic = topic_id_from_room(TEST_ROOM);
    let key = secret_key_from_seed("author");
    let sent = new_message_id();
    let bytes = encode_message(
        &topic,
        &key,
        &profile("Niko"),
        1,
        1,
        WireKind::Chat { text: "hello".into(), mid: sent.clone() },
    )
    .expect("encode");

    let verified = verify_message(&topic, &bytes).expect("verify");
    match verified.kind {
        WireKind::Chat { mid, .. } => assert_eq!(mid, sent),
        other => panic!("expected a chat message, got {other:?}"),
    }

    // And it is signed: swapping the id would otherwise let anyone aim a
    // deletion at a message of their choosing by rewriting one in flight.
    let mut envelope: Envelope = serde_json::from_slice(&bytes).expect("parse");
    envelope.kind = WireKind::Chat { text: "hello".into(), mid: new_message_id() };
    let tampered = serde_json::to_vec(&envelope).expect("re-encode");
    assert!(verify_message(&topic, &tampered).is_err());
}

#[test]
fn a_role_travels_with_every_message_and_is_covered_by_the_signature() {
    let topic = topic_id_from_room(TEST_ROOM);
    let key = secret_key_from_seed("author");
    let wearing = Profile { nickname: "Niko".into(), nick_color: 0x64B4FF, role: "MOD".into(), hidden_nick: String::new() };
    let bytes = encode_message(&topic, &key, &wearing, 1, 1, WireKind::Announce).expect("encode");
    assert_eq!(verify_message(&topic, &bytes).expect("verify").role, "MOD");

    // Promoting oneself by editing a captured message breaks its signature,
    // the same way editing the nickname does.
    let mut envelope: Envelope = serde_json::from_slice(&bytes).expect("parse");
    envelope.role = "OWNR".into();
    let tampered = serde_json::to_vec(&envelope).expect("re-encode");
    assert!(verify_message(&topic, &tampered).is_err());
}

#[test]
fn a_role_no_build_knows_is_worn_as_none() {
    let topic = topic_id_from_room(TEST_ROOM);
    let key = secret_key_from_seed("author");

    // Invented by hand and properly signed: there is nothing to forge here,
    // only a tag this build has no pill for, which is drawn as no role.
    let bytes = encode_message(&topic, &key, &profile("Niko"), 1, 1, WireKind::Announce)
        .expect("encode");
    let mut envelope: Envelope = serde_json::from_slice(&bytes).expect("parse");
    envelope.role = "KING".into();
    let bytes = re_sign(&topic, &key, envelope);
    assert_eq!(verify_message(&topic, &bytes).expect("verify").role, "");

    // One too long for the protocol does not even get that far: it is over
    // a size limit, and those are checked before any crypto.
    let bytes = encode_message(&topic, &key, &profile("Niko"), 1, 1, WireKind::Announce)
        .expect("encode");
    let mut envelope: Envelope = serde_json::from_slice(&bytes).expect("parse");
    envelope.role = "R".repeat(admin::MAX_ROLE_CHARS + 1);
    let bytes = re_sign(&topic, &key, envelope);
    assert_eq!(verify_message(&topic, &bytes).err(), Some(Reject::Invalid));
}

#[test]
fn an_order_naming_a_role_that_does_not_exist_is_thrown_away() {
    let topic = topic_id_from_room(TEST_ROOM);
    let carrier = secret_key_from_seed("carrier");
    let target = secret_key_from_seed("victim").public().to_string();

    let real = AdminAction::SetRole { target: target.clone(), role: "MOD".into() };
    let Some(bytes) = admin_message(&topic, &carrier, &real, now_millis()) else {
        assert!(!admin::is_root());
        return;
    };
    let verified = verify_message(&topic, &bytes).expect("verify");
    match verified.kind {
        WireKind::Admin { action, .. } => assert_eq!(action, real),
        other => panic!("expected an admin order, got {other:?}"),
    }

    // Even with the root's own signature on it: an order can only name a
    // role every client has, or the pill it asks for is one nobody draws.
    let invented = AdminAction::SetRole { target, role: "KING".into() };
    let bytes = admin_message(&topic, &carrier, &invented, now_millis()).expect("encode");
    assert_eq!(verify_message(&topic, &bytes).err(), Some(Reject::Invalid));
}

#[test]
fn an_order_the_admin_key_signed_is_accepted() {
    let topic = topic_id_from_room(TEST_ROOM);
    let carrier = secret_key_from_seed("carrier");
    let action = timeout_order();
    let Some(bytes) = admin_message(&topic, &carrier, &action, now_millis()) else {
        assert!(!admin::is_root());
        return;
    };

    let verified = verify_message(&topic, &bytes).expect("verify");
    match verified.kind {
        WireKind::Admin { action: carried, .. } => assert_eq!(carried, action),
        other => panic!("expected an admin order, got {other:?}"),
    }
}

#[test]
fn an_order_nobody_signed_is_refused() {
    let topic = topic_id_from_room(TEST_ROOM);
    let carrier = secret_key_from_seed("carrier");

    // A well-formed message from a real participant, whose own signature
    // checks out - and an order with nothing behind it. This is what a
    // modified client that grants itself the Admin panel actually sends.
    let bytes = encode_message(
        &topic,
        &carrier,
        &profile("Mallory"),
        1,
        0,
        WireKind::Admin {
            action: timeout_order(),
            cert: None,
            sig: BASE32_NOPAD.encode(&[0u8; 64]),
        },
    )
    .expect("encode");
    assert_eq!(verify_message(&topic, &bytes).err(), Some(Reject::Invalid));

    // An empty signature, and a signature that is not even the right length,
    // are refused the same way rather than panicking on the way in.
    for sig in ["", "not-base32", "AAAA"] {
        let bytes = encode_message(
            &topic,
            &carrier,
            &profile("Mallory"),
            1,
            0,
            WireKind::Admin { action: timeout_order(), cert: None, sig: sig.into() },
        )
        .expect("encode");
        assert_eq!(verify_message(&topic, &bytes).err(), Some(Reject::Invalid));
    }
}

#[test]
fn a_signed_order_cannot_be_moved_to_another_group_or_moment() {
    let topic = topic_id_from_room(TEST_ROOM);
    let carrier = secret_key_from_seed("carrier");
    let ts = now_millis();
    let action = timeout_order();
    let Some(bytes) = admin_message(&topic, &carrier, &action, ts) else { return };

    // Another group: the admin signature covers the topic, as the envelope's
    // own does.
    assert!(verify_message(&topic_id_from_room("Other"), &bytes).is_err());

    // Another moment. Re-signing the envelope is what an attacker who
    // captured the order can do - the order's own signature is what they
    // cannot produce, and it is tied to the timestamp the envelope declares.
    let mut envelope: Envelope = serde_json::from_slice(&bytes).expect("parse");
    envelope.ts = ts + 1;
    let resigned = re_sign(&topic, &carrier, envelope);
    assert_eq!(verify_message(&topic, &resigned).err(), Some(Reject::Invalid));
}

#[test]
fn an_order_is_held_to_the_same_limits_as_everything_else() {
    // Checked before any signature work, so these are the sizes a stranger
    // can make this client spend time on.
    let too_long = "x".repeat(admin::MAX_REASON_CHARS + 1);
    assert!(!admin_action_is_sane(&AdminAction::Timeout {
        target: secret_key_from_seed("victim").public().to_string(),
        seconds: 60,
        reason: too_long,
    }));

    // A target has to be a node id, or there is nobody for the order to be
    // about.
    assert!(!admin_action_is_sane(&AdminAction::ClearTimeout {
        target: "not-a-node-id".into(),
        reason: String::new(),
    }));
    assert!(admin_action_is_sane(&AdminAction::ClearTimeout {
        target: secret_key_from_seed("victim").public().to_string(),
        reason: "served".into(),
    }));

    // A nickname an admin hands out is held to the length everyone else's
    // is.
    assert!(!admin_action_is_sane(&AdminAction::SetNickname {
        target: secret_key_from_seed("victim").public().to_string(),
        nickname: "n".repeat(MAX_NICKNAME_CHARS + 1),
    }));
}

#[test]
fn an_appointed_administrator_is_obeyed_until_their_certificate_lapses() {
    let topic = topic_id_from_room(TEST_ROOM);
    let delegate = secret_key_from_seed("vasya");
    let now = now_millis();
    let Some(cert) = admin::issue_cert(
        &delegate.public().to_string(),
        "Vasya",
        7 * 86_400,
        now,
    ) else {
        assert!(!admin::is_root());
        return;
    };

    let action = timeout_order();
    let bytes = delegate_message(&topic, &delegate, &cert, &action, now);
    let verified = verify_message(&topic, &bytes).expect("verify");
    match verified.kind {
        WireKind::Admin { action: carried, cert: Some(carried_cert), .. } => {
            assert_eq!(carried, action);
            assert_eq!(carried_cert.name, "Vasya");
        }
        other => panic!("expected a delegated order, got {other:?}"),
    }

    // The same administrator, the same certificate, after it has run out.
    // The message has to be fresh or the replay window would reject it for
    // an unrelated reason, so the certificate is the short-lived one here.
    let Some(brief) = admin::issue_cert(
        &delegate.public().to_string(),
        "Vasya",
        1,
        now - 60_000,
    ) else {
        return;
    };
    let bytes = delegate_message(&topic, &delegate, &brief, &action, now);
    assert_eq!(verify_message(&topic, &bytes).err(), Some(Reject::Invalid));
}

#[test]
fn a_certificate_the_root_never_signed_is_worth_nothing_on_the_wire() {
    let topic = topic_id_from_room(TEST_ROOM);
    let mallory = secret_key_from_seed("mallory");
    let now = now_millis();

    // Exactly what a patched client would put together for itself: a
    // well-formed certificate naming its own key, and a real signature by
    // that key over the order.
    let forged = AdminCert {
        key: mallory.public().to_string(),
        name: "Mallory".into(),
        issued: now,
        expires: now + 86_400_000,
        sig: BASE32_NOPAD.encode(&[0u8; 64]),
    };
    let bytes = delegate_message(&topic, &mallory, &forged, &timeout_order(), now);
    assert_eq!(verify_message(&topic, &bytes).err(), Some(Reject::Invalid));
}

#[test]
fn an_appointed_administrator_cannot_appoint_anyone() {
    let topic = topic_id_from_room(TEST_ROOM);
    let delegate = secret_key_from_seed("vasya");
    let now = now_millis();
    let Some(cert) = admin::issue_cert(&delegate.public().to_string(), "Vasya", 86_400, now)
    else {
        return;
    };

    // A real certificate, really signed by the root, used to pass on the
    // appointment: refused, or removing an administrator would mean nothing.
    let grant = AdminAction::GrantAdmin { cert: cert.clone() };
    let bytes = delegate_message(&topic, &delegate, &cert, &grant, now);
    assert_eq!(verify_message(&topic, &bytes).err(), Some(Reject::Invalid));

    // The root giving the same order is accepted.
    let Some(bytes) = admin_message(&topic, &delegate, &grant, now) else { return };
    assert!(verify_message(&topic, &bytes).is_ok());
}

#[test]
fn the_certificate_cannot_be_swapped_out_in_transit() {
    let topic = topic_id_from_room(TEST_ROOM);
    let delegate = secret_key_from_seed("vasya");
    let now = now_millis();
    let Some(short) = admin::issue_cert(&delegate.public().to_string(), "Vasya", 60, now)
    else {
        return;
    };
    let Some(long) = admin::issue_cert(&delegate.public().to_string(), "Vasya", 86_400, now)
    else {
        return;
    };

    let action = timeout_order();
    let bytes = delegate_message(&topic, &delegate, &short, &action, now);

    // Both certificates are genuine, so the swap is caught by the envelope
    // signature rather than by the chain: the carrier signed the message
    // with the certificate it was sent with.
    let mut envelope: Envelope = serde_json::from_slice(&bytes).expect("parse");
    let WireKind::Admin { action, sig, .. } = envelope.kind.clone() else {
        panic!("expected an admin order");
    };
    envelope.kind = WireKind::Admin { action, cert: Some(long), sig };
    let swapped = serde_json::to_vec(&envelope).expect("re-encode");
    assert_eq!(verify_message(&topic, &swapped).err(), Some(Reject::Invalid));
}

// ---------------------------------------------------------------------------
// Hidden nicknames and what the root allows
// ---------------------------------------------------------------------------

#[test]
fn the_new_kinds_are_signed_and_an_older_build_skips_them() {
    let key = random_secret_key();
    let topic = topic_id_from_room(TEST_ROOM);
    let policy = admin::issue_policy(&topic, true, now_millis()).expect("test root");
    for kind in [WireKind::HiddenNick { nickname: "Тень".into() }, WireKind::Policy { policy }] {
        let raw = encode_message(&topic, &key, &profile("Niko"), 1, 0, kind).expect("encode");
        assert!(verify_message(&topic, &raw).is_ok());
        let text = String::from_utf8(raw).unwrap();
        for (from, to) in [("Тень", "Тунь"), ("\"photos\":true", "\"photos\":false")] {
            if text.contains(from) {
                assert!(verify_message(&topic, text.replace(from, to).as_bytes()).is_err());
            }
        }
        // What 1.8 does with a kind it has never heard of: nothing, silently.
        #[derive(Debug, Deserialize)]
        #[allow(dead_code)]
        enum OldKind { Announce, Leave, Hello }
        #[derive(Debug, Deserialize)]
        #[allow(dead_code)]
        struct OldEnvelope { v: u8, kind: OldKind }
        assert!(serde_json::from_str::<OldEnvelope>(&text).is_err());
    }
    let long = WireKind::HiddenNick { nickname: "n".repeat(MAX_NICKNAME_CHARS + 1) };
    let raw = encode_message(&topic, &key, &profile("Niko"), 1, 0, long).expect("encode");
    assert!(verify_message(&topic, &raw).is_err());
}
