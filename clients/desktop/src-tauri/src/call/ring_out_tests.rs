//! A call we placed, while it rings out (`ring_out`): the caller waits for as long as the callee
//! can answer, an unanswered ring ends at both ends with the right outcome on each, and a
//! ring-out whose room is gone stops the callee's ring.
//!
//! Real handlers and real sealing on both ends (`group_test_mesh::real_pair`): the pair's owner
//! (it holds the session to the other) rings the peer. The callee's rings are presented under
//! their own handles, and every one is ended on the test's thread before the test does.

use std::sync::atomic::Ordering::Relaxed;
use std::time::Duration;

use super::group_test_mesh::{real_pair, Device, Pair};
use super::ring_out::{
    join_giveup, ring_out_expired, spawn_ring_out_timer, tell_peer_never_joined,
    RING_ANSWER_GRACE_SECS,
};
use crate::*;
use client_core::callstate::{
    random_call_id, AnswerArbiter, AnswerClaim, CallTerminalReason, CALL_RING_TIMEOUT_SECS,
    CALL_SIGNAL_TTL_SECS,
};
use client_core::media::PEER_JOIN_GIVEUP;

/// A ring from the owner to the peer, as `call_start` leaves the caller (in its room, ringing
/// out) and the delivery loop leaves the callee (ringing, `ring_left` seconds of its window
/// left).
struct Ringing {
    pair: Pair,
    room: String,
    ring_expires_at: u64,
}

impl Ringing {
    fn caller(&self) -> &Device {
        &self.pair.owner
    }

    fn callee(&self) -> &Device {
        &self.pair.peer
    }
}

async fn ringing(ring_left: u64) -> Ringing {
    let pair = real_pair();
    let (caller, callee) = (&pair.owner, &pair.peer);
    let (instance, offer_id) = (random_call_id(), random_call_id());
    let ticket = client_core::call::CallTicket::mint();
    let created_at = now_secs() + ring_left - CALL_RING_TIMEOUT_SECS;
    let ring_expires_at = created_at + CALL_RING_TIMEOUT_SECS;
    let offer = {
        let mut s = caller.inner.lock().await;
        let device = s.history.self_device_id();
        let account = s.account.as_mut().unwrap();
        caller
            .client
            .prepare_call_offer_v2(
                account,
                &contact_for(pair.peer_name, &callee.key),
                &instance,
                &offer_id,
                &ticket.call_id,
                &ticket.key_b64,
                created_at,
                ring_expires_at,
                created_at + CALL_SIGNAL_TTL_SECS,
                &device,
                "",
            )
            .unwrap()
    };
    {
        let mut call = crate::call::system::tests::a_call(&random_call_id(), &ticket.call_id);
        call.call_instance_id = instance.clone();
        call.offer_id = offer_id.clone();
        call.peer_username = pair.peer_name.into();
        call.peer_key = callee.key.clone();
        call.peer_device_key = callee.key.clone();
        call.answer_arbiter = Some(AnswerArbiter::new(instance.clone(), offer_id.clone()));
        let mut s = caller.inner.lock().await;
        let _ = s.calls().registry.receive_offer(
            &instance,
            &offer_id,
            created_at,
            ring_expires_at,
            created_at,
            3600,
        );
        s.call = Some(call);
    }
    let event = callee
        .open(&offer)
        .await
        .expect("the callee opens the offer");
    handle_call_signal(&callee.inner, &callee.client, event).await;
    assert!(callee.inner.lock().await.incoming.is_some(), "rung");
    Ringing {
        pair,
        room: ticket.call_id,
        ring_expires_at,
    }
}

/// The call controls `from` has queued, opened by `to` and handed to its signal handler, as
/// the delivery loop would: the terminals among them.
async fn deliver_controls(from: &Device, to: &Device) -> Vec<CallTerminalReason> {
    let mut reasons = Vec::new();
    for envelope in from.controls().await {
        if let Some(event) = to.open(&envelope).await {
            if let InboundEvent::CallTerminalV2 { reason, .. } = &event {
                reasons.push(*reason);
            }
            handle_call_signal(&to.inner, &to.client, event).await;
        }
    }
    reasons
}

/// The call-history entries `at` has for `peer`.
async fn chips(at: &Device, peer: &Device) -> Vec<String> {
    let s = at.inner.lock().await;
    s.history
        .messages(&peer.key)
        .iter()
        .filter(|m| m.system && m.body.starts_with("📞"))
        .map(|m| m.body.clone())
        .collect()
}

/// A call placed waits in its room for as long as its callee can answer — the ring, then the
/// grace for an answer given at the last moment — and the ordinary wait for a winner after that.
/// It used to be the ordinary 20 s from the room join, 25 s short of the callee's ring.
#[test]
fn a_call_placed_waits_in_its_room_while_the_callee_can_answer() {
    let now = now_secs();
    let ring_expires_at = now + CALL_RING_TIMEOUT_SECS;
    let placed = Setup::Start { ring_expires_at };
    let wait = placed
        .join_giveup()
        .expect("a call placed waits for its ring");
    let ring_out = Duration::from_secs(CALL_RING_TIMEOUT_SECS + RING_ANSWER_GRACE_SECS);
    assert!(wait >= ring_out + PEER_JOIN_GIVEUP - Duration::from_secs(1));
    assert!(wait <= ring_out + PEER_JOIN_GIVEUP);
    // Counted from the offer, not from the room join: a setup that took 10 s leaves 10 s less.
    assert_eq!(
        join_giveup(ring_expires_at, now + 10),
        ring_out - Duration::from_secs(10) + PEER_JOIN_GIVEUP
    );
    // A setup that outlasted the ring still waits the ordinary time for a winner.
    assert_eq!(join_giveup(ring_expires_at, now + 600), PEER_JOIN_GIVEUP);
    // An answered call keeps the ordinary wait: its caller is in the room already.
    assert!(Setup::Answer { peer_resumes: true }.join_giveup().is_none());
    // A resume keeps its window.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(120);
    let resume = Setup::Resume(client_core::media::MediaToggles::default(), deadline);
    let wait = resume.join_giveup().expect("a resume waits for its window");
    assert!(wait > Duration::from_secs(118) && wait <= Duration::from_secs(120));
}

/// Nobody answers: the caller ends its ring-out, tells the device it rang, and that device —
/// whose own timer has not run yet (its clock behind the caller's) — stops ringing with a
/// missed call, not a bare "Call expired" and no entry.
#[tokio::test]
async fn an_unanswered_ring_ends_as_no_answer_here_and_a_missed_call_there() {
    let _device = crate::test_device::share().await;
    let r = ringing(CALL_RING_TIMEOUT_SECS).await;
    assert!(ring_out_expired(&r.caller().inner, &r.caller().client, &r.room).await);
    assert!(r.caller().inner.lock().await.call.is_none());
    assert_eq!(
        deliver_controls(r.caller(), r.callee()).await,
        vec![CallTerminalReason::Expired]
    );
    assert!(
        r.callee().inner.lock().await.incoming.is_none(),
        "still ringing"
    );
    assert_eq!(chips(r.caller(), r.callee()).await, ["📞 Unanswered call"]);
    assert_eq!(chips(r.callee(), r.caller()).await, ["📞 Missed call"]);
}

/// The ring-out ends when the callee's ring does, plus the grace — counted from the offer, not
/// from whenever the caller's room came up — and not before.
#[tokio::test]
async fn the_ring_out_ends_with_the_callees_ring_and_the_grace() {
    let _device = crate::test_device::share().await;
    let r = ringing(2).await;
    // The callee's own timer would end its ring on the engine's runtime, off this test's
    // thread: the ring is ended here first (what the callee does is not this test's subject).
    call_decline_inner(&r.callee().inner).await.unwrap();
    spawn_ring_out_timer(
        r.caller().inner.clone(),
        r.caller().client.clone(),
        r.room.clone(),
        r.ring_expires_at,
    );
    let ends_at = r.ring_expires_at + RING_ANSWER_GRACE_SECS;
    while now_secs() < ends_at {
        assert!(
            r.caller().inner.lock().await.call.is_some(),
            "the ring-out ended {} s before the callee's ring and the grace were over",
            ends_at - now_secs()
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let deadline = tokio::time::Instant::now() + Duration::from_millis(2500);
    while r.caller().inner.lock().await.call.is_some() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the ring-out outlived the grace"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(chips(r.caller(), r.callee()).await, ["📞 Unanswered call"]);
}

/// An answer taken in the ring's last moments: its winner is on its way into the room when the
/// ring-out runs out, and the call is not ended under it as unanswered. (The session's own wait
/// bounds a winner that never comes.)
#[tokio::test]
async fn a_ring_out_whose_answer_was_taken_is_not_ended_as_unanswered() {
    let _device = crate::test_device::share().await;
    let r = ringing(CALL_RING_TIMEOUT_SECS).await;
    {
        let mut s = r.caller().inner.lock().await;
        let call = s.call.as_mut().unwrap();
        let claim = AnswerClaim {
            call_instance_id: call.call_instance_id.clone(),
            offer_id: call.offer_id.clone(),
            claim_nonce: random_call_id(),
            answering_device_id: client_core::PRIMARY_DEVICE_ID.into(),
            reply_to_mailbox: "c".repeat(64),
        };
        let decision = call.answer_arbiter.as_mut().unwrap().claim(&claim);
        assert!(matches!(
            decision,
            client_core::callstate::ClaimDecision::Winner(_)
        ));
    }
    assert!(!ring_out_expired(&r.caller().inner, &r.caller().client, &r.room).await);
    assert!(r.caller().inner.lock().await.call.is_some());
    assert!(r.caller().controls().await.is_empty(), "told the callee");
    // Nor is a call whose callee is in the room.
    {
        let mut s = r.caller().inner.lock().await;
        let call = s.call.as_mut().unwrap();
        call.answer_arbiter = Some(AnswerArbiter::new(
            call.call_instance_id.clone(),
            call.offer_id.clone(),
        ));
        call.connected.store(true, Relaxed);
    }
    assert!(!ring_out_expired(&r.caller().inner, &r.caller().client, &r.room).await);
    assert!(r.caller().inner.lock().await.call.is_some());
    // (The callee's ring, ended here.)
    call_decline_inner(&r.callee().inner).await.unwrap();
}

/// The caller's session ended by itself while it rang — its room gone with the relay or the
/// network — and the callee is told: its ring stops rather than answering into a call that has
/// nobody in it. It used to ring on to its end, and an answer then waited a minute on
/// "connecting…" for a winner nobody would send.
#[tokio::test]
async fn a_ring_out_whose_room_is_gone_stops_the_callees_ring() {
    let _device = crate::test_device::share().await;
    let r = ringing(CALL_RING_TIMEOUT_SECS).await;
    {
        let mut s = r.caller().inner.lock().await;
        let call = s.call.take().unwrap();
        tell_peer_never_joined(&r.caller().client, &mut s, &call);
    }
    assert_eq!(
        deliver_controls(r.caller(), r.callee()).await,
        vec![CallTerminalReason::TransportError]
    );
    assert!(
        r.callee().inner.lock().await.incoming.is_none(),
        "still ringing"
    );
    // A ring nobody here answered: a missed call, as the ring's own end would have recorded.
    assert_eq!(chips(r.callee(), r.caller()).await, ["📞 Missed call"]);
}

/// The callee answers and wins, and then never comes into the room — its process killed while
/// "connecting…", its network gone — and cannot say so. The caller gives up on it the ordinary
/// 20 s after naming it, not at the ring's end and 20 s more, and tells it the call is over.
/// (The ring-out leaves an answered call alone: `a_ring_out_whose_answer_was_taken_…`.)
#[tokio::test]
async fn a_winner_that_never_comes_into_the_room_is_given_up_twenty_seconds_on() {
    let _device = crate::test_device::share().await;
    let r = ringing(CALL_RING_TIMEOUT_SECS).await;
    // The callee answers: its claim, as the delivery loop hands it to the caller.
    call_accept_inner(&r.callee().inner).await.unwrap();
    let mut claims = 0;
    for envelope in r.callee().controls().await {
        if let Some(event) = r.caller().open(&envelope).await {
            claims += usize::from(matches!(event, InboundEvent::CallAnswerClaimedV2 { .. }));
            handle_call_signal(&r.caller().inner, &r.caller().client, event).await;
        }
    }
    assert_eq!(claims, 1);
    let named = tokio::time::Instant::now();
    {
        let s = r.caller().inner.lock().await;
        let call = s.call.as_ref().expect("the caller's call");
        let arbiter = call.answer_arbiter.as_ref().unwrap();
        assert!(arbiter.winner().is_some(), "the claim was not taken");
    }
    // The winner never arrives in the room (it is not delivered; the callee waits in
    // `claiming`). Not given up before the ordinary wait is over…
    while named.elapsed() < PEER_JOIN_GIVEUP - Duration::from_millis(500) {
        assert!(
            r.caller().inner.lock().await.call.is_some(),
            "given up {:?} after the win",
            named.elapsed()
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    // …and given up just after it.
    while r.caller().inner.lock().await.call.is_some() {
        assert!(
            named.elapsed() < PEER_JOIN_GIVEUP + Duration::from_secs(2),
            "still waiting for the winner {:?} after the win",
            named.elapsed()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // The callee is told, and stops waiting for its winner (which is lost: only the terminal
    // is handed over).
    let mut told = Vec::new();
    for envelope in r.caller().controls().await {
        if let Some(event) = r.callee().open(&envelope).await {
            if let InboundEvent::CallTerminalV2 { reason, .. } = &event {
                told.push(*reason);
                handle_call_signal(&r.callee().inner, &r.callee().client, event).await;
            }
        }
    }
    assert_eq!(told, vec![CallTerminalReason::TransportError]);
    assert!(r.callee().inner.lock().await.claiming.is_none());
}

/// The callee's side of the same: it won, its session ended before the caller was in the room,
/// and the caller — ringing back, waiting for its winner — is told.
#[tokio::test]
async fn an_answer_whose_room_never_assembled_ends_the_callers_wait() {
    let _device = crate::test_device::share().await;
    let r = ringing(CALL_RING_TIMEOUT_SECS).await;
    // The callee's call as `spawn_call` installs it for an answer.
    let callee_call = {
        let mut s = r.callee().inner.lock().await;
        let offer = s.incoming.take().unwrap();
        eng().cancel_ring(&offer.ring_handle, "");
        let mut call = crate::call::system::tests::a_call(&offer.ring_handle, &offer.call_id);
        call.call_instance_id = offer.call_instance_id.clone();
        call.offer_id = offer.offer_id.clone();
        call.peer_username = r.pair.owner_name.into();
        call.peer_key = offer.peer_key.clone();
        call.peer_device_key = offer.peer_key.clone();
        call.peer_reply_to_mailbox = offer.caller_reply_to_mailbox.clone();
        call.caller = false;
        call
    };
    {
        let mut s = r.callee().inner.lock().await;
        tell_peer_never_joined(&r.callee().client, &mut s, &callee_call);
    }
    assert_eq!(
        deliver_controls(r.callee(), r.caller()).await,
        vec![CallTerminalReason::TransportError]
    );
    assert!(
        r.caller().inner.lock().await.call.is_none(),
        "still ringing back"
    );
}

/// The caller hangs up while it rings (at 25 s, say — the call is still there to hang up now):
/// the callee's ring stops, as a missed call.
#[tokio::test]
async fn a_caller_hanging_up_while_it_rings_stops_the_callees_ring() {
    let _device = crate::test_device::share().await;
    let r = ringing(CALL_RING_TIMEOUT_SECS - 25).await;
    call_hangup_inner(&r.caller().inner).await.unwrap();
    assert_eq!(
        deliver_controls(r.caller(), r.callee()).await,
        vec![CallTerminalReason::CallerCancelled]
    );
    assert!(
        r.callee().inner.lock().await.incoming.is_none(),
        "still ringing"
    );
    assert_eq!(chips(r.callee(), r.caller()).await, ["📞 Missed call"]);
}
