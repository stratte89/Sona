//! A group ring with nobody left to join.
//!
//! Every offer a ringing device holds says its sender is in the call (the starter's ring,
//! and each member's as it joins), and each member's leave withdraws its offer
//! (`group_signal`). The starter's hang-up stops every ring only while nobody else is in the
//! call (`group_leave`); once others are, she leaves like them — so when the last of them
//! left, rings went on to their end, and a member who answered then joined an empty call and
//! waited in it until the ring's signal ran out ("Unanswered group call"). A device can tell
//! by itself: when the leave of the last member whose offer it holds lands, nobody it knows
//! of is in the call. After [`GRACE`] — for an offer still on its way, as a member's is in the
//! moment after it answered — with still no offer held, the ring stops and is recorded as
//! missed; nothing is left to join (`group_seen::ring_over`). An answer still waiting for its
//! winner ends the same way, and the starter's device, which may still be naming winners for
//! the ring, is told.
//!
//! Nothing new on the wire: every leave was already sent to every member, ringing or not
//! (`group_control::send_group_call_terminal_everywhere`). The starter's own offer stays
//! while she is in the call, so a ring she is still waiting in goes on. Devices on 0.1.70
//! and before keep ringing as they did.

use std::time::Duration;

use client_core::callstate::CallTerminalReason;

use crate::*;

/// How long a ring with no offer left waits for one on its way before it stops.
pub(crate) const GRACE: Duration = Duration::from_secs(5);

/// The leave of a member took the last offer out of our ring (or our answer still waiting
/// for its winner) of `call_instance`: look again after [`GRACE`]. On the runtime the
/// terminal is handled on (the engine's, from the delivery loop).
pub(crate) fn arm(
    inner: &Arc<Mutex<Session>>,
    client: &Arc<Client>,
    call_instance: &str,
    ring_id: &str,
) {
    let (inner, client) = (inner.clone(), client.clone());
    let (call_instance, ring_id) = (call_instance.to_string(), ring_id.to_string());
    tokio::spawn(async move {
        tokio::time::sleep(GRACE).await;
        nobody_left(&mut *inner.lock().await, &client, &call_instance, &ring_id);
    });
}

/// Our ring, or our answer still waiting for its winner, of `call_instance` holds no offer:
/// it ends here. `true` if it did.
pub(crate) fn nobody_left(
    s: &mut Session,
    client: &Arc<Client>,
    call_instance: &str,
    ring_id: &str,
) -> bool {
    let empty = |o: &PendingGroupOffer| {
        o.call_instance == call_instance && o.ring_id == ring_id && o.offers.is_empty()
    };
    if let Some(offer) = s.group_incoming.take_if(|o| empty(o)) {
        crate::diag!(
            "[group] call {}: everyone who was in it has left — the ring stops",
            short(call_instance)
        );
        let name = ring_title(s, &offer.group_name);
        eng().cancel_ring(&offer.ring_handle, &name);
        let _ = record_call_terminal(s, call_instance, ring_id, CallTerminalReason::Expired);
        super::group_seen::ring_over(s, &offer, false);
        log_group_call_event(
            s,
            &offer.group_id,
            &format!("📞 Missed group call from {}", offer.rang_by_username),
        );
        eng().emit("group_call", serde_json::json!({ "kind": "missed" }));
        return true;
    }
    if let Some(claim) = s
        .group_claiming
        .take_if(|c| c.won.is_none() && empty(&c.offer))
    {
        crate::diag!(
            "[group] call {}: everyone who was in it has left before our answer was decided",
            short(call_instance)
        );
        // Its starter may still be naming winners for the ring: it stops waiting for us.
        super::group_join::tell_coordinator(client, s, &claim, CallTerminalReason::DeclinedHere);
        eng().end_system_call(&claim.offer.ring_handle, telecom::cause::REMOTE);
        let _ = record_call_terminal(s, call_instance, ring_id, CallTerminalReason::DeclinedHere);
        super::group_seen::ring_over(s, &claim.offer, false);
        log_group_call_event(s, &claim.offer.group_id, "📞 Group call ended");
        eng().emit("group_call", serde_json::json!({ "kind": "ended" }));
        return true;
    }
    false
}

fn short(call_instance: &str) -> String {
    call_instance.chars().take(8).collect()
}
