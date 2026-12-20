//! A small group-call mesh for the shell's tests: a group with a real signed membership
//! epoch, member devices with their own sessions, offers and terminals as the delivery loop
//! hands them over, and a stand-in relay per device that writes down which call rooms the
//! device asks to join and which envelopes it posts. See `group_join_tests` and
//! `group_legs_tests` for what is proved with it.
//!
//! Keys put each pair on a known side of glare (the smaller key owns the pair's room):
//! Bob owns his pair with Carol, Dave owns his pair with Bob.

use std::collections::HashMap;
use std::time::Duration;

use super::group_join::{install_group_call, mark_won, starting_mute, GroupSetup, HeldOffers};
use super::group_offer::handle_group_call_offer;
use crate::call::switches::Mute;
use crate::call::system::switches_tests::a_group_call;
use crate::engine::observed;
use crate::*;
use client_core::callstate::{
    random_call_id, CallPhase, CallTerminalReason, CALL_RING_TIMEOUT_SECS, CALL_SIGNAL_TTL_SECS,
};

pub(crate) const BOB: &str = "m-key-bob";
/// Sorts after Bob: Bob owns their pair.
pub(crate) const CAROL: &str = "z-key-carol";
/// Sorts before Bob: Dave owns theirs.
pub(crate) const DAVE: &str = "a-key-dave";

pub(crate) type Ticket = (String, String);

pub(crate) fn ticket() -> Ticket {
    let t = client_core::call::CallTicket::mint();
    (t.call_id, t.key_b64)
}

pub(crate) use super::test_relay::{room_recorder, Asked};

/// One logical ring: who coordinates it and when it ends.
#[derive(Clone)]
pub(crate) struct Ring {
    pub(crate) call_instance: String,
    pub(crate) ring_id: String,
    pub(crate) coordinator: GroupCoordinator,
    pub(crate) deadline: GroupRingDeadline,
}

/// A group of four — Alice (a real account: she signs the membership epoch, and she rings),
/// Bob, Carol, Dave — and Alice's ring.
pub(crate) struct Group {
    /// Every member's (username, key), Alice included.
    pub(crate) members: Vec<(String, String)>,
    pub(crate) group_id: String,
    pub(crate) epoch: client_core::GroupMembershipEpoch,
    pub(crate) alice_key: String,
    pub(crate) ring: Ring,
}

/// `ring_left`: seconds until the ring's own window runs out.
pub(crate) fn group(ring_left: u64) -> Group {
    let alice = account("alice");
    group_with(
        &alice,
        &[("bob", BOB), ("carol", CAROL), ("dave", DAVE)],
        ring_left,
    )
}

pub(crate) fn account(username: &str) -> crypto_core::Account {
    crypto_core::create_account_with_username(username, "Test-Password-123!")
        .unwrap()
        .0
}

/// Alice's group with these other members, and Alice's ring.
pub(crate) fn group_with(
    alice: &crypto_core::Account,
    others: &[(&str, &str)],
    ring_left: u64,
) -> Group {
    let alice_key = alice.ratchet_ref().identity_key();
    let group_id = random_call_id();
    let names: Vec<(String, String)> = std::iter::once(("alice", alice_key.as_str()))
        .chain(others.iter().copied())
        .map(|(username, key)| (username.to_string(), key.to_string()))
        .collect();
    let members = names
        .iter()
        .map(|(username, key)| client_core::GroupMemberEntry {
            username: username.clone(),
            identity_key: key.clone(),
        })
        .collect();
    let epoch = client_core::GroupMembershipEpoch::genesis(
        group_id.clone(),
        members,
        alice.ratchet_ref().signing_key(),
        alice_key.clone(),
        now_secs(),
        |p| alice.ratchet_ref().sign(p),
    );
    let ring = ring_by("alice", &alice_key, ring_left);
    Group {
        members: names,
        group_id,
        epoch,
        alice_key,
        ring,
    }
}

/// A fresh ring coordinated by `username` (device "0").
pub(crate) fn ring_by(username: &str, key: &str, ring_left: u64) -> Ring {
    let mailboxes = Client::new("http://127.0.0.1:1", "ws://127.0.0.1:1/v1/ws", "");
    let created_at = now_secs() + ring_left - CALL_RING_TIMEOUT_SECS;
    Ring {
        call_instance: random_call_id(),
        ring_id: random_call_id(),
        coordinator: GroupCoordinator {
            username: username.into(),
            identity_key: key.into(),
            device_id: "0".into(),
            reply_to_mailbox: mailboxes.device_mailbox(username, "0").unwrap(),
        },
        deadline: GroupRingDeadline {
            created_at,
            ring_expires_at: created_at + CALL_RING_TIMEOUT_SECS,
            expires_at: created_at + CALL_SIGNAL_TTL_SECS,
        },
    }
}

/// A member's offer of its pair leg for `ring`, as the delivery loop hands it over.
pub(crate) fn offer(
    group_id: &str,
    ring: &Ring,
    from: &str,
    key: &str,
    ticket: &Ticket,
) -> InboundEvent {
    InboundEvent::GroupCallOfferedV2 {
        sender_identity_key: key.into(),
        sender_username: from.into(),
        group_id: group_id.into(),
        call_instance_id: ring.call_instance.clone(),
        ring_id: ring.ring_id.clone(),
        offer_id: random_call_id(),
        call_id: ticket.0.clone(),
        key_b64: ticket.1.clone(),
        created_at: ring.deadline.created_at,
        ring_expires_at: ring.deadline.ring_expires_at,
        expires_at: ring.deadline.expires_at,
        caller_device_id: "0".into(),
        coordinator_username: ring.coordinator.username.clone(),
        coordinator_identity_key: ring.coordinator.identity_key.clone(),
        coordinator_device_id: ring.coordinator.device_id.clone(),
        coordinator_reply_to_mailbox: ring.coordinator.reply_to_mailbox.clone(),
        resume: false,
        // What every offer this device build sends says about it (`SONA_GROUP_SHARE`).
        caps: client_core::groupshare::local_group_caps(),
    }
}

/// A group terminal from `from_key` for Alice's ring.
pub(crate) fn terminal(g: &Group, from_key: &str, reason: CallTerminalReason) -> InboundEvent {
    InboundEvent::GroupCallTerminalV2 {
        sender_identity_key: from_key.into(),
        group_id: g.group_id.clone(),
        call_instance_id: g.ring.call_instance.clone(),
        ring_id: g.ring.ring_id.clone(),
        reason,
        actor_device_id: "0".into(),
        coordinator_username: "alice".into(),
        coordinator_identity_key: g.alice_key.clone(),
        coordinator_device_id: "0".into(),
        expires_at: g.ring.deadline.expires_at,
    }
}

/// One member's device in the group, with its own stand-in relay.
pub(crate) struct Device {
    pub(crate) key: String,
    pub(crate) inner: Arc<Mutex<Session>>,
    pub(crate) client: Arc<Client>,
    pub(crate) asked: Asked,
}

pub(crate) fn device(g: &Group, username: &str, key: &str) -> Device {
    device_with(g, account(username), key)
}

/// A device whose account is `account` — and in the call as `key` (the account's own key
/// when the test needs real sealing, a chosen one when it needs a side of glare).
pub(crate) fn device_with(g: &Group, account: crypto_core::Account, key: &str) -> Device {
    device_knowing(g, account, key, |_| true)
}

/// [`device_with`], with only the members `knows` picks as contacts (the rest it knows
/// only as members of the group).
pub(crate) fn device_knowing(
    g: &Group,
    account: crypto_core::Account,
    key: &str,
    knows: impl Fn(&str) -> bool,
) -> Device {
    let (client, asked) = room_recorder();
    let mut s = Session::default();
    assert!(matches!(
        s.history.adopt_group_epoch(&g.epoch),
        client_core::GroupEpochOutcome::Created
    ));
    // Other members are contacts (unless `knows` says otherwise): their terminals are
    // attributed by name.
    for (username, member_key) in &g.members {
        if username.as_str() != account.account_id() && knows(username) {
            s.history.pin_contact(username, member_key, true);
        }
    }
    s.client = Some(client.clone());
    // Somewhere to persist to, as `call::store`'s tests do: a hang-up and the call-history
    // chips write the vault.
    s.data_dir = std::env::temp_dir().join(format!(
        "sona-joinrace-{}-{}",
        std::process::id(),
        random_call_id()
    ));
    std::fs::create_dir_all(&s.data_dir).unwrap();
    s.account = Some(account);
    Device {
        key: key.into(),
        inner: Arc::new(Mutex::new(s)),
        client,
        asked,
    }
}

impl Device {
    pub(crate) async fn deliver(&self, event: InboundEvent) {
        handle_group_call_offer(&self.inner, &self.client, event).await;
    }

    /// Rung by Alice.
    pub(crate) async fn rung(&self, g: &Group, alice_ticket: &Ticket) {
        self.deliver(offer(
            &g.group_id,
            &g.ring,
            "alice",
            &g.alice_key,
            alice_ticket,
        ))
        .await;
        assert!(self.inner.lock().await.group_incoming.is_some(), "rung");
    }

    /// Answered: what `group_call_accept_inner` leaves (its claim, which goes to a
    /// coordinator that is not here, aside). Returns the claim's nonce.
    pub(crate) async fn answered(&self) -> String {
        let nonce = random_call_id();
        let mut s = self.inner.lock().await;
        let offer = s.group_incoming.take().expect("ringing");
        let _ = s.calls().registry.transition(
            &offer.call_instance,
            &offer.ring_id,
            CallPhase::Claiming,
            now_secs(),
        );
        s.group_claiming = Some(PendingGroupClaim {
            offer,
            claim_nonce: nonce.clone(),
            answering_device_id: "0".into(),
            won: None,
            offers_out: false,
        });
        nonce
    }

    /// Named winner by the coordinator, as the winner branch applies it: from here
    /// `finish_group_call_accept` is joining the call, with the lock released.
    pub(crate) async fn won(&self, g: &Group, nonce: &str) {
        let won = mark_won(
            &mut *self.inner.lock().await,
            &g.group_id,
            &g.ring.call_instance,
            &g.ring.ring_id,
            nonce,
            "0",
        );
        assert!(won.is_some(), "the claim won");
    }

    /// `spawn_group_call` up to the audio: the mute the call will start with.
    pub(crate) async fn starting(
        &self,
        g: &Group,
        nonce: &str,
    ) -> Result<(GroupSetup, Mute), String> {
        let setup = GroupSetup::Join {
            claim_nonce: nonce.into(),
        };
        let mute = starting_mute(&*self.inner.lock().await, &g.ring.call_instance, &setup)?;
        Ok((setup, mute))
    }

    /// `spawn_group_call` after the audio: install the call. `tickets` are the ones this
    /// device minted per member as it announced itself (`send_offers_for_group`).
    pub(crate) async fn install(
        &self,
        g: &Group,
        (setup, mute): (GroupSetup, Mute),
        tickets: &HashMap<&str, Ticket>,
    ) -> (
        Result<HeldOffers, String>,
        tokio::sync::watch::Receiver<bool>,
    ) {
        let mut call = a_group_call(
            "ring",
            crate::call::switches::CallMedia::inert_over_mute(mute),
        );
        // As `spawn_group_call` takes them: what the ring, claim and join collected.
        call.peer_caps = crate::call::group_join::starting_caps(
            &*self.inner.lock().await,
            &g.ring.call_instance,
            &setup,
        );
        call.call_instance = g.ring.call_instance.clone();
        call.ring_id = g.ring.ring_id.clone();
        call.group_id = g.group_id.clone();
        call.coordinator = g.ring.coordinator.clone();
        call.deadline = g.ring.deadline;
        call.my_key = self.key.clone();
        call.my_tickets = tickets
            .iter()
            .map(|(username, t)| (username.to_string(), t.clone()))
            .collect();
        let (stop, stopped) = tokio::sync::watch::channel(false);
        call.stop = stop;
        let held = install_group_call(&mut *self.inner.lock().await, &self.client, call, &setup)
            .map(|installed| installed.offers);
        (held, stopped)
    }

    /// The rooms this device has asked to join, once `n` of them have been asked for (and
    /// a moment more, for any that should not have been).
    pub(crate) async fn rooms(&self, n: usize) -> Vec<String> {
        for _ in 0..100 {
            if self.asked.rooms.lock().unwrap().len() >= n {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
        let mut rooms = self.asked.rooms.lock().unwrap().clone();
        rooms.sort();
        rooms
    }
}

/// Each member mints one ticket per other member as it announces itself.
pub(crate) fn tickets(others: &[&'static str]) -> HashMap<&'static str, Ticket> {
    others.iter().map(|u| (*u, ticket())).collect()
}

pub(crate) fn sorted(mut rooms: Vec<String>) -> Vec<String> {
    rooms.sort();
    rooms
}

/// Nothing was rung on this thread: no `incoming` to the page, no native ring, no incoming
/// system call.
pub(crate) fn nothing_rang() {
    let seen = observed::take();
    assert!(
        seen.iter()
            .all(|what| !what.contains(r#""kind":"incoming""#)
                && !what.starts_with("show_ring")
                && !what.contains("incoming=true")),
        "rang again: {seen:?}"
    );
}

impl Device {
    /// In the call of `ring`, as `spawn_group_call` leaves it.
    pub(crate) async fn in_call(&self, g: &Group, ring: &Ring) {
        let mut call = a_group_call("ring", crate::call::switches::CallMedia::inert());
        call.call_instance = ring.call_instance.clone();
        call.ring_id = ring.ring_id.clone();
        call.group_id = g.group_id.clone();
        call.coordinator = ring.coordinator.clone();
        call.deadline = ring.deadline;
        call.my_key = self.key.clone();
        self.inner.lock().await.group_call = Some(call);
    }
}

impl Device {
    /// The envelopes this device has posted since the last call.
    pub(crate) fn take_posted(&self) -> Vec<serde_json::Value> {
        std::mem::take(&mut *self.asked.posted.lock().unwrap())
    }

    /// An envelope another device posted to this one, opened as the delivery loop opens it
    /// and handed to the offer handler.
    pub(crate) async fn receive(&self, envelope: serde_json::Value) {
        let frame = serde_json::json!({ "type": "message", "envelope": envelope }).to_string();
        let event = {
            let mut s = self.inner.lock().await;
            let account = s.account.as_mut().expect("unlocked");
            match client_core::decode_frame(&frame, account) {
                client_core::Decoded::Event { event, .. } => event,
                other => panic!("not delivered: {other:?}"),
            }
        };
        self.deliver(event).await;
    }
}

/// Alice's group with Bob and Dave as real accounts — for a test where one of them seals an
/// offer for the other for real. Which of them owns their pair is up to their keys.
pub(crate) struct Pair {
    pub(crate) g: Group,
    /// The pair's owner (the smaller key), holding a session to the other.
    pub(crate) owner: Device,
    pub(crate) owner_name: &'static str,
    pub(crate) peer: Device,
    pub(crate) peer_name: &'static str,
}

pub(crate) fn real_pair() -> Pair {
    let alice = account("alice");
    let (bob, dave) = (account("bob"), account("dave"));
    let (bob_key, dave_key) = (
        bob.ratchet_ref().identity_key(),
        dave.ratchet_ref().identity_key(),
    );
    let g = group_with(
        &alice,
        &[("bob", &bob_key), ("dave", &dave_key)],
        CALL_RING_TIMEOUT_SECS,
    );
    let ((mut owner, owner_name), (mut peer, peer_name)) = if bob_key < dave_key {
        ((bob, "bob"), (dave, "dave"))
    } else {
        ((dave, "dave"), (bob, "bob"))
    };
    let bundle = peer.ratchet().create_bundle();
    owner.ratchet().establish_outbound(&bundle).unwrap();
    let (owner_key, peer_key) = (
        owner.ratchet_ref().identity_key(),
        peer.ratchet_ref().identity_key(),
    );
    let owner = device_with(&g, owner, &owner_key);
    let peer = device_with(&g, peer, &peer_key);
    Pair {
        g,
        owner,
        owner_name,
        peer,
        peer_name,
    }
}

impl Device {
    /// Open an envelope as this device's delivery loop would: the event, or `None` when it
    /// is not for this device.
    pub(crate) async fn open(&self, envelope: &client_core::Envelope) -> Option<InboundEvent> {
        let envelope = serde_json::to_value(envelope).unwrap();
        let frame = serde_json::json!({ "type": "message", "envelope": envelope }).to_string();
        let mut s = self.inner.lock().await;
        let account = s.account.as_mut().expect("unlocked");
        match client_core::decode_frame(&frame, account) {
            client_core::Decoded::Event { event, .. } => Some(event),
            _ => None,
        }
    }

    /// The call controls this device has queued to send (its durable outbox).
    pub(crate) async fn controls(&self) -> Vec<client_core::Envelope> {
        let s = self.inner.lock().await;
        s.history.call_outbox_due(now_secs())
    }
}

/// [`offer`], stamped by its sender at `created_at` (its windows counted from there), and
/// silent (`resume`) or not.
pub(crate) fn offer_at(
    group_id: &str,
    ring: &Ring,
    from: &str,
    key: &str,
    ticket: &Ticket,
    created_at: u64,
    resume: bool,
) -> InboundEvent {
    let mut event = offer(group_id, ring, from, key, ticket);
    if let InboundEvent::GroupCallOfferedV2 {
        created_at: at,
        ring_expires_at,
        expires_at,
        resume: silent,
        ..
    } = &mut event
    {
        *at = created_at;
        *ring_expires_at = created_at + CALL_RING_TIMEOUT_SECS;
        *expires_at = created_at + CALL_SIGNAL_TTL_SECS;
        *silent = resume;
    }
    event
}
