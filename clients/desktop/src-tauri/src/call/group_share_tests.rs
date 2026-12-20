//! Group-call caps through the real offer handler: a group of four with a real signed
//! membership epoch, the coordinator checked against it, and offers delivered exactly as
//! the delivery loop delivers them (`handle_group_call_offer`).
//!
//! Identity keys are chosen to put each pair on a known side of glare: the smaller key owns
//! a pair and its ticket wins, so an offer from Bob — whose key sorts after ours — is one
//! whose ticket this device ignores. What it says about Bob must not be ignored with it.

use super::group_offer::handle_group_call_offer;
use crate::call::switches::{CallMedia, Capturing};
use crate::call::system::switches_tests::a_group_call;
use crate::*;
use client_core::groupshare::{caps_for, PeerCaps};
use client_core::media::Track;

/// This device.
const ME: &str = "m-key-me";
/// Sorts after us: we own the pair, his tickets lose glare.
const BOB: &str = "z-key-bob";
/// Bob's linked device, a different version from his phone.
const BOB_DESKTOP: &str = "z-key-bob-desktop";
/// Its device id (a linked device's is 128 random bits; the primary's is "0").
const BOB_DESKTOP_ID: &str = "b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0";
/// Sorts before us: she owns the pair, her ticket is the one used.
const CAROL: &str = "a-key-carol";

/// A group call in the making: the session, and the call every offer below names.
struct Mesh {
    inner: Arc<Mutex<Session>>,
    client: Arc<Client>,
    group_id: String,
    coordinator: GroupCoordinator,
    call_instance: String,
    ring_id: String,
    deadline: GroupRingDeadline,
}

fn mesh() -> Mesh {
    // Alice made the group (a real admin signature) and rang the call (the coordinator).
    let alice = crypto_core::create_account_with_username("alice", "Test-Password-123!")
        .unwrap()
        .0;
    let alice_key = alice.ratchet_ref().identity_key();
    let group_id = client_core::callstate::random_call_id();
    let members = [
        ("alice", alice_key.as_str()),
        ("me", ME),
        ("bob", BOB),
        ("carol", CAROL),
    ]
    .map(|(username, key)| client_core::GroupMemberEntry {
        username: username.into(),
        identity_key: key.into(),
    })
    .to_vec();
    let epoch = client_core::GroupMembershipEpoch::genesis(
        group_id.clone(),
        members,
        alice.ratchet_ref().signing_key(),
        alice_key.clone(),
        now_secs(),
        |p| alice.ratchet_ref().sign(p),
    );
    let client = Arc::new(Client::new("http://127.0.0.1:1", "ws://127.0.0.1:1", ""));
    let mut s = Session::default();
    assert!(matches!(
        s.history.adopt_group_epoch(&epoch),
        client_core::GroupEpochOutcome::Created
    ));
    // Bob has two devices: the phone (primary) and a linked desktop.
    s.history
        .pin_roster(
            "bob",
            1,
            1,
            BOB,
            [("0", BOB), (BOB_DESKTOP_ID, BOB_DESKTOP)]
                .map(|(device_id, key)| client_core::history::RosterDevice {
                    device_id: device_id.into(),
                    identity_key: key.into(),
                    signing_key: String::new(),
                })
                .to_vec(),
        )
        .unwrap();
    s.client = Some(client.clone());
    let created_at = now_secs();
    Mesh {
        inner: Arc::new(Mutex::new(s)),
        coordinator: GroupCoordinator {
            username: "alice".into(),
            identity_key: alice_key,
            device_id: "0".into(),
            reply_to_mailbox: client.device_mailbox("alice", "0").unwrap(),
        },
        client,
        group_id,
        call_instance: client_core::callstate::random_call_id(),
        ring_id: client_core::callstate::random_call_id(),
        deadline: GroupRingDeadline {
            created_at,
            ring_expires_at: created_at + client_core::callstate::CALL_RING_TIMEOUT_SECS,
            expires_at: created_at + client_core::callstate::CALL_SIGNAL_TTL_SECS,
        },
    }
}

impl Mesh {
    /// Put this device in the call, as `spawn_group_call` leaves it.
    async fn join(&self) {
        self.join_with(CallMedia::inert()).await;
    }

    /// The same, with these switches.
    async fn join_with(&self, media: CallMedia) {
        let mut call = a_group_call("ring", media);
        call.call_instance = self.call_instance.clone();
        call.ring_id = self.ring_id.clone();
        call.group_id = self.group_id.clone();
        call.coordinator = self.coordinator.clone();
        call.deadline = self.deadline;
        call.my_key = ME.into();
        self.inner.lock().await.group_call = Some(call);
    }

    /// One member device's offer for its leg with us, as the delivery loop hands it over.
    async fn offer(&self, from: &str, key: &str, device: &str, caps: Vec<String>, resume: bool) {
        let ticket = client_core::call::CallTicket::mint();
        let event = InboundEvent::GroupCallOfferedV2 {
            sender_identity_key: key.into(),
            sender_username: from.into(),
            group_id: self.group_id.clone(),
            call_instance_id: self.call_instance.clone(),
            ring_id: self.ring_id.clone(),
            offer_id: client_core::callstate::random_call_id(),
            call_id: ticket.call_id,
            key_b64: ticket.key_b64,
            created_at: self.deadline.created_at,
            ring_expires_at: self.deadline.ring_expires_at,
            expires_at: self.deadline.expires_at,
            caller_device_id: device.into(),
            coordinator_username: self.coordinator.username.clone(),
            coordinator_identity_key: self.coordinator.identity_key.clone(),
            coordinator_device_id: self.coordinator.device_id.clone(),
            coordinator_reply_to_mailbox: self.coordinator.reply_to_mailbox.clone(),
            resume,
            caps,
        };
        handle_group_call_offer(&self.inner, &self.client, event).await;
    }

    async fn caps(&self) -> PeerCaps {
        let s = self.inner.lock().await;
        s.group_call
            .as_ref()
            .expect("in the call")
            .peer_caps
            .clone()
    }
}

/// The offer whose ticket loses glare is still the peer's word on what it can do, and the
/// only word we get: the owner of a pair never hears from the peer again. Learnt from both
/// sides of glare, from an old member (nothing advertised) as from a new one.
#[tokio::test]
async fn an_offer_whose_ticket_loses_glare_still_tells_us_its_caps() {
    let m = mesh();
    m.join().await;
    // Carol's leg is up already: her (winning) ticket is not re-joined by this test.
    m.inner
        .lock()
        .await
        .group_call
        .as_mut()
        .unwrap()
        .legs_added
        .insert(CAROL.into());
    assert!(
        ME < BOB && CAROL < ME,
        "the keys put each pair where this test needs it"
    );
    m.offer("bob", BOB, "0", caps_for(true), false).await;
    m.offer("carol", CAROL, "0", Vec::new(), false).await;
    let caps = m.caps().await;
    assert!(caps.group_share(BOB), "lost glare, and its caps with it");
    assert_eq!(
        caps.get(CAROL),
        Some(Vec::new()),
        "a v0.1.68 member: known voice only"
    );
    assert!(!caps.group_share(CAROL));
}

/// A dropped leg is re-offered by its owner — us, for Bob — and Bob sends nothing new: his
/// caps have to outlast the leg they came with. The other way round, a re-offer (`resume`)
/// from the owner is a fresh word from that device and replaces what it said before.
#[tokio::test]
async fn caps_outlast_a_dropped_leg_and_follow_the_owners_reoffer() {
    let m = mesh();
    m.join().await;
    m.inner
        .lock()
        .await
        .group_call
        .as_mut()
        .unwrap()
        .legs_added
        .insert(CAROL.into());
    m.offer("bob", BOB, "0", caps_for(true), false).await;
    m.offer("carol", CAROL, "0", Vec::new(), false).await;
    // Bob's leg ran on our ticket, and dropped: what the media pump's `PeerLeft` leaves.
    {
        let mut s = m.inner.lock().await;
        let call = s.group_call.as_mut().unwrap();
        call.my_tickets
            .insert("bob".into(), ("used-room".into(), "k".into()));
        call.used_call_ids.insert("used-room".into());
        call.legs_added.remove(BOB);
        call.connected.lock().unwrap().remove(BOB);
    }
    // Our re-offer (the owner path): a fresh room for Bob, nothing heard from him.
    establish_group_leg(
        m.inner.clone(),
        m.client.clone(),
        m.call_instance.clone(),
        BOB.into(),
        "bob".into(),
        None,
    )
    .await;
    assert!(m.caps().await.group_share(BOB), "lost with the leg");
    // Carol owns hers; she re-offers after a restart that brought her up to date.
    m.inner
        .lock()
        .await
        .group_call
        .as_mut()
        .unwrap()
        .legs_added
        .insert(CAROL.into());
    m.offer("carol", CAROL, "0", caps_for(true), true).await;
    let caps = m.caps().await;
    assert!(caps.group_share(CAROL), "the re-offer is her newest word");
    assert!(caps.group_share(BOB));
}

/// Offers that arrive while this device rings — or waits to hear it won the answer — are
/// held with their tickets until the accept, and so are their caps, whichever side of glare
/// each pair falls on: `finish_group_call_accept` hands `peer_caps` to the call it starts.
#[tokio::test]
async fn caps_from_offers_held_while_ringing_go_into_the_call() {
    // Rung by Bob: a ring presented under this test's own handle.
    let _device = crate::test_device::share().await;
    let m = mesh();
    // The ring itself, from an idle device.
    m.offer("bob", BOB, "0", caps_for(true), false).await;
    {
        let s = m.inner.lock().await;
        let ringing = s.group_incoming.as_ref().expect("a fresh ring");
        assert!(ringing.peer_caps.group_share(BOB), "the ringer's own caps");
    }
    m.offer("carol", CAROL, "0", Vec::new(), false).await;
    {
        let s = m.inner.lock().await;
        let ringing = s.group_incoming.as_ref().unwrap();
        assert_eq!(ringing.offers.len(), 2);
        assert_eq!(ringing.peer_caps.get(CAROL), Some(Vec::new()));
    }
    // Answered, waiting for the coordinator's winner: still collecting.
    {
        let mut s = m.inner.lock().await;
        let offer = s.group_incoming.take().unwrap();
        s.group_claiming = Some(PendingGroupClaim {
            offer,
            claim_nonce: client_core::callstate::random_call_id(),
            answering_device_id: "0".into(),
            won: None,
            offers_out: false,
        });
    }
    m.offer("bob", BOB_DESKTOP, BOB_DESKTOP_ID, caps_for(true), false)
        .await;
    let s = m.inner.lock().await;
    let claim = s.group_claiming.as_ref().unwrap();
    for key in [BOB, BOB_DESKTOP] {
        assert!(claim.offer.peer_caps.group_share(key), "{key}");
    }
    assert!(!claim.offer.peer_caps.group_share(CAROL));
}

/// Caps are per device: only the device that won its account's answer joins legs, and a
/// member's phone and desktop may be two versions. Bob's phone is old and his desktop new;
/// whether Bob can see a share is a question about the one in the call. A device his
/// roster does not have proves nothing about him.
#[tokio::test]
async fn caps_belong_to_the_device_that_sent_them() {
    let m = mesh();
    m.join().await;
    m.offer("bob", BOB, "0", Vec::new(), false).await;
    m.offer("bob", BOB_DESKTOP, BOB_DESKTOP_ID, caps_for(true), false)
        .await;
    m.offer(
        "bob",
        "z-key-mallory",
        &"e".repeat(32),
        caps_for(true),
        false,
    )
    .await;
    let caps = m.caps().await;
    assert!(!caps.group_share(BOB));
    assert!(caps.group_share(BOB_DESKTOP));
    assert_eq!(
        caps.get("z-key-mallory"),
        None,
        "not on Bob's roster: refused"
    );
    // What the page is told about Bob depends on which of his devices is in the call.
    let page = |device: &str| {
        let connected = std::collections::HashMap::from([(device.to_string(), "bob".to_string())]);
        crate::call::group_share::member_caps(&connected, &caps)
    };
    assert_eq!(page(BOB), serde_json::json!({ "bob": false }));
    assert_eq!(page(BOB_DESKTOP), serde_json::json!({ "bob": true }));
}

impl Mesh {
    /// A member's group terminal (`reason`), as the delivery loop hands it over.
    async fn terminal(&self, from_key: &str, reason: client_core::callstate::CallTerminalReason) {
        let event = InboundEvent::GroupCallTerminalV2 {
            sender_identity_key: from_key.into(),
            group_id: self.group_id.clone(),
            call_instance_id: self.call_instance.clone(),
            ring_id: self.ring_id.clone(),
            reason,
            actor_device_id: "0".into(),
            coordinator_username: self.coordinator.username.clone(),
            coordinator_identity_key: self.coordinator.identity_key.clone(),
            coordinator_device_id: self.coordinator.device_id.clone(),
            expires_at: self.deadline.expires_at,
        };
        super::group_signal::handle_group_answer_signal(&self.inner, &self.client, event).await;
    }

    /// Names this device has for the members (a terminal is attributed by name).
    async fn know_names(&self) {
        let mut s = self.inner.lock().await;
        let alice = self.coordinator.identity_key.clone();
        for (username, key) in [("alice", alice.as_str()), ("bob", BOB), ("carol", CAROL)] {
            s.history.pin_contact(username, key, true);
        }
    }
}

thread_local! {
    static STOPPED: std::cell::RefCell<Vec<Capturing>> = const { std::cell::RefCell::new(Vec::new()) };
}

fn record(was: Capturing) {
    STOPPED.with(|s| s.borrow_mut().push(was));
}

/// The coordinator ending the call for everyone is one more way a group call ends, through
/// the real terminal handler, and the call's capture goes with it.
#[tokio::test]
async fn the_coordinators_end_takes_the_group_call_s_capture_with_it() {
    let m = mesh();
    m.know_names().await;
    let media = CallMedia::stopping_with(record);
    crate::call::capture::switch_screen(&media, true);
    m.join_with(media).await;
    m.terminal(
        &m.coordinator.identity_key.clone(),
        client_core::callstate::CallTerminalReason::CallerCancelled,
    )
    .await;
    assert!(m.inner.lock().await.group_call.is_none(), "the call ended");
    let stopped: Vec<Capturing> = STOPPED.with(|s| s.borrow_mut().drain(..).collect());
    assert_eq!(
        stopped,
        vec![Capturing {
            camera: false,
            screen: true,
            screen_audio: false
        }]
    );
}

/// A member's stream id is theirs for the call: kept through a dropped leg and its re-offer
/// (nothing on that path lets it go), given back when they leave — their terminal — and
/// theirs again if they come back on the same device.
#[tokio::test]
async fn a_member_s_stream_id_goes_when_they_leave_and_not_before() {
    let m = mesh();
    m.know_names().await;
    m.join().await;
    let (bob, carol) = {
        let s = m.inner.lock().await;
        let streams = &s.group_call.as_ref().unwrap().stage;
        (
            streams.id(BOB, Track::Screen).unwrap(),
            streams.id(CAROL, Track::Screen).unwrap(),
        )
    };
    // Bob's leg drops and is re-offered: same id.
    m.inner
        .lock()
        .await
        .group_call
        .as_mut()
        .unwrap()
        .legs_added
        .remove(BOB);
    m.offer("bob", BOB, "0", caps_for(true), false).await;
    let held = |m: &Mesh| {
        let m = m.inner.clone();
        async move {
            let s = m.lock().await;
            let streams = &s.group_call.as_ref().unwrap().stage;
            (
                streams.get(BOB, Track::Screen),
                streams.get(CAROL, Track::Screen),
            )
        }
    };
    assert_eq!(held(&m).await, (Some(bob), Some(carol)));
    // Bob hangs up: his id goes back; Carol's stays.
    m.terminal(
        BOB,
        client_core::callstate::CallTerminalReason::DeclinedHere,
    )
    .await;
    assert_eq!(held(&m).await, (None, Some(carol)));
    // Back on the same device: the same id.
    let again = m
        .inner
        .lock()
        .await
        .group_call
        .as_ref()
        .unwrap()
        .stage
        .id(BOB, Track::Screen);
    assert_eq!(again, Some(bob));
}

/// The join window (fixed on v0.1.69 by `group_join`): between the
/// coordinator naming this device winner and `spawn_group_call` installing the call, the won
/// claim stays in `group_claiming`. A member who joined at the same moment offers its leg
/// into that window: the offer is held for the call — not taken for a new ring of the call
/// this device is joining — and its caps go with it, into the very handle the call starts
/// with (`group_join::starting_caps`).
///
/// (Written on v0.1.68 as an ignored reproducer, whose setup took the claim out as the
/// winner branch then did; the winner branch now leaves it in, marked won, and so does this.)
#[tokio::test]
async fn an_offer_in_the_join_window_does_not_ring_again() {
    // Rung by Bob: a ring presented under this test's own handle.
    let _device = crate::test_device::share().await;
    use crate::call::group_join::{mark_won, starting_caps, GroupSetup};
    let m = mesh();
    m.offer("bob", BOB, "0", caps_for(true), false).await; // rung by Bob
    let nonce = client_core::callstate::random_call_id();
    let call_instance = {
        // Answered, and won: what `group_call_accept_inner` and the winner branch leave
        // while `finish_group_call_accept` warms routes and posts offers off-lock.
        let mut s = m.inner.lock().await;
        let offer = s.group_incoming.take().unwrap();
        let _ = s.calls().registry.transition(
            &offer.call_instance,
            &offer.ring_id,
            client_core::callstate::CallPhase::Claiming,
            now_secs(),
        );
        let (group_id, call_instance, ring_id) = (
            offer.group_id.clone(),
            offer.call_instance.clone(),
            offer.ring_id.clone(),
        );
        s.group_claiming = Some(PendingGroupClaim {
            offer,
            claim_nonce: nonce.clone(),
            answering_device_id: "0".into(),
            won: None,
            offers_out: false,
        });
        assert!(
            mark_won(&mut s, &group_id, &call_instance, &ring_id, &nonce, "0").is_some(),
            "the claim is ours"
        );
        call_instance
    };
    // Carol won her own answer at the same moment; her offer lands in the window.
    m.offer("carol", CAROL, "0", caps_for(true), false).await;
    let s = m.inner.lock().await;
    assert!(
        s.group_incoming.is_none(),
        "rang again for the call it is joining"
    );
    let claim = s.group_claiming.as_ref().expect("still being joined");
    assert!(
        claim.offer.offers.contains_key(CAROL),
        "her ticket was lost"
    );
    let setup = GroupSetup::Join {
        claim_nonce: nonce.clone(),
    };
    let caps = starting_caps(&s, &call_instance, &setup);
    assert!(caps.group_share(BOB) && caps.group_share(CAROL));
}

impl Mesh {
    /// A re-offer (`resume`) from a member device, stamped `created_at`, of room `ticket`.
    async fn reoffer(&self, from: &str, key: &str, caps: Vec<String>, created_at: u64, room: &str) {
        let event = InboundEvent::GroupCallOfferedV2 {
            sender_identity_key: key.into(),
            sender_username: from.into(),
            group_id: self.group_id.clone(),
            call_instance_id: self.call_instance.clone(),
            ring_id: self.ring_id.clone(),
            offer_id: client_core::callstate::random_call_id(),
            call_id: room.into(),
            key_b64: client_core::call::CallTicket::mint().key_b64,
            created_at,
            ring_expires_at: created_at + client_core::callstate::CALL_RING_TIMEOUT_SECS,
            expires_at: created_at + client_core::callstate::CALL_SIGNAL_TTL_SECS,
            caller_device_id: "0".into(),
            coordinator_username: self.coordinator.username.clone(),
            coordinator_identity_key: self.coordinator.identity_key.clone(),
            coordinator_device_id: self.coordinator.device_id.clone(),
            coordinator_reply_to_mailbox: self.coordinator.reply_to_mailbox.clone(),
            resume: true,
            caps,
        };
        handle_group_call_offer(&self.inner, &self.client, event).await;
    }
}

/// Caps are learnt from a device's newest offer only. A copy of an older one that arrives
/// late — an owner's re-offer of a room the pair has since moved on from, which the leg
/// logic refuses as older — must not put back what the device said before; nor a replay of
/// a room already used. A member who leaves and comes back starts afresh.
#[tokio::test]
async fn a_late_older_offer_does_not_overwrite_newer_caps() {
    let m = mesh();
    m.know_names().await;
    m.join().await;
    // Carol owns her pair with us; her leg is up, so her rooms are held, not joined.
    m.inner
        .lock()
        .await
        .group_call
        .as_mut()
        .unwrap()
        .legs_added
        .insert(CAROL.into());
    let base = now_secs() - 30;
    let room = |n: u32| format!("{:032x}", 0xc0ffee00u32 + n);
    m.reoffer("carol", CAROL, Vec::new(), base + 20, &room(1))
        .await;
    assert_eq!(m.caps().await.get(CAROL), Some(Vec::new()));
    // Her offer from ten seconds before that, delayed: not her word any more.
    m.reoffer("carol", CAROL, caps_for(true), base + 10, &room(2))
        .await;
    assert!(!m.caps().await.group_share(CAROL), "an older offer won");
    // The same stamp, delivered later: that one counts.
    m.reoffer("carol", CAROL, caps_for(true), base + 20, &room(3))
        .await;
    assert!(m.caps().await.group_share(CAROL));
    // A replay of a room this call already used, however it is stamped: nothing.
    m.inner
        .lock()
        .await
        .group_call
        .as_mut()
        .unwrap()
        .used_call_ids
        .insert(room(4));
    m.reoffer("carol", CAROL, Vec::new(), base + 25, &room(4))
        .await;
    assert!(
        m.caps().await.group_share(CAROL),
        "a replayed room's offer won"
    );
    // She leaves, and comes back (a fresh offer of the ring's own stamp): learnt.
    m.terminal(
        CAROL,
        client_core::callstate::CallTerminalReason::DeclinedHere,
    )
    .await;
    m.offer("carol", CAROL, "0", Vec::new(), false).await;
    assert_eq!(m.caps().await.get(CAROL), Some(Vec::new()));
}
