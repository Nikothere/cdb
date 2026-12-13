//! Unit checks for key derivation, room naming, the invite ticket and - most
//! importantly - the signed wire format.

use super::*;

fn profile(nickname: &str) -> Profile {
    Profile { nickname: nickname.into(), nick_color: 0x64B4FF }
}

/// A room name to derive topics and keys from. Nothing about it is special -
/// there is no room the app falls back into, so any name does.
const ROOM: &str = "Test Room";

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
    assert_ne!(secret_key_from_seed(ROOM).public(), rendezvous_node_id(ROOM));
    assert_ne!(
        topic_id_from_room(ROOM).as_bytes(),
        rendezvous_node_id(ROOM).as_bytes()
    );
}

// ---------------------------------------------------------------------------
// Rooms
// ---------------------------------------------------------------------------

#[test]
fn rooms_are_matched_case_and_whitespace_insensitively() {
    // Three spellings that look the same in the participant list must not be
    // three silently separate rooms.
    for name in ["Test Room", "  test room  ", "TEST ROOM"] {
        assert_eq!(topic_id_from_room(name), topic_id_from_room(ROOM), "{name}");
        assert_eq!(rendezvous_node_id(name), rendezvous_node_id(ROOM), "{name}");
    }
    assert_ne!(topic_id_from_room("Other"), topic_id_from_room(ROOM));
}

#[test]
fn an_empty_room_name_stays_empty() {
    // There is no room a client falls back into: an empty name means "in no
    // group", which is where everyone starts and what a ticket may not name.
    assert_eq!(normalize_room(""), "");
    assert_eq!(normalize_room("   "), "");
    assert_eq!(room_arg("  "), None);
    assert_eq!(room_arg(" Dev "), Some("Dev".to_string()));
    assert_eq!(invite_ticket_for_room(""), "");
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
    let code = invite_ticket_for_room(ROOM);
    assert_eq!(code, invite_ticket_for_room(ROOM));
    assert_eq!(code, invite_ticket_for_room("  Test Room  "));
    assert_ne!(code, invite_ticket_for_room("Other"));

    let decoded = Ticket::decode(&code).expect("decode invite");
    assert_eq!(decoded.room, ROOM);
    assert_eq!(decoded.topic, topic_id_from_room(ROOM));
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
fn a_ticket_naming_no_room_is_refused() {
    // Otherwise a crafted ticket would put someone in a nameless room, which
    // the UI shows exactly like being in no group at all.
    let ticket = Ticket {
        v: PROTOCOL_VERSION,
        topic: topic_id_from_room("   "),
        room: "   ".into(),
        peers: Vec::new(),
    };
    let encoded = ticket.encode().expect("encode");
    assert!(Ticket::decode(&encoded).is_err());
}

#[test]
fn a_ticket_whose_topic_contradicts_its_room_is_refused() {
    // Otherwise a crafted ticket could put someone in a topic that has
    // nothing to do with the room name their UI shows them.
    let ticket = Ticket {
        v: PROTOCOL_VERSION,
        topic: topic_id_from_room("somewhere-else"),
        room: ROOM.into(),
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
        topic: topic_id_from_room(ROOM),
        room: ROOM.into(),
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
    let topic = topic_id_from_room(ROOM);
    let key = secret_key_from_seed("author");
    let bytes = encode_message(&topic, &key, &profile("Niko"), 1, 1, WireKind::Chat("hello".into()))
        .expect("encode");

    let verified = verify_message(&topic, &bytes).expect("verify");
    assert_eq!(verified.author, key.public());
    assert_eq!(verified.nickname, "Niko");
    assert!(matches!(verified.kind, WireKind::Chat(ref t) if t == "hello"));
}

#[test]
fn a_peer_cannot_post_under_someone_elses_node_id() {
    // The whole point of the signature. The old build read `sender_id`
    // straight off the wire, so any participant could speak as anyone.
    let topic = topic_id_from_room(ROOM);
    let victim = secret_key_from_seed("victim").public();
    let attacker = secret_key_from_seed("attacker");

    let bytes =
        encode_message(&topic, &attacker, &profile("Mallory"), 1, 1, WireKind::Chat("hi".into()))
            .expect("encode");
    let mut envelope: Envelope = serde_json::from_slice(&bytes).expect("parse");

    // Claim the victim's id, keeping the (valid, but wrong-key) signature.
    envelope.from = victim.to_string();
    let forged = serde_json::to_vec(&envelope).expect("re-encode");
    assert!(verify_message(&topic, &forged).is_err());

    // Tampering with the body is caught too.
    let mut envelope: Envelope = serde_json::from_slice(&bytes).expect("parse");
    envelope.kind = WireKind::Chat("transfer all your money".into());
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
        &topic_id_from_room(ROOM),
        &key,
        &profile("Niko"),
        1,
        1,
        WireKind::Chat("secret".into()),
    )
    .expect("encode");

    // The signature covers the topic, so the same bytes do not verify
    // elsewhere.
    assert!(verify_message(&topic_id_from_room("Other"), &bytes).is_err());
}

#[test]
fn a_stale_message_is_dropped() {
    let topic = topic_id_from_room(ROOM);
    let key = secret_key_from_seed("author");
    let bytes =
        encode_message(&topic, &key, &profile("Niko"), 1, 1, WireKind::Chat("old news".into()))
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
        kind: &envelope.kind,
    });
    envelope.sig = BASE32_NOPAD.encode(&key.sign(&input).to_bytes());

    let stale = serde_json::to_vec(&envelope).expect("re-encode");
    assert!(verify_message(&topic, &stale).is_err());
}

#[test]
fn a_message_from_another_protocol_version_is_ignored() {
    let topic = topic_id_from_room(ROOM);
    let key = secret_key_from_seed("author");
    let bytes = encode_message(&topic, &key, &profile("Niko"), 1, 0, WireKind::Announce).expect("encode");
    let mut envelope: Envelope = serde_json::from_slice(&bytes).expect("parse");
    envelope.v = PROTOCOL_VERSION + 1;
    let other = serde_json::to_vec(&envelope).expect("re-encode");
    assert!(verify_message(&topic, &other).is_err());
}

#[test]
fn oversized_nicknames_and_messages_are_refused() {
    let topic = topic_id_from_room(ROOM);
    let key = secret_key_from_seed("author");

    // Oversized input is trimmed on the way out...
    let long_nick = "n".repeat(MAX_NICKNAME_CHARS * 4);
    let bytes = encode_message(
        &topic,
        &key,
        &Profile { nickname: long_nick, nick_color: 1 },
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
    envelope.kind = WireKind::Chat("x".repeat(MAX_TEXT_CHARS + 1));
    let huge = serde_json::to_vec(&envelope).expect("re-encode");
    assert!(verify_message(&topic, &huge).is_err());
}

#[test]
fn control_characters_never_reach_the_chat_log() {
    let topic = topic_id_from_room(ROOM);
    let key = secret_key_from_seed("author");
    let bytes = encode_message(
        &topic,
        &key,
        &Profile { nickname: "Ni\nko\u{1b}[31m".into(), nick_color: 1 },
        1,
        1,
        WireKind::Chat("line one\nline two\u{7}".into()),
    )
    .expect("encode");

    let verified = verify_message(&topic, &bytes).expect("verify");
    assert!(!verified.nickname.chars().any(char::is_control), "{:?}", verified.nickname);
    match verified.kind {
        WireKind::Chat(text) => assert!(!text.chars().any(char::is_control), "{text:?}"),
        other => panic!("expected chat, got {other:?}"),
    }
}

#[test]
fn a_signed_message_still_cannot_exceed_the_gossip_limit() {
    // A full-length message plus the envelope has to fit in what gossip will
    // carry, or the longest messages the UI allows would never be delivered.
    let topic = topic_id_from_room(ROOM);
    let key = secret_key_from_seed("author");
    let text: String = std::iter::repeat('\u{4e2d}').take(MAX_TEXT_CHARS).collect();
    let bytes = encode_message(
        &topic,
        &key,
        &Profile { nickname: "n".repeat(MAX_NICKNAME_CHARS), nick_color: 0xFFFFFF },
        1,
        1,
        WireKind::Chat(text),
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
    let topic = topic_id_from_room(ROOM);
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
            let mut r = Rendezvous::new(ROOM);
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

    let mut connected = Rendezvous::new(ROOM);
    connected.update(me, &others, Advertise::Ranked, &[]);

    let mut isolated = Rendezvous::new(ROOM);
    isolated.update(me, &others, Advertise::Fallback, &[]);

    assert!(isolated.publisher.is_some(), "an isolated peer must advertise itself");
    // Sanity: this id does not hold a slot, so the difference is the
    // isolation, not the ranking.
    assert!(connected.publisher.is_none());
}

#[tokio::test]
async fn a_lone_peer_publishes_itself() {
    let me = secret_key_from_seed("first").public();
    let mut r = Rendezvous::new(ROOM);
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
    let topic = topic_id_from_room(ROOM);
    let key = secret_key_from_seed("author");
    let bytes = encode_message(
        &topic,
        &key,
        &profile("Niko"),
        42,
        7,
        WireKind::Chat("important".into()),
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
    let topic = topic_id_from_room(ROOM);
    let key = secret_key_from_seed("author");
    let mut history = SentHistory::default();
    for seq in 1..=(SENT_HISTORY_LEN as u64 * 2) {
        let bytes = encode_message(
            &topic,
            &key,
            &profile("Niko"),
            1,
            seq,
            WireKind::Chat(format!("message {seq}")),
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
    let topic = topic_id_from_room(ROOM);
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
    let topic = topic_id_from_room(ROOM);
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
    let topic = topic_id_from_room(ROOM);
    let key = secret_key_from_seed("author");
    let bytes = encode_message(
        &topic,
        &key,
        &profile("Niko"),
        9,
        4,
        WireKind::Chat("hello".into()),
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

    let mut r = Rendezvous::new(ROOM);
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
    let topic = topic_id_from_room(ROOM);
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
        kind: &envelope.kind,
    });
    envelope.sig = BASE32_NOPAD.encode(&key.sign(&input).to_bytes());
    serde_json::to_vec(&envelope).expect("re-encode")
}

#[test]
fn a_wrong_clock_is_named_as_the_reason_rather_than_dropped_in_silence() {
    let topic = topic_id_from_room(ROOM);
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
    let topic = topic_id_from_room(ROOM);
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
    let topic = topic_id_from_room(ROOM);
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
