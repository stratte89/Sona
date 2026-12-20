//! An answer to a group ring that nobody decides.
//!
//! A member who answers a group ring claims the answer from the starter's device — the
//! call's coordinator, which names the one device of each account that joins
//! (`group_signal`). A starter who leaves a call others are in keeps naming winners for her
//! ring (`group_leave::keep_arbitrating`), but only while her device is reachable: off,
//! locked or out of network, it says nothing, and the answer sat on "connecting…" until the
//! claim's deadline (the ring's signal, up to a minute after the ring); then "Join call" got
//! the member in. The same for a starter still in the call whose network is gone.
//!
//! Now the answer goes in by itself, the way "Join call" does (`group_rejoin`), when no
//! winner came within [`WAIT`] — [`WAIT_LEFT`] once the starter is known to have left (her
//! leave withdrew her offer from our ring): the claim is given up, what the ring told us of
//! the call (who offered us a leg, the rooms of the pairs they own) is what we get in with,
//! and our other devices are told the call was answered here, so they stop ringing — or
//! stop waiting, if one answered at the same moment. A winner that comes afterwards finds
//! no claim and changes nothing (`group_signal`). Everything sent is what a return already
//! sends; members on 0.1.69 and 0.1.70 take us in as they take a member back.
//!
//! How long: a starter's device names the winner within a fraction of a second of the claim
//! reaching it (0.15–0.35 s from answer to joined on real app instances: one relay hop
//! each way); [`WAIT`] leaves room for a slow network at both ends. A starter who has left
//! may have put her phone away, whose wake for our claim can take seconds — and there is
//! nothing her device decides that the return does not do as well, but keeping an account's
//! devices to one: [`WAIT_LEFT`].
//!
//! Two devices of one account that both answered and both gave up could both get in, as two
//! presses of "Join call" on them can; the first one's word to its siblings makes that a
//! race of well under a second.

use std::future::Future;
use std::time::Duration;

use client_core::callstate::CallTerminalReason;

use super::group_seen::SeenCall;
use crate::*;

/// How long an answer waits for its winner while the starter is in the call.
pub(crate) const WAIT: Duration = Duration::from_secs(6);
/// How long once the starter has left it.
pub(crate) const WAIT_LEFT: Duration = Duration::from_secs(3);

/// The two waits (tests shorten them).
#[derive(Clone, Copy)]
pub(crate) struct Waits {
    pub(crate) starter_in: Duration,
    pub(crate) starter_left: Duration,
}

pub(crate) const WAITS: Waits = Waits {
    starter_in: WAIT,
    starter_left: WAIT_LEFT,
};

/// We answered `call_instance`'s ring (claim `claim_nonce`): get in by ourselves if nobody
/// names a winner in time.
pub(crate) fn arm(
    inner: &Arc<Mutex<Session>>,
    client: &Arc<Client>,
    call_instance: &str,
    claim_nonce: &str,
) {
    let (inner, client) = (inner.clone(), client.clone());
    let (call_instance, claim_nonce) = (call_instance.to_string(), claim_nonce.to_string());
    eng().spawn(async move {
        watch(&inner, &client, &call_instance, &claim_nonce, WAITS, rejoin).await;
    });
}

/// Getting in as a return: what the group's "Join call" does.
async fn rejoin(inner: Arc<Mutex<Session>>, seen: SeenCall) -> Result<(), String> {
    // A unit test must never open this machine's sound devices (the return starts the
    // call's audio): those tests get in through their own stand-in for that step.
    #[cfg(test)]
    {
        let _ = (inner, seen);
        Err("a unit test does not start a call's audio".into())
    }
    #[cfg(not(test))]
    {
        super::group_rejoin::rejoin_group_call(&inner, seen).await
    }
}

/// What our waiting answer does now.
enum Next {
    /// Answered (won, lost), ended, or not ours any more: nothing to do.
    Gone,
    /// Look again after this.
    Later(Duration),
    /// Given up: get into this call as a return, the account's call slot held meanwhile.
    Join(Box<SeenCall>, CallSlot),
}

/// Watch our answer `claim_nonce` to `call_instance` until it is decided, or give it up and
/// get in with `join`.
pub(crate) async fn watch<J, F>(
    inner: &Arc<Mutex<Session>>,
    client: &Arc<Client>,
    call_instance: &str,
    claim_nonce: &str,
    waits: Waits,
    join: J,
) where
    J: FnOnce(Arc<Mutex<Session>>, SeenCall) -> F,
    F: Future<Output = Result<(), String>>,
{
    let started = tokio::time::Instant::now();
    let mut after = waits.starter_left.min(waits.starter_in);
    loop {
        tokio::time::sleep(after).await;
        let next = {
            let mut s = inner.lock().await;
            decide(
                inner,
                &mut s,
                client,
                call_instance,
                claim_nonce,
                started.elapsed(),
                waits,
            )
        };
        match next {
            Next::Gone => return,
            Next::Later(again) => after = again,
            Next::Join(seen, slot) => {
                let group_id = seen.group_id.clone();
                let joined = join(inner.clone(), *seen).await;
                slot.release().await;
                if let Err(error) = joined {
                    crate::diag!(
                        "[group] call {}: could not get in: {error}",
                        short(call_instance)
                    );
                    let mut s = inner.lock().await;
                    // (Not when the vault locked meanwhile: nothing is written then.)
                    if s.account.is_some() {
                        log_group_call_event(&mut s, &group_id, "📞 Group call ended");
                    }
                    let over = error == super::group_rejoin::CALL_OVER;
                    eng().emit(
                        "group_call",
                        if over {
                            serde_json::json!({ "kind": "ended" })
                        } else {
                            serde_json::json!({ "kind": "ended", "error": error })
                        },
                    );
                }
                return;
            }
        }
    }
}

fn decide(
    inner: &Arc<Mutex<Session>>,
    s: &mut Session,
    client: &Arc<Client>,
    call_instance: &str,
    claim_nonce: &str,
    waited: Duration,
    waits: Waits,
) -> Next {
    let Some(claim) = s.group_claiming.as_ref().filter(|c| {
        c.won.is_none() && c.claim_nonce == claim_nonce && c.offer.call_instance == call_instance
    }) else {
        return Next::Gone;
    };
    let offer = &claim.offer;
    // Everyone we knew in the call has left: that ends the answer (`group_nobody`), unless
    // an offer still on its way comes first — then we look again.
    if offer.offers.is_empty() {
        return Next::Later(super::group_nobody::GRACE + Duration::from_secs(1));
    }
    let starter_in = offer.offers.contains_key(&offer.coordinator.identity_key);
    let wait = if starter_in {
        waits.starter_in
    } else {
        waits.starter_left
    };
    if waited < wait {
        return Next::Later(wait - waited);
    }
    let claim = s.group_claiming.take().expect("checked above");
    let (group_id, ring_id) = (claim.offer.group_id.clone(), claim.offer.ring_id.clone());
    crate::diag!(
        "[group] call {}: no winner for our answer in {:.1} s ({}): getting in as a return",
        short(call_instance),
        waited.as_secs_f32(),
        if starter_in {
            "the starter's device did not answer"
        } else {
            "the starter has left, and her device did not answer"
        }
    );
    eng().end_system_call(&claim.offer.ring_handle, telecom::cause::LOCAL);
    let _ = record_call_terminal(s, call_instance, &ring_id, CallTerminalReason::Expired);
    // Our other devices stop ringing for it, or waiting on an answer of their own.
    ring_terminal_selfsync(
        client,
        s,
        call_instance,
        &ring_id,
        CallTerminalReason::AnsweredElsewhere,
    );
    super::group_seen::ring_over(s, &claim.offer, false);
    let seen =
        super::group_seen::running(s, &group_id).filter(|c| c.call_instance == call_instance);
    let slot = seen
        .as_ref()
        .and_then(|_| CallSlot::reserve_locked(inner, s));
    match (seen, slot) {
        (Some(seen), Some(slot)) => Next::Join(Box::new(seen), slot),
        _ => {
            log_group_call_event(s, &group_id, "📞 Group call ended");
            eng().emit("group_call", serde_json::json!({ "kind": "ended" }));
            Next::Gone
        }
    }
}

fn short(call_instance: &str) -> String {
    call_instance.chars().take(8).collect()
}
