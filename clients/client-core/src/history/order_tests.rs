//! Where messages go in a thread when the devices that sent them disagree about the time
//! (`order`). Times are explicit: an event is applied as received at a given moment of
//! this device's clock (`apply_at`), and a message sent from this device is recorded at
//! its send time — no test sleeps or reads the wall clock for placement.

use super::*;

/// A moment well in the past of any test run (2025-06-15), so a year either way stays
/// clear of the "sent in the future" clamp on disappearing timers.
const T: u64 = 1_750_000_000;
const DAY: i64 = 86_400;
const YEAR: i64 = 365 * DAY;

/// The peer's desktop (its primary key) and its phone.
const PEER: &str = "peer-key";
const PEER_PHONE: &str = "peer-phone";
/// Our own other device.
const LAPTOP: &str = "my-laptop";

fn dev(id: &str, key: &str) -> RosterDevice {
    RosterDevice {
        device_id: id.into(),
        identity_key: key.into(),
        signing_key: String::new(),
    }
}

/// This device is our primary ("me"), with a linked laptop; the peer, a verified contact,
/// writes from a desktop and a phone.
fn two_of_us() -> History {
    let mut h = History::new();
    h.set_self_device("0", true);
    h.set_self_primary_key("me");
    let laptop_id = "cc".repeat(16);
    h.pin_roster(
        "me",
        0,
        0,
        "me",
        vec![dev("0", "me"), dev(&laptop_id, LAPTOP)],
    )
    .unwrap();
    h.pin_contact("peer", PEER, true);
    let phone_id = "dd".repeat(16);
    h.pin_roster(
        "peer",
        0,
        0,
        PEER,
        vec![dev("0", PEER), dev(&phone_id, PEER_PHONE)],
    )
    .unwrap();
    h
}

/// `t` shifted by a clock error of `skew` seconds.
fn skewed(t: u64, skew: i64) -> u64 {
    t.checked_add_signed(skew).unwrap()
}

/// A text from one of the peer's devices.
fn text(device: &str, id: &str, sent_at: u64) -> InboundEvent {
    InboundEvent::Message {
        sender_identity_key: device.into(),
        sender_username: String::new(),
        msg_id: id.into(),
        body: id.into(),
        sent_at,
        reply: None,
        expire_secs: None,
        forwarded: false,
    }
}

/// The copy of a text we sent to `peer` from our laptop.
fn own_copy(peer: &str, id: &str, sent_at: u64) -> InboundEvent {
    InboundEvent::SelfSentText {
        sender_identity_key: LAPTOP.into(),
        peer_key: peer.into(),
        peer_username: String::new(),
        msg_id: id.into(),
        body: id.into(),
        sent_at,
        reply: None,
        expire_secs: None,
        forwarded: false,
        after: None,
    }
}

/// The same copy from a current laptop: it names the message it followed there.
fn own_copy_after(peer: &str, id: &str, sent_at: u64, after: &str) -> InboundEvent {
    let mut e = own_copy(peer, id, sent_at);
    if let InboundEvent::SelfSentText { after: a, .. } = &mut e {
        *a = Some(after.into());
    }
    e
}

fn group_text(device: &str, id: &str, sent_at: u64) -> InboundEvent {
    InboundEvent::GroupMessage {
        sender_identity_key: device.into(),
        group_id: "g".into(),
        msg_id: id.into(),
        body: id.into(),
        sent_at,
        expire_secs: None,
        reply: None,
        forwarded: false,
        after: None,
    }
}

/// A message typed on this device.
fn send(h: &mut History, id: &str, at: u64) {
    h.record_full(PEER, Direction::Outgoing, id, id, at, None, None);
}

fn ids(msgs: &[StoredMessage]) -> Vec<&str> {
    msgs.iter().map(|m| m.msg_id.as_str()).collect()
}

fn thread(h: &History) -> Vec<&str> {
    ids(h.messages(PEER))
}

#[test]
fn a_live_chat_reads_in_the_order_it_happened_whatever_the_peers_clock() {
    for skew in [-YEAR, -DAY, -70, 70, DAY, YEAR] {
        // I write first; the peer answers each message a few seconds after it arrives.
        let mut h = two_of_us();
        send(&mut h, "1", T);
        h.apply_at(&text(PEER, "2", skewed(T + 5, skew)), T + 5);
        send(&mut h, "3", T + 10);
        h.apply_at(&text(PEER, "4", skewed(T + 15, skew)), T + 15);
        assert_eq!(
            thread(&h),
            ["1", "2", "3", "4"],
            "peer clock off by {skew} s"
        );

        // The peer writes first.
        let mut h = two_of_us();
        h.apply_at(&text(PEER, "a", skewed(T, skew)), T);
        send(&mut h, "b", T + 5);
        h.apply_at(&text(PEER, "c", skewed(T + 10, skew)), T + 10);
        send(&mut h, "d", T + 15);
        assert_eq!(
            thread(&h),
            ["a", "b", "c", "d"],
            "peer clock off by {skew} s"
        );
    }
}

#[test]
fn a_peer_on_two_devices_with_different_clocks_is_not_reordered_between_them() {
    let mut h = two_of_us();
    // The peer's desktop runs a minute ahead, its phone is right.
    h.apply_at(&text(PEER, "desk-1", T + 60), T);
    send(&mut h, "mine", T + 2);
    h.apply_at(&text(PEER_PHONE, "phone-1", T + 4), T + 4);
    h.apply_at(&text(PEER, "desk-2", T + 66), T + 6);
    assert_eq!(thread(&h), ["desk-1", "mine", "phone-1", "desk-2"]);
}

#[test]
fn one_device_delivered_out_of_order_keeps_its_own_order() {
    for skew in [-DAY, -70, 0, 70] {
        let mut h = two_of_us();
        // The peer sent a, b, c; b arrives first, I answer, then c, then a (a retry).
        h.apply_at(&text(PEER, "b", skewed(T + 1, skew)), T + 2);
        send(&mut h, "mine", T + 3);
        h.apply_at(&text(PEER, "c", skewed(T + 2, skew)), T + 3);
        h.apply_at(&text(PEER, "a", skewed(T, skew)), T + 4);
        assert_eq!(
            thread(&h),
            ["a", "b", "mine", "c"],
            "peer clock off by {skew} s"
        );
    }
}

#[test]
fn a_device_whose_clock_steps_back_does_not_jump_its_next_message_up() {
    let mut h = two_of_us();
    // Two hours ahead, then corrected between two messages.
    h.apply_at(&text(PEER, "before", T + 7_200), T);
    send(&mut h, "mine", T + 1);
    h.apply_at(&text(PEER, "after", T + 2), T + 2);
    assert_eq!(thread(&h), ["before", "mine", "after"]);
}

#[test]
fn my_message_from_my_other_device_lands_where_it_was_sent_however_late() {
    let mut h = two_of_us();
    // This phone got the peer's question four seconds late (a push wake); on the laptop
    // I had already answered it. The copy names the question, so it goes after it.
    h.apply_at(&text(PEER, "q", T - 70), T + 4);
    h.apply_at(&own_copy_after(PEER, "a", T + 3, "q"), T + 9);
    assert_eq!(thread(&h), ["q", "a"]);

    // The laptop's clock is 5 s behind; the peer said p, I answered b on the laptop, and
    // the peer's next line p2 reached this phone before the copy of b did.
    h.apply_at(&text(PEER, "p", T + 10 - 70), T + 10);
    h.apply_at(&text(PEER, "p2", T + 14 - 70), T + 14);
    h.apply_at(&own_copy_after(PEER, "b", T + 13 - 5, "p"), T + 20);
    assert_eq!(thread(&h), ["q", "a", "p", "b", "p2"]);

    // Offline for a while: the mailbox drains the question, the peer's quick "thanks"
    // (it reached the relay inside the copy's jitter), then the copy of my answer.
    let drain = T + 9_000;
    h.apply_at(&text(PEER, "q3", T + 100 - 70), drain);
    h.apply_at(&text(PEER, "thanks", T + 104 - 70), drain);
    h.apply_at(&own_copy_after(PEER, "a3", T + 102, "q3"), drain);
    assert_eq!(thread(&h)[5..], ["q3", "a3", "thanks"]);

    // A copy that sat in the laptop's outbox overnight (lid closed inside the jitter)
    // goes back to last night, not under this morning's messages.
    let morning = T + 40_000;
    h.apply_at(&text(PEER, "good morning", morning - 70), morning);
    h.apply_at(
        &own_copy_after(PEER, "night", T + 9_100, "thanks"),
        morning + 5,
    );
    assert_eq!(
        thread(&h)[5..],
        ["q3", "a3", "thanks", "night", "good morning"]
    );
    assert_eq!(h.last_message(PEER).unwrap().msg_id, "good morning");

    // Two copies sent in a burst (the second before the first was recorded there, so both
    // name the same message), arriving in reverse: the laptop's own order.
    h.apply_at(
        &own_copy_after(PEER, "c2", morning + 21, "good morning"),
        morning + 23,
    );
    h.apply_at(
        &own_copy_after(PEER, "c1", morning + 20, "good morning"),
        morning + 28,
    );
    // …and in order: the second goes after the first.
    h.apply_at(
        &own_copy_after(PEER, "d1", morning + 30, "c2"),
        morning + 31,
    );
    h.apply_at(
        &own_copy_after(PEER, "d2", morning + 31, "c2"),
        morning + 33,
    );
    assert_eq!(thread(&h)[9..], ["good morning", "c1", "c2", "d1", "d2"]);
}

#[test]
fn a_copy_from_an_older_laptop_falls_back_to_its_send_time() {
    let mut h = two_of_us();
    // The peer's clock runs 70 s behind; our laptop's is right. The laptop had p1, sent
    // m1, then received p2 — and its jittered copy of m1 reaches this device after p2.
    h.apply_at(&text(PEER, "p1", T - 70), T);
    h.apply_at(&text(PEER, "p2", T + 6 - 70), T + 6);
    h.apply_at(&own_copy(PEER, "m1", T + 2), T + 9);
    assert_eq!(thread(&h), ["p1", "m1", "p2"]);

    // Two laptop messages whose copies arrive in reverse (each copy has its own jitter),
    // with a peer message in between: the laptop's own order, then what came after.
    h.apply_at(&own_copy(PEER, "n2", T + 21), T + 22);
    h.apply_at(&text(PEER, "p3", T + 25 - 70), T + 25);
    h.apply_at(&own_copy(PEER, "n1", T + 20), T + 28);
    assert_eq!(thread(&h), ["p1", "m1", "p2", "n1", "n2", "p3"]);

    // A copy never goes above something this device sent before the laptop's message.
    send(&mut h, "here", T + 40);
    h.apply_at(&text(PEER, "p4", T + 43 - 70), T + 43);
    h.apply_at(&own_copy(PEER, "n3", T + 42), T + 47);
    assert_eq!(thread(&h)[6..], ["here", "n3", "p4"]);
}

#[test]
fn an_older_laptops_late_or_far_off_copy_is_placed_where_it_arrives() {
    let mut h = two_of_us();
    // A copy that took longer than the jitter allows (this device was offline, the copy
    // was retried): nothing tells it apart from a laptop clock that is behind, so it goes
    // where it arrives rather than above messages on an untrusted gap.
    h.apply_at(&text(PEER, "p1", T + 30), T + 30);
    h.apply_at(
        &own_copy(PEER, "late", T + 20),
        T + 20 + order::OWN_COPY_PROMPT_SECS + 1,
    );
    assert_eq!(thread(&h), ["p1", "late"]);
    // A laptop clock ahead of ours: its copy has nothing above it to go back over.
    h.apply_at(&text(PEER, "p2", T + 60), T + 60);
    h.apply_at(&own_copy(PEER, "ahead", T + 600), T + 65);
    assert_eq!(thread(&h), ["p1", "late", "p2", "ahead"]);
}

#[test]
fn an_offline_backlog_lands_in_the_relays_order_and_stays_put() {
    let mut h = two_of_us();
    h.apply_at(&text(PEER, "old", T), T);
    send(&mut h, "mine", T + 1);
    // Offline for a few hours. The peer's clock is a day behind; the laptop kept talking
    // to them. On reconnect the mailbox drains in the order the relay queued it, and I
    // send something in the middle of the drain.
    let drain = T + 18_000;
    h.apply_at(&text(PEER, "b1", skewed(T + 100, -DAY)), drain);
    h.apply_at(&own_copy(PEER, "l1", T + 200), drain);
    send(&mut h, "now", drain + 1);
    h.apply_at(&text(PEER, "b2", skewed(T + 300, -DAY)), drain + 1);
    h.apply_at(&own_copy(PEER, "l2", T + 400), drain + 1);
    let want = ["old", "mine", "b1", "l1", "now", "b2", "l2"];
    assert_eq!(thread(&h), want);

    // Stable: re-delivery, a reseal (lock and unlock) and a resync from the laptop that
    // holds the same messages in another order move nothing.
    h.apply_at(&text(PEER, "b1", skewed(T + 100, -DAY)), drain + 9);
    h.apply_at(&own_copy(PEER, "l1", T + 200), drain + 9);
    let key = [7u8; 32];
    let mut h = History::open(&key, &h.seal(&key));
    assert_eq!(thread(&h), want);
    let mut laptop = History::new();
    for (id, at) in [("l2", 1), ("b2", 2), ("old", 3), ("b1", 4), ("l1", 5)] {
        laptop.record(PEER, Direction::Incoming, id, id, T + at);
    }
    h.merge_from(&laptop);
    assert_eq!(thread(&h), want);
}

#[test]
fn a_history_written_by_an_older_build_is_left_as_it_was() {
    // 0.1.71 kept threads sorted by the senders' timestamps and stored no arrival time.
    // Its stored order is kept as it is (there is nothing to repair it from), and what
    // arrives after the upgrade goes below it, whatever its timestamp.
    let stored = serde_json::json!({
        "conversations": { PEER: { "disappearing_secs": null, "messages": [
            { "msg_id": "x", "direction": "incoming", "body": "x", "sent_at": T - 90,
              "delete_at": null },
            { "msg_id": "y", "direction": "outgoing", "body": "y", "sent_at": T,
              "delete_at": null, "status": "seen" },
        ]}},
        "contacts": { "peer": { "identity_key": PEER, "verified": true } },
    });
    let mut h = History::import_plaintext(stored.to_string().as_bytes()).expect("0.1.71 JSON");
    assert_eq!(thread(&h), ["x", "y"]);
    let x = &h.messages(PEER)[0];
    assert_eq!((x.received_at, x.from_device.as_deref()), (0, None));
    assert_eq!(x.shown_at(), T - 90);
    assert_eq!(x.arrived_at(), T - 90);

    h.apply_at(&text(PEER, "z", T - 70), T + 5);
    assert_eq!(thread(&h), ["x", "y", "z"]);
    // And what this build writes, an older one still reads: the new fields are extra.
    let back: serde_json::Value = serde_json::from_slice(&h.export_plaintext()).unwrap();
    let z = &back["conversations"][PEER]["messages"][2];
    assert_eq!(z["sent_at"], T - 70);
    assert_eq!(z["received_at"], T + 5);
}

#[test]
fn a_group_of_three_clocks_reads_in_the_order_it_happened() {
    let mut h = two_of_us();
    h.groups.insert(
        "g".into(),
        GroupRecord {
            members: [
                ("me", "me"),
                ("alice", "alice"),
                ("bob", "bob"),
                ("carol", "carol"),
            ]
            .into_iter()
            .map(|(username, key)| GroupMember {
                username: username.into(),
                identity_key: key.into(),
            })
            .collect(),
            ..GroupRecord::default()
        },
    );
    let mine = |h: &mut History, id: &str, at: u64| {
        h.record_group_message("g", "me", id, id, at, None, None);
    };
    // Alice's clock runs 70 s behind, Bob's an hour ahead, Carol's is right.
    h.apply_at(&group_text("alice", "a1", T - 70), T);
    mine(&mut h, "m1", T + 1);
    h.apply_at(&group_text("bob", "b1", T + 3_602), T + 2);
    h.apply_at(&group_text("carol", "c1", T + 3), T + 3);
    h.apply_at(&group_text("alice", "a2", T + 4 - 70), T + 4);
    h.apply_at(&group_text("bob", "b2", T + 3_605), T + 5);
    // The laptop's copy of my message comes back to where I sent it, above Carol's
    // answer that reached this device first; Bob's copy that the relay delivered late
    // goes above his own later one.
    h.apply_at(&group_text("carol", "c2", T + 8), T + 8);
    h.apply_at(&group_text(LAPTOP, "l1", T + 6), T + 12);
    h.apply_at(&group_text("bob", "b0", T + 3_601), T + 13);
    let g = &h.group("g").unwrap().messages;
    assert_eq!(
        ids(g),
        ["a1", "m1", "b0", "b1", "c1", "a2", "b2", "l1", "c2"]
    );
    // The laptop's copy is filed as ours.
    assert_eq!(g[7].sender.as_deref(), Some("me"));
}

#[test]
fn timers_edits_reactions_receipts_pins_and_call_chips_still_work() {
    let mut h = two_of_us();
    h.set_timer(PEER, Some(3_600));
    send(&mut h, "mine", T);
    let mut theirs = text(PEER, "theirs", T + 5 - 70);
    if let InboundEvent::Message { expire_secs, .. } = &mut theirs {
        *expire_secs = Some(3_600);
    }
    h.apply_at(&theirs, T + 5);
    assert_eq!(thread(&h), ["mine", "theirs"]);
    // Disappearing timers still count from the sender's time, so both sides delete the
    // message at the same moment.
    assert_eq!(
        h.message(PEER, "theirs").unwrap().delete_at,
        Some(T + 5 - 70 + 3_600)
    );
    assert_eq!(h.message(PEER, "mine").unwrap().delete_at, Some(T + 3_600));

    // A call chip, recorded on this device's clock, is not jumped by a slow peer either.
    h.record_call_event(PEER, "📞 Call · 0:42", T + 20);
    h.apply_at(&text(PEER, "after-call", T + 21 - 70), T + 21);
    assert_eq!(thread(&h)[2..], ["call-1750000020-2", "after-call"]);

    // Everything that names a message finds it wherever it sits.
    h.apply_at(
        &InboundEvent::MessageEdited {
            sender_identity_key: PEER.into(),
            msg_id: "theirs".into(),
            body: "edited".into(),
        },
        T + 30,
    );
    h.apply_at(
        &InboundEvent::Reaction {
            sender_identity_key: PEER_PHONE.into(),
            target_msg_id: "mine".into(),
            emoji: "👍".into(),
            add: true,
        },
        T + 31,
    );
    h.apply_at(
        &InboundEvent::Receipt {
            sender_identity_key: PEER.into(),
            ids: vec!["mine".into()],
            seen: true,
        },
        T + 32,
    );
    h.apply_at(
        &InboundEvent::MessagePinned {
            sender_identity_key: PEER.into(),
            msg_id: "after-call".into(),
            pin: true,
        },
        T + 33,
    );
    assert!(h.set_msg_pinned(PEER, "mine", true));
    h.apply_at(
        &InboundEvent::MessageDeleted {
            sender_identity_key: PEER.into(),
            msg_id: "theirs".into(),
        },
        T + 34,
    );
    let mine = h.message(PEER, "mine").unwrap();
    assert_eq!(mine.status, DeliveryStatus::Seen);
    assert_eq!(mine.reactions.len(), 1);
    assert!(h.message(PEER, "theirs").is_none());
    let pinned: Vec<&str> = h
        .messages(PEER)
        .iter()
        .filter(|m| m.pinned)
        .map(|m| m.msg_id.as_str())
        .collect();
    assert_eq!(pinned, ["mine", "after-call"], "pins list in thread order");

    // Note to self: a note written on the laptop lands where it was written too.
    h.record_full(
        crate::NOTE_TO_SELF_PEER,
        Direction::Outgoing,
        "n1",
        "n1",
        T + 40,
        None,
        None,
    );
    h.record_full(
        crate::NOTE_TO_SELF_PEER,
        Direction::Outgoing,
        "n3",
        "n3",
        T + 45,
        None,
        None,
    );
    h.apply_at(&own_copy(crate::NOTE_TO_SELF_PEER, "n2", T + 42), T + 48);
    assert_eq!(
        ids(h.messages(crate::NOTE_TO_SELF_PEER)),
        ["n1", "n2", "n3"]
    );
}

#[test]
fn the_time_shown_is_the_senders_but_never_later_than_its_arrival() {
    let mut h = two_of_us();
    h.apply_at(&text(PEER, "slow", T - 70), T);
    h.apply_at(&text(PEER, "fast", T + 3_600), T + 1);
    send(&mut h, "mine", T + 2);
    let at = |id| {
        let m = h.message(PEER, id).unwrap();
        (m.shown_at(), m.arrived_at())
    };
    assert_eq!(at("slow"), (T - 70, T));
    assert_eq!(at("fast"), (T + 1, T + 1));
    assert_eq!(at("mine"), (T + 2, T + 2));
}

#[test]
fn merging_keeps_this_devices_order_and_adds_the_rest_where_the_other_had_it() {
    let mut h = two_of_us();
    for (id, at) in [("a", 1), ("c", 2), ("e", 3)] {
        send(&mut h, id, T + at);
    }
    let mut other = History::new();
    // The other device saw b between a and c, d and f after e, and z before everything.
    for (id, at) in [
        ("z", 1),
        ("a", 2),
        ("b", 3),
        ("c", 4),
        ("e", 5),
        ("d", 6),
        ("f", 7),
    ] {
        other.record(PEER, Direction::Incoming, id, id, T + at);
    }
    h.merge_from(&other);
    assert_eq!(thread(&h), ["z", "a", "b", "c", "e", "d", "f"]);
    // A brand-new device simply takes the other's order.
    let mut fresh = History::new();
    fresh.merge_from(&other);
    assert_eq!(
        ids(fresh.messages(PEER)),
        ["z", "a", "b", "c", "e", "d", "f"]
    );
}

#[test]
fn my_own_message_goes_where_i_sent_it_not_where_its_post_returned() {
    let mut h = two_of_us();
    // I sent "1" at T; its post took three seconds, and the peer's answer to it (they got
    // it from the relay at once) reached this device first.
    h.apply_at(&text(PEER, "2", T + 2 - 70), T + 2);
    send(&mut h, "1", T);
    assert_eq!(thread(&h), ["1", "2"]);
    // Two quick sends whose posts returned in reverse.
    send(&mut h, "b", T + 11);
    send(&mut h, "a", T + 10);
    assert_eq!(thread(&h)[2..], ["a", "b"]);
    // A file whose upload took a minute is not filed back over what came meanwhile.
    h.apply_at(&text(PEER, "meanwhile", T + 40 - 70), T + 40);
    h.record_attachment(
        PEER,
        Direction::Outgoing,
        "file",
        serde_json::from_value(serde_json::json!({
            "blob_id": "b", "key": "k", "filename": "file", "size": 1,
            "content_hash": "h", "ts": T + 20,
        }))
        .unwrap(),
        T + 20,
        None,
    );
    assert_eq!(thread(&h)[4..], ["meanwhile", "file"]);
}

#[test]
fn released_group_content_keeps_its_devices_order() {
    let mut h = two_of_us();
    h.groups.insert("g".into(), GroupRecord::default());
    // Dave's first message beat the roster change that added him: held, then released.
    h.hold_group_content(
        "g",
        "dave",
        "dave-phone",
        HeldGroupContent::Message {
            msg_id: "d2".into(),
            body: "d2".into(),
            sent_at: T + 5,
            expire_secs: None,
            reply: None,
            forwarded: false,
        },
        T + 6,
    );
    h.groups.get_mut("g").unwrap().members.push(GroupMember {
        username: "dave".into(),
        identity_key: "dave".into(),
    });
    h.device_owner.insert("dave-phone".into(), "dave".into());
    h.replay_held_group_content("g", T + 8);
    // His earlier message, delivered late, still goes above it.
    h.apply_at(&group_text("dave-phone", "d1", T + 4), T + 9);
    assert_eq!(ids(&h.group("g").unwrap().messages), ["d1", "d2"]);
}

#[test]
fn a_group_copy_of_mine_names_its_place_too() {
    let mut h = two_of_us();
    h.groups.insert(
        "g".into(),
        GroupRecord {
            members: [("me", "me"), ("carol", "carol")]
                .into_iter()
                .map(|(username, key)| GroupMember {
                    username: username.into(),
                    identity_key: key.into(),
                })
                .collect(),
            ..GroupRecord::default()
        },
    );
    h.apply_at(&group_text("carol", "c1", T), T + 30);
    h.apply_at(&group_text("carol", "c2", T + 40), T + 40);
    let mut mine = group_text(LAPTOP, "m1", T + 5);
    if let InboundEvent::GroupMessage { after, .. } = &mut mine {
        *after = Some("c1".into());
    }
    h.apply_at(&mine, T + 60);
    assert_eq!(ids(&h.group("g").unwrap().messages), ["c1", "m1", "c2"]);
}

#[test]
fn the_place_a_copy_names_skips_this_devices_own_chips() {
    let mut h = two_of_us();
    send(&mut h, "x", T);
    h.record_system(PEER, "Disappearing messages: 1 hour", T + 1);
    assert_eq!(h.anchor_for(PEER, None).as_deref(), Some("x"));
    // A note recorded before its copy is built names the one above it.
    let note = crate::NOTE_TO_SELF_PEER;
    h.record_full(note, Direction::Outgoing, "n1", "n1", T, None, None);
    h.record_full(note, Direction::Outgoing, "n2", "n2", T + 1, None, None);
    assert_eq!(h.anchor_for(note, Some("n2")).as_deref(), Some("n1"));
    assert_eq!(h.anchor_for(note, Some("n1")), None);
    assert_eq!(h.anchor_for("nobody", None), None);
}

#[test]
fn merging_threads_that_disagree_keeps_this_devices_order() {
    let mut h = two_of_us();
    for (id, at) in [("a", 1), ("b", 2), ("c", 3)] {
        send(&mut h, id, T + at);
    }
    let mut other = History::new();
    for (id, at) in [("c", 1), ("a", 2), ("x", 3), ("b", 4)] {
        other.record(PEER, Direction::Incoming, id, id, T + at);
    }
    h.merge_from(&other);
    assert_eq!(thread(&h), ["a", "x", "b", "c"]);
}
