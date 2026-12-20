//! The starter of a group call leaving it.
//!
//! The device that rings a group call coordinates it: each member's answer claim goes to it,
//! and it names the device that wins (`group_signal`). Through v0.1.69 its hang-up went out
//! as the coordinator's terminal (`CallerCancelled`), which ends the call on every member's
//! device — so the starter stepping out took everybody's call, and every screen share in it,
//! down with it. From 0.1.70:
//!
//! * **While nobody else is in the call** — nobody has come yet, or everyone who came has
//!   left — the starter's hang-up is still the cancel: every ringing device stops ringing,
//!   and the call is over everywhere.
//! * **Otherwise it is a leave**: the `GroupCallTerminalV2` with `DeclinedHere` that every
//!   member sends. The others go on — a v0.1.69 member too, which treats a terminal as the
//!   coordinator's only when its reason is `CallerCancelled`, `Expired` or `TransportError`
//!   — the starter's call button offers "Join call", and the call ends when its last member
//!   leaves.
//! * **Members still ringing go on ringing**: theirs is an invitation to a call that runs.
//!   Their answer still goes to the starter's device (that is where every member's offer
//!   says to send it), which keeps naming winners for as long as its ring lasts
//!   ([`keep_arbitrating`]) — so a member on v0.1.69 is let in exactly as before.
//!
//! The starter's no-answer timeout follows the same rule (`group_control`): a starter that
//! never had a pair of its own up while others are in the call leaves it when the ring's
//! signal runs out, as a member does, instead of ending it for them.

use std::collections::HashMap;

use client_core::callstate::AnswerArbiter;

use crate::*;

/// Rings we left that are kept answering at once. A device coordinates one call at a time
/// and a ring lasts 45 s; this only bounds what a burst of start-and-leave could pile up.
const KEPT: usize = 4;

/// Whether anyone besides us is in `gc`, or on their way in, as far as this device knows: a
/// member heard now, one whose leg or offer we hold (their offers are out — the others may
/// be hearing them already), a pair being brought back (dropped, not left), or a device that
/// offered us a leg in this call and has not left since (`caps_seen` lives exactly that long;
/// it covers a dropped leg in the moment before its recovery starts). A call we came back to
/// ran without us. Members who left (`departed`) do not count, nor does a member who won its
/// answer and has sent nothing yet: the starter's cancel ends that join cleanly, as before.
pub(crate) fn others_in(history: &History, gc: &GroupCallCtl) -> bool {
    if gc.rejoin.is_some() {
        return true;
    }
    let left = |key: &String| {
        super::auth::member_username(history, key).is_some_and(|name| gc.departed.contains(&name))
    };
    let heard = gc
        .connected
        .lock()
        .unwrap()
        .values()
        .any(|name| !gc.departed.contains(name));
    heard
        || gc
            .legs_added
            .iter()
            .chain(gc.recovering.keys())
            .chain(gc.caps_seen.keys())
            .any(|key| !left(key))
}

/// The ring of a call we started and left while others were in it, still answering.
pub(crate) struct LeftRing {
    group_id: String,
    call_instance: String,
    ring_id: String,
    ring_expires_at: u64,
    /// The call's arbiters, one per member account, as they were in the call.
    arbiters: HashMap<String, AnswerArbiter>,
}

/// We started `gc` and are leaving it while others are in it: members still ringing may
/// answer, and their claims come here. Its arbiters are kept (a member that already won
/// keeps its win) until the ring runs out.
pub(crate) fn keep_arbitrating(s: &mut Session, gc: &mut GroupCallCtl) {
    let now = now_secs();
    if gc.deadline.ring_expires_at < now {
        return;
    }
    let rings = &mut s.group_seen.left_rings;
    rings.retain(|r| r.ring_expires_at >= now && r.call_instance != gc.call_instance);
    if rings.len() >= KEPT {
        rings.remove(0);
    }
    rings.push(LeftRing {
        group_id: gc.group_id.clone(),
        call_instance: gc.call_instance.clone(),
        ring_id: gc.ring_id.clone(),
        ring_expires_at: gc.deadline.ring_expires_at,
        arbiters: std::mem::take(&mut gc.answer_arbiters),
    });
}

/// The arbiters of a ring we left, for a claim of it — while it still rings.
pub(crate) fn arbiters<'a>(
    s: &'a mut Session,
    group_id: &str,
    call_instance: &str,
    ring_id: &str,
) -> Option<&'a mut HashMap<String, AnswerArbiter>> {
    let now = now_secs();
    s.group_seen
        .left_rings
        .iter_mut()
        .find(|r| {
            r.group_id == group_id
                && r.call_instance == call_instance
                && r.ring_id == ring_id
                && r.ring_expires_at >= now
        })
        .map(|r| &mut r.arbiters)
}

/// Whether we left this ring and it still rings: its claims are ours to decide.
pub(crate) fn arbitrating(
    s: &mut Session,
    group_id: &str,
    call_instance: &str,
    ring_id: &str,
) -> bool {
    arbiters(s, group_id, call_instance, ring_id).is_some()
}

/// We are back in a call we started and left: its arbiters come with us (an answer decided
/// while we were out stays decided).
pub(crate) fn take_arbiters(
    s: &mut Session,
    call_instance: &str,
) -> HashMap<String, AnswerArbiter> {
    let rings = &mut s.group_seen.left_rings;
    match rings.iter().position(|r| r.call_instance == call_instance) {
        Some(i) => rings.remove(i).arbiters,
        None => HashMap::new(),
    }
}

/// The call is over: nothing of its ring is decided any more.
pub(crate) fn forget(rings: &mut Vec<LeftRing>, call_instance: &str) {
    rings.retain(|r| r.call_instance != call_instance);
}

/// A member's terminal for a ring we left: as in the call, the device that won its account's
/// answer (or that account, when none did yet) withdrawing ends its win — another of its
/// devices may answer instead (`group_signal`).
pub(crate) fn withdrawn(
    s: &mut Session,
    call_instance: &str,
    ring_id: &str,
    account: &str,
    actor_device_id: &str,
) {
    if let Some(ring) = s
        .group_seen
        .left_rings
        .iter_mut()
        .find(|r| r.call_instance == call_instance && r.ring_id == ring_id)
    {
        if ring.arbiters.get(account).is_some_and(|arbiter| {
            arbiter
                .winner()
                .is_none_or(|winner| winner.answering_device_id == actor_device_id)
        }) {
            ring.arbiters.remove(account);
        }
    }
}
