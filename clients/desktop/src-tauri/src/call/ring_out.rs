//! A call this device placed, while it rings out: how long it waits for an answer, and what
//! ends it when none comes.
//!
//! The callee rings until the offer's `ring_expires_at` — [`CALL_RING_TIMEOUT_SECS`] from the
//! moment the offer was made, in the relay's time, however late the ring itself started (a
//! phone woken by a push may start ringing many seconds in, and rings for what is left) — and
//! may answer at any moment of that. Its answer is a claim that still has to reach this
//! device. So the caller holds the call until the same deadline plus
//! [`RING_ANSWER_GRACE_SECS`], takes any claim that arrives by then, and ends the call as
//! unanswered only if none did — with an `expired` terminal to every device it rang, so one
//! still ringing (its clock behind, or its own timer late) stops there and then, as a missed
//! call.
//!
//! It used to end at 20 s, by itself and in silence. The media session's
//! [`client_core::media::PEER_JOIN_GIVEUP`] was written for a session that starts after the
//! answer, as the callee's does; the caller's starts as the offers go out, so a ringing caller
//! gave up ("the peer never joined the call room") 25 s before the callee stopped ringing,
//! telling it nothing, and a callee who answered after that answered a call that was gone
//! (and then sat on "connecting…" until its claim expired, a minute on).
//!
//! [`CALL_RING_TIMEOUT_SECS`]: client_core::callstate::CALL_RING_TIMEOUT_SECS

use std::sync::atomic::Ordering::Relaxed;
use std::time::Duration;

use client_core::callstate::CallTerminalReason;

use crate::*;

/// How long past the callee's ring window the caller still takes an answer: a claim sent at
/// the window's last moment crossing the relay, and the two devices' readings of the relay's
/// clock disagreeing by a second or so. (Before this it was whatever the caller's own call
/// setup had taken — the ring timer started after the room join — 1–3 s on most calls.)
pub(crate) const RING_ANSWER_GRACE_SECS: u64 = 3;

/// When a call placed with this ring window stops waiting for an answer (local seconds).
pub(crate) fn ring_out_ends_at(ring_expires_at: u64) -> u64 {
    ring_expires_at.saturating_add(RING_ANSWER_GRACE_SECS)
}

/// How long the media session of a call placed with this ring window waits in its room for the
/// callee, counted from `now`: until the ring-out ends, then
/// [`client_core::media::PEER_JOIN_GIVEUP`] more — the time a winner named at the last moment
/// has to join, and the bound on one that never does (the ring-out leaves an answered call to
/// it: [`ring_out_expired`]).
pub(crate) fn join_giveup(ring_expires_at: u64, now: u64) -> Duration {
    Duration::from_secs(ring_out_ends_at(ring_expires_at).saturating_sub(now))
        + client_core::media::PEER_JOIN_GIVEUP
}

/// End the ring-out of the call in `call_id`'s room when its time is up, if nobody answered
/// ([`ring_out_expired`]).
pub(crate) fn spawn_ring_out_timer(
    inner: Arc<Mutex<Session>>,
    client: Arc<Client>,
    call_id: String,
    ring_expires_at: u64,
) {
    eng().spawn(async move {
        let left = ring_out_ends_at(ring_expires_at).saturating_sub(now_secs());
        tokio::time::sleep(Duration::from_secs(left)).await;
        ring_out_expired(&inner, &client, &call_id).await;
    });
}

/// Nobody picked up: end the call placed in `call_id`'s room, and tell every device it rang.
///
/// Not a call whose callee is in the room, and not one whose answer has been taken — its
/// winner is on its way into the room, and an answer given in the ring's last moments arrives
/// at about the time this runs; the session's own wait ([`join_giveup`]) bounds a winner that
/// never comes, and a winner that cannot bring the call up says so itself. `true` if it ended
/// the call.
pub(crate) async fn ring_out_expired(
    inner: &Arc<Mutex<Session>>,
    client: &Arc<Client>,
    call_id: &str,
) -> bool {
    let mut s = inner.lock().await;
    let Some(call) = s.call.take_if(|c| {
        c.call_id == call_id
            && !c.connected.load(Relaxed)
            && c.answer_arbiter
                .as_ref()
                .is_none_or(|arbiter| arbiter.winner().is_none())
    }) else {
        return false;
    };
    let _ = call.stop.send(true);
    // Nobody picked up: the platform's log should say so.
    eng().end_system_call(&call.ring_handle, telecom::cause::MISSED);
    send_call_terminal_everywhere(
        client,
        &mut s,
        &call.peer_username,
        &call.peer_key,
        &call.call_instance_id,
        &call.offer_id,
        CallTerminalReason::Expired,
    );
    log_call_end(&mut s, &call.peer_key, true, &call.clock);
    eng().emit("call", serde_json::json!({ "kind": "no_answer" }));
    true
}

/// The answer to the call placed in `call_id`'s room was taken: its winner has
/// [`client_core::media::PEER_JOIN_GIVEUP`] from now to bring its call into the room
/// ([`winner_never_joined`]). Its own setup gives up within `CALL_SETUP_GIVEUP` and says so;
/// this is for a winner that cannot say anything — its process killed while "connecting…",
/// its vault locked while it joined, its network gone, or the winner itself lost — which the
/// ring-out leaves alone and the session's own wait would otherwise hold until the ring's end
/// and 20 s more.
pub(crate) fn spawn_winner_join_timer(
    inner: Arc<Mutex<Session>>,
    client: Arc<Client>,
    call_id: String,
) {
    eng().spawn(async move {
        tokio::time::sleep(client_core::media::PEER_JOIN_GIVEUP).await;
        winner_never_joined(&inner, &client, &call_id).await;
    });
}

/// The winner of the call placed in `call_id`'s room has not come into the room: the call is
/// over, as when the session gives up on a peer that never joined — the peer told, the system
/// call ended, "Call ended". `true` if it ended the call.
pub(crate) async fn winner_never_joined(
    inner: &Arc<Mutex<Session>>,
    client: &Arc<Client>,
    call_id: &str,
) -> bool {
    let mut s = inner.lock().await;
    let Some(call) = s
        .call
        .take_if(|c| c.call_id == call_id && c.caller && !c.connected.load(Relaxed))
    else {
        return false;
    };
    let _ = call.stop.send(true);
    tell_peer_never_joined(client, &mut s, &call);
    eng().end_system_call(&call.ring_handle, telecom::cause::REMOTE);
    log_call_end(&mut s, &call.peer_key, true, &call.clock);
    eng().emit("call", serde_json::json!({ "kind": "ended" }));
    true
}

/// A media session that ended by itself before the peer ever joined its room — the room gone
/// with the relay or the network, or the wait for the peer given up — on a call that is not a
/// resume: the call is over, and the peer is told (`transport_error`), so a callee still
/// ringing stops ringing and a caller still waiting for its winner stops waiting, instead of
/// either answering or waiting on a call that can no longer connect.
///
/// A session ended on purpose — a hang-up, a terminal, the ring running out, busy — took the
/// call out of the session first and never reaches the code that calls this.
pub(crate) fn tell_peer_never_joined(client: &Arc<Client>, s: &mut Session, call: &CallCtl) {
    let reason = CallTerminalReason::TransportError;
    crate::diag!(
        "[call] media session ended before the peer joined its room — telling the peer the \
         call is over ({reason:?})"
    );
    record_call_terminal(s, &call.call_instance_id, &call.offer_id, reason);
    // The caller tells every device it rang, the callee the device that called.
    tell_peer(client, s, &EndedCall::of_call(call), reason);
}
