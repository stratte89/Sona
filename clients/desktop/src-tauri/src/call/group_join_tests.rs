//! The join window — a group call this device answered and won, being joined — through
//! the real offer and terminal handlers, the real claim, win and install steps, and the
//! real leg setup, against a stand-in relay that writes down which call room each device
//! asks to join.
//!
//! What is not run is what needs a sound device: `spawn_group_call` opens the audio and
//! starts the media engine between `starting_mute` and `install_group_call`, and these tests
//! call those two in the same order around the gap. The coordinator's side (the claim it
//! receives, the winner it sends) is played by applying the winner as the winner branch
//! does (`mark_won`).
//!
//! Keys put each pair on a known side of glare (the smaller key owns the pair's room):
//! Bob owns his pair with Carol, Dave owns his pair with Bob.

use std::collections::HashMap;
use std::time::Duration;

use super::group_join::{join_held_offers, spawn_claim_timeout, JOIN_ENDED};
use super::group_signal::handle_group_answer_signal;
use super::group_test_mesh::Group;
use super::group_test_mesh::*;
use crate::engine::observed;
use crate::*;
use client_core::callstate::{
    CallPhase, CallTerminalReason, TransitionDecision, CALL_RING_TIMEOUT_SECS,
};

/// The reproducer, from the report of 2026-12-05: an offer from a member who joined at the
/// same moment lands while this device is joining. It used to fall through to a fresh ring
/// — the device rang again for the call it was joining, and the ticket went into that ring.
#[tokio::test]
async fn an_offer_in_the_join_window_does_not_ring_again() {
    let _device = crate::test_device::share().await;
    let g = group(CALL_RING_TIMEOUT_SECS);
    let bob = device(&g, "bob", BOB);
    bob.rung(&g, &ticket()).await;
    let nonce = bob.answered().await;
    bob.won(&g, &nonce).await;
    observed::take();
    let carols = ticket();
    bob.deliver(offer(&g.group_id, &g.ring, "carol", CAROL, &carols))
        .await;
    let s = bob.inner.lock().await;
    assert!(
        s.group_incoming.is_none(),
        "rang again for the call it is joining"
    );
    nothing_rang();
    let joining = s.group_claiming.as_ref().expect("still joining");
    assert!(joining.won.is_some());
    assert_eq!(
        joining.offer.offers.get(CAROL).map(|(_, room, _)| room),
        Some(&carols.0),
        "held for the call being joined"
    );
}

/// (a, b, d) Two members join at the same moment, each offering its leg into the other's
/// join window, and a third offers into one of them. Nothing rings; each call, once
/// installed, holds every ticket that came in; and every pair is joined in its owner's
/// room from both ends — Bob–Carol in Bob's (he owns it), Bob–Dave in Dave's — while the
/// glare loser's ticket is never used.
#[tokio::test]
async fn members_joining_at_once_get_their_pair_leg_whoever_owns_it() {
    let _device = crate::test_device::share().await;
    let g = group(CALL_RING_TIMEOUT_SECS);
    let (bob, carol) = (device(&g, "bob", BOB), device(&g, "carol", CAROL));
    let (alice_bob, alice_carol) = (ticket(), ticket());
    bob.rung(&g, &alice_bob).await;
    carol.rung(&g, &alice_carol).await;
    let (bob_nonce, carol_nonce) = (bob.answered().await, carol.answered().await);
    bob.won(&g, &bob_nonce).await;
    carol.won(&g, &carol_nonce).await;
    let bobs = tickets(&["alice", "carol", "dave"]);
    let carols = tickets(&["alice", "bob", "dave"]);
    let dave_bob = ticket();
    observed::take();
    // Both in their join windows at once; Dave's offer into Bob's too.
    carol
        .deliver(offer(&g.group_id, &g.ring, "bob", BOB, &bobs["carol"]))
        .await;
    bob.deliver(offer(&g.group_id, &g.ring, "carol", CAROL, &carols["bob"]))
        .await;
    bob.deliver(offer(&g.group_id, &g.ring, "dave", DAVE, &dave_bob))
        .await;
    for d in [&bob, &carol] {
        assert!(d.inner.lock().await.group_incoming.is_none());
    }
    nothing_rang();

    let bob_start = bob.starting(&g, &bob_nonce).await.unwrap();
    let (held, _) = bob.install(&g, bob_start, &bobs).await;
    let held = held.unwrap();
    for key in [CAROL, DAVE, g.alice_key.as_str()] {
        assert!(held.contains_key(key), "{key} not held for Bob's call");
    }
    join_held_offers(&bob.inner, &bob.client, &g.ring.call_instance, held);
    let carol_start = carol.starting(&g, &carol_nonce).await.unwrap();
    let (held, _) = carol.install(&g, carol_start, &carols).await;
    let held = held.unwrap();
    assert!(
        held.contains_key(BOB),
        "Bob's offer not held for Carol's call"
    );
    join_held_offers(&carol.inner, &carol.client, &g.ring.call_instance, held);
    // Every member who offered is known by what it advertised, whichever side of glare
    // its ticket fell on and whichever step of the join it reached us in.
    let mine = client_core::groupshare::local_group_caps();
    for (d, of) in [
        (&bob, vec![CAROL, DAVE, g.alice_key.as_str()]),
        (&carol, vec![BOB, g.alice_key.as_str()]),
    ] {
        let s = d.inner.lock().await;
        let caps = &s.group_call.as_ref().unwrap().peer_caps;
        for key in of {
            assert_eq!(caps.get(key).as_ref(), Some(&mine), "{key}");
        }
    }

    // The pair with Alice is in whichever room glare picks for it.
    let alice_room = |me: &str, mine: &HashMap<&str, Ticket>, alices: &Ticket| {
        if me < g.alice_key.as_str() {
            mine["alice"].0.clone()
        } else {
            alices.0.clone()
        }
    };
    let bob_carol = bobs["carol"].0.clone();
    assert_eq!(
        bob.rooms(3).await,
        sorted(vec![
            bob_carol.clone(),
            dave_bob.0.clone(),
            alice_room(BOB, &bobs, &alice_bob),
        ]),
        "Bob joins his room with Carol, Dave's with him, and his pair's with Alice"
    );
    assert_eq!(
        carol.rooms(2).await,
        sorted(vec![bob_carol, alice_room(CAROL, &carols, &alice_carol)]),
        "Carol joins Bob's room — the one he is in"
    );
    assert!(!bob.asked.rooms.lock().unwrap().contains(&carols["bob"].0));
}

/// (d) An offer reaches the call whatever step of joining it lands in: while ringing, while
/// the claim waits for the coordinator, while joining, or once the call is up. Dave owns
/// his pair with Bob, so Bob's leg to him exists only if Dave's ticket reached the call.
#[tokio::test]
async fn an_offer_reaches_the_call_at_every_step_of_joining_it() {
    let _device = crate::test_device::share().await;
    for when in ["ringing", "claiming", "joining", "installed"] {
        let g = group(CALL_RING_TIMEOUT_SECS);
        let bob = device(&g, "bob", BOB);
        let daves = ticket();
        let dave = || offer(&g.group_id, &g.ring, "dave", DAVE, &daves);
        bob.rung(&g, &ticket()).await;
        if when == "ringing" {
            bob.deliver(dave()).await;
        }
        let nonce = bob.answered().await;
        if when == "claiming" {
            bob.deliver(dave()).await;
        }
        bob.won(&g, &nonce).await;
        if when == "joining" {
            bob.deliver(dave()).await;
        }
        let start = bob.starting(&g, &nonce).await.unwrap();
        let (held, _) = bob.install(&g, start, &HashMap::new()).await;
        join_held_offers(
            &bob.inner,
            &bob.client,
            &g.ring.call_instance,
            held.unwrap(),
        );
        if when == "installed" {
            bob.deliver(dave()).await;
        }
        assert!(
            bob.rooms(1).await.contains(&daves.0),
            "{when}: Bob never joined Dave's room"
        );
        assert!(bob.inner.lock().await.group_incoming.is_none(), "{when}");
    }
}

/// (c) The ring this device answered runs out after the call is joined. A second ring for
/// the same call used to be armed by the offer in the window, and its expiry wrote
/// `Expired` onto the live call: the next leg to connect then found the call terminal and
/// ended it. Nothing writes a terminal onto it now, and the step the next connecting leg
/// takes (`transition` to `Active`) goes through.
#[tokio::test]
async fn the_ring_running_out_later_cannot_end_the_joined_call() {
    let _device = crate::test_device::share().await;
    let mut g = group(CALL_RING_TIMEOUT_SECS);
    let bob = device(&g, "bob", BOB);
    // A ring whose window closes in three seconds.
    g.ring = ring_by("alice", &g.alice_key, 3);
    bob.rung(&g, &ticket()).await;
    let nonce = bob.answered().await;
    bob.won(&g, &nonce).await;
    bob.deliver(offer(&g.group_id, &g.ring, "carol", CAROL, &ticket()))
        .await;
    let start = bob.starting(&g, &nonce).await.unwrap();
    let (held, _) = bob.install(&g, start, &HashMap::new()).await;
    assert!(held.is_ok());
    // The ring's own expiry timer (armed by Bob's first ring, and the one a second ring used
    // to arm) is the product's, on the real clock. What this asserts is that it changes
    // nothing — a check that can only miss a fault under load, never fail falsely — so it
    // waits for the clock itself to pass the ring's end, not for a guessed delay.
    while now_secs() <= g.ring.deadline.ring_expires_at + 1 {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let mut s = bob.inner.lock().await;
    assert!(s.group_call.is_some(), "the call came down");
    assert!(s.group_incoming.is_none());
    assert_eq!(
        s.call_store.registry.terminal_reason(&g.ring.call_instance),
        None,
        "a terminal was written onto the live call"
    );
    assert_eq!(
        s.calls().registry.transition(
            &g.ring.call_instance,
            &g.ring.ring_id,
            CallPhase::Active,
            now_secs()
        ),
        TransitionDecision::Applied,
        "the next leg to connect would end the call"
    );
}

/// (e) A different call ringing while this one is being joined meets a busy device — the
/// treatment any call in progress gives it — and leaves the join as it was. (It used to
/// find the account free in the window, and ring.)
#[tokio::test]
async fn another_call_ringing_during_the_join_meets_a_busy_device() {
    let _device = crate::test_device::share().await;
    let g = group(CALL_RING_TIMEOUT_SECS);
    let bob = device(&g, "bob", BOB);
    bob.rung(&g, &ticket()).await;
    let nonce = bob.answered().await;
    bob.won(&g, &nonce).await;
    assert!(
        !call_slot_free(&*bob.inner.lock().await),
        "a 1:1 ring would not be busy"
    );
    observed::take();
    let carols_call = ring_by("carol", CAROL, CALL_RING_TIMEOUT_SECS);
    bob.deliver(offer(&g.group_id, &carols_call, "carol", CAROL, &ticket()))
        .await;
    nothing_rang();
    let s = bob.inner.lock().await;
    assert!(s.group_incoming.is_none());
    let joining = s.group_claiming.as_ref().unwrap();
    assert!(joining.won.is_some() && joining.offer.call_instance == g.ring.call_instance);
    assert_eq!(joining.offer.offers.len(), 1, "only Alice's ticket");
}

/// (f) Ending the call while it is being joined wins, at any moment of the join: the
/// in-call hang-up, the vault locking, the coordinator ending the call for everyone. Its
/// system call comes down, the account is free again, and the call that was coming up is
/// refused installation and its engine stopped — it never comes up over the end.
#[tokio::test]
async fn ending_the_call_while_it_is_joined_wins() {
    let _device = crate::test_device::share().await;
    for how in ["hang-up", "lock", "coordinator"] {
        let g = group(CALL_RING_TIMEOUT_SECS);
        let bob = device(&g, "bob", BOB);
        bob.rung(&g, &ticket()).await;
        let ring_handle = bob
            .inner
            .lock()
            .await
            .group_incoming
            .as_ref()
            .unwrap()
            .ring_handle
            .clone();
        assert!(eng().system_calls().contains(&ring_handle));
        let nonce = bob.answered().await;
        bob.won(&g, &nonce).await;
        // The join is opening the audio when the end comes.
        let start = bob.starting(&g, &nonce).await.unwrap();
        match how {
            "hang-up" => {
                let _ = group_call_hangup_inner(&bob.inner).await;
            }
            "lock" => do_lock(&bob.inner).await,
            _ => {
                let end = terminal(&g, &g.alice_key, CallTerminalReason::CallerCancelled);
                handle_group_answer_signal(&bob.inner, &bob.client, end).await;
            }
        }
        {
            let s = bob.inner.lock().await;
            assert!(s.group_claiming.is_none(), "{how}: the join is still there");
            assert!(call_slot_free(&s), "{how}: the account is still busy");
        }
        assert!(
            !eng().system_calls().contains(&ring_handle),
            "{how}: the system call outlived the call"
        );
        let (installed, stopped) = bob.install(&g, start, &HashMap::new()).await;
        assert!(installed.is_err(), "{how}: installed over the end");
        assert!(*stopped.borrow(), "{how}: the engine was left running");
        assert!(bob.inner.lock().await.group_call.is_none(), "{how}");
        // A join that had not reached the audio yet stops before opening it.
        assert_eq!(
            bob.starting(&g, &nonce).await.err().as_deref(),
            Some(JOIN_ENDED),
            "{how}"
        );
    }
}

/// What does not end the join leaves it alone: a repeated winner (they are delivered at
/// least once), a winner naming another of our devices, and the claim's own deadline
/// passing. A member who declines meanwhile is simply not joined. (A claim that never won
/// still ends at its deadline.)
#[tokio::test]
async fn what_does_not_end_the_join_leaves_it_alone() {
    let _device = crate::test_device::share().await;
    let g = group(CALL_RING_TIMEOUT_SECS);
    let bob = device(&g, "bob", BOB);
    bob.rung(&g, &ticket()).await;
    let nonce = bob.answered().await;
    bob.won(&g, &nonce).await;
    for winner_device in ["0".to_string(), "e".repeat(32)] {
        let winner = InboundEvent::GroupCallWinnerV2 {
            sender_identity_key: g.alice_key.clone(),
            group_id: g.group_id.clone(),
            call_instance_id: g.ring.call_instance.clone(),
            ring_id: g.ring.ring_id.clone(),
            claim_nonce: nonce.clone(),
            winner_device_id: winner_device,
            expires_at: g.ring.deadline.expires_at,
        };
        handle_group_answer_signal(&bob.inner, &bob.client, winner).await;
    }
    // Carol offered, then declined: not a leg to join.
    bob.deliver(offer(&g.group_id, &g.ring, "carol", CAROL, &ticket()))
        .await;
    let declined = terminal(&g, CAROL, CallTerminalReason::DeclinedHere);
    handle_group_answer_signal(&bob.inner, &bob.client, declined).await;
    // The claim's deadline, already due (a deadline is a time given to the timer, so no
    // waiting for one to come round): it fires for Bob's won claim, and for a claim on
    // another device that never won — which it ends, as before. Waiting for *that* proves
    // the timers ran; only then is Bob's claim looked at.
    let other = device(&g, "bob", BOB);
    other.rung(&g, &ticket()).await;
    let waiting = other.answered().await;
    let due = now_secs();
    spawn_claim_timeout(&bob.inner, g.ring.call_instance.clone(), nonce.clone(), due);
    spawn_claim_timeout(&other.inner, g.ring.call_instance.clone(), waiting, due);
    let mut ended = false;
    for _ in 0..200 {
        if other.inner.lock().await.group_claiming.is_none() {
            ended = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(ended, "a claim that never won outlived its deadline");
    let start = bob.starting(&g, &nonce).await.expect("the join was ended");
    let (held, _) = bob.install(&g, start, &HashMap::new()).await;
    let held = held.expect("not installed");
    assert!(!held.contains_key(CAROL), "Carol declined");
    assert_eq!(held.len(), 1, "Alice's ticket");
}

// ── A member on a linked device ─────────────────────────────────────────────────────────

/// Carol's linked desktop: the device that answered, so the one in the call.
const CAROL_DESKTOP: &str = "z-key-carol-desktop";
const CAROL_DESKTOP_ID: &str = "c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0";

impl Device {
    /// Carol's verified roster: her phone (her account's key) and her desktop.
    async fn knows_carols_devices(&self) {
        let devices = [("0", CAROL), (CAROL_DESKTOP_ID, CAROL_DESKTOP)]
            .map(|(device_id, key)| client_core::history::RosterDevice {
                device_id: device_id.into(),
                identity_key: key.into(),
                signing_key: String::new(),
            })
            .to_vec();
        let mut s = self.inner.lock().await;
        s.history.pin_roster("carol", 1, 1, CAROL, devices).unwrap();
    }
}

/// A group terminal for `ring` from a device of `from` (its key and device id).
fn terminal_from(
    g: &Group,
    ring: &Ring,
    key: &str,
    device_id: &str,
    reason: CallTerminalReason,
) -> InboundEvent {
    InboundEvent::GroupCallTerminalV2 {
        sender_identity_key: key.into(),
        group_id: g.group_id.clone(),
        call_instance_id: ring.call_instance.clone(),
        ring_id: ring.ring_id.clone(),
        reason,
        actor_device_id: device_id.into(),
        coordinator_username: ring.coordinator.username.clone(),
        coordinator_identity_key: ring.coordinator.identity_key.clone(),
        coordinator_device_id: ring.coordinator.device_id.clone(),
        expires_at: ring.deadline.expires_at,
    }
}

/// A member in the call on a linked device is known to it by that device's key, which no
/// contact is pinned under: the call has to name them through their verified roster. Their
/// leave counts (they are not re-offered a leg after hanging up), and, when that device rang
/// the call, its end ends the call here.
#[tokio::test]
async fn a_member_on_a_linked_device_is_known_by_name() {
    let g = group(CALL_RING_TIMEOUT_SECS);
    let bob = device(&g, "bob", BOB);
    bob.knows_carols_devices().await;
    {
        let s = bob.inner.lock().await;
        assert_eq!(
            s.history.username_for_peer(CAROL_DESKTOP),
            None,
            "the premise"
        );
    }
    // Carol leaves Alice's call from her desktop.
    bob.in_call(&g, &g.ring).await;
    let leave = terminal_from(
        &g,
        &g.ring,
        CAROL_DESKTOP,
        CAROL_DESKTOP_ID,
        CallTerminalReason::DeclinedHere,
    );
    handle_group_answer_signal(&bob.inner, &bob.client, leave).await;
    {
        let s = bob.inner.lock().await;
        let call = s
            .group_call
            .as_ref()
            .expect("a member leaving ends nothing else");
        assert!(
            call.departed.contains("carol"),
            "her leave was ignored: she would be re-offered a leg"
        );
    }
    // Carol rang a call from her desktop and ends it: it ends here too.
    let mailboxes = Client::new("http://127.0.0.1:1", "ws://127.0.0.1:1/v1/ws", "");
    let mut carols = ring_by("carol", CAROL_DESKTOP, CALL_RING_TIMEOUT_SECS);
    carols.coordinator.device_id = CAROL_DESKTOP_ID.into();
    carols.coordinator.reply_to_mailbox =
        mailboxes.device_mailbox("carol", CAROL_DESKTOP_ID).unwrap();
    bob.in_call(&g, &carols).await;
    let end = terminal_from(
        &g,
        &carols,
        CAROL_DESKTOP,
        CAROL_DESKTOP_ID,
        CallTerminalReason::CallerCancelled,
    );
    handle_group_answer_signal(&bob.inner, &bob.client, end).await;
    assert!(
        bob.inner.lock().await.group_call.is_none(),
        "the coordinator's end was ignored: the call went on"
    );
}
