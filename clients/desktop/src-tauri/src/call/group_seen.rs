//! Group calls this device is not in, but knows to be running — so the group's call button
//! joins the call (`group_rejoin`) instead of starting a second one that rings everybody who
//! is busy in the first.
//!
//! What a device outside a call learns about it, and keeps here (in memory only; the vault
//! locking forgets it):
//!
//! * **It left the call.** Who was in it then (the pairs it had, minus those who left).
//! * **It was rung and did not join** — declined, missed, answered or declined on another of
//!   our devices, a claim that never won. Who offered it a leg (each offer means the sender
//!   is in the call), and the rooms of the pairs the sender owns, until those offers expire.
//! * **An offer for a call it is not in**: a member joining late (sent to every member), a
//!   member coming back (`resume`), a pair's owner bringing back a pair that dropped when our
//!   app stopped. The sender is in that call; an owner's room is kept as above.
//! * **Terminals**: a member's leave takes them out (the starter's too, when others are in
//!   the call: `group_leave`); the coordinator's terminal — the starter's cancel, sent only
//!   while nobody else is in the call, or a v0.1.69 starter's hang-up — ends it for
//!   everyone: it is remembered as over, so a late offer of it does not bring it back.
//!
//! None of it is proof: a call can end while this device hears nothing (its last members'
//! leaves expire in an offline mailbox). Pressing the button finds out within seconds and
//! starts a fresh call if nobody is there (`group_rejoin`). Nothing here can make a device
//! learn more than its membership already lets it: every offer and terminal it reads was
//! sent to it, sealed, by a verified member of the group.

use std::collections::{HashMap, HashSet, VecDeque};

use crate::*;

/// A belief nobody has refreshed for this long is no longer shown: a long call that nobody
/// joins or leaves says nothing to a device outside it, so age alone cannot tell a quiet
/// call from one that ended unheard. Pressing the call button would find out either way.
const MAX_AGE_SECS: u64 = 12 * 3600;
/// Calls known to be over (their coordinator's terminal, or a join that found nobody).
const ENDED_KEPT: usize = 32;

/// A pair owner's room, offered while we were not in its call: joined if we go back in
/// before the offer expires (`group_rejoin`). Key material: memory only, bounded by the
/// offer's own lifetime, dropped with the belief.
#[derive(Clone)]
pub(crate) struct HeldRoom {
    pub(crate) username: String,
    pub(crate) call_id: String,
    pub(crate) key_b64: String,
    /// The owner's stamp on its offer (which room is newer is the owner's word).
    pub(crate) offered_at: u64,
    /// The offer's expiry.
    pub(crate) until: u64,
    /// What the owner's device advertised in that offer (`gshare1`): learnt with the room
    /// when it is joined, for no other offer of the owner's may reach us in the call — we
    /// join, it hears us there.
    pub(crate) caps: Option<Vec<String>>,
}

/// One running call of a group, as this device knows it.
#[derive(Clone)]
pub(crate) struct SeenCall {
    pub(crate) group_id: String,
    pub(crate) call_instance: String,
    pub(crate) ring_id: String,
    pub(crate) coordinator: GroupCoordinator,
    /// The ring's deadlines, when this device saw the ring or was in the call.
    pub(crate) deadline: Option<GroupRingDeadline>,
    /// Member devices known to be in it: device key → username.
    pub(crate) present: HashMap<String, String>,
    /// Members whose leave this device saw (and who have not come back since).
    pub(crate) left: HashSet<String>,
    /// Pair owners' rooms offered while we were out, by the owner's device key.
    pub(crate) rooms: HashMap<String, HeldRoom>,
    /// It answered on another of our devices: our account is (or was) in it there.
    pub(crate) elsewhere: bool,
    /// When anything last said it runs (unix seconds).
    pub(crate) seen_at: u64,
    /// When a member last said so (an offer of theirs for it); 0 when only our own leave or
    /// ring did. A member's word this fresh means the call was running moments ago.
    pub(crate) heard_at: u64,
}

impl SeenCall {
    fn new(
        group_id: &str,
        call_instance: &str,
        ring_id: &str,
        coordinator: &GroupCoordinator,
    ) -> Self {
        SeenCall {
            group_id: group_id.into(),
            call_instance: call_instance.into(),
            ring_id: ring_id.into(),
            coordinator: coordinator.clone(),
            deadline: None,
            present: HashMap::new(),
            left: HashSet::new(),
            rooms: HashMap::new(),
            elsewhere: false,
            seen_at: now_secs(),
            heard_at: 0,
        }
    }

    /// Without the rooms (they are used, or about to be).
    pub(crate) fn without_rooms(&self) -> SeenCall {
        SeenCall {
            rooms: HashMap::new(),
            ..self.clone()
        }
    }
}

/// Every group's running call as far as this device knows (`Session::group_seen`).
#[derive(Default)]
pub(crate) struct SeenCalls {
    calls: HashMap<String, SeenCall>,
    ended: VecDeque<String>,
    /// Rings of calls we started and left while others were in them, still answering
    /// members' claims (`group_leave`). Kept here to go with the rest on a lock.
    pub(crate) left_rings: Vec<super::group_leave::LeftRing>,
    /// What our other devices said of calls this one was not in yet when it came: applied
    /// once this one is in (`group_takeover`).
    pub(crate) sibling_words: Vec<super::group_takeover::Word>,
}

impl SeenCalls {
    /// The call `group_id` runs, if this device believes one does.
    pub(crate) fn get(&self, group_id: &str) -> Option<&SeenCall> {
        self.calls
            .get(group_id)
            .filter(|c| now_secs().saturating_sub(c.seen_at) < MAX_AGE_SECS)
    }

    /// Whether `call_instance` is known to be over.
    pub(crate) fn is_over(&self, call_instance: &str) -> bool {
        self.ended.iter().any(|c| c == call_instance)
    }
}

/// Whether this device is in, joining, ringing or starting a call of `group_id`.
fn busy_with(s: &Session, group_id: &str) -> bool {
    s.group_call
        .as_ref()
        .is_some_and(|c| c.group_id == group_id)
        || s.group_incoming
            .as_ref()
            .is_some_and(|o| o.group_id == group_id)
        || s.group_claiming
            .as_ref()
            .is_some_and(|c| c.offer.group_id == group_id)
        || s.group_starting
            .as_ref()
            .is_some_and(|c| c.group_id == group_id)
}

/// The running call of `group_id` the call button should join: one is believed running and
/// this device is not in (or ringing, or starting) a call of that group.
pub(crate) fn running(s: &Session, group_id: &str) -> Option<SeenCall> {
    if busy_with(s, group_id) {
        return None;
    }
    s.group_seen.get(group_id).cloned()
}

/// Tell the page when a group's "a call is running" flips (`group_call` `running`).
fn changed(s: &Session, group_id: &str, before: bool) {
    let now = running(s, group_id).is_some();
    if now != before {
        eng().emit(
            "group_call",
            serde_json::json!({ "kind": "running", "group_id": group_id, "running": now }),
        );
    }
}

fn put(s: &mut Session, call: SeenCall) {
    let group_id = call.group_id.clone();
    let before = running(s, &group_id).is_some();
    s.group_seen.calls.insert(group_id.clone(), call);
    changed(s, &group_id, before);
}

/// This device is in a call of `group_id` now, or knows it has none: nothing to join.
pub(crate) fn forget(s: &mut Session, group_id: &str) {
    let before = running(s, group_id).is_some();
    if s.group_seen.calls.remove(group_id).is_some() {
        changed(s, group_id, before);
    }
}

/// `call_instance` is over for everyone (its coordinator ended it, or a join found nobody).
pub(crate) fn over(s: &mut Session, call_instance: &str) {
    super::group_leave::forget(&mut s.group_seen.left_rings, call_instance);
    if !s.group_seen.is_over(call_instance) {
        if s.group_seen.ended.len() >= ENDED_KEPT {
            s.group_seen.ended.pop_front();
        }
        s.group_seen.ended.push_back(call_instance.to_string());
    }
    let groups: Vec<String> = s
        .group_seen
        .calls
        .values()
        .filter(|c| c.call_instance == call_instance)
        .map(|c| c.group_id.clone())
        .collect();
    for group_id in groups {
        forget(s, &group_id);
    }
}

/// The vault locked, or the account went: nothing is kept.
pub(crate) fn clear(s: &mut Session) {
    s.group_seen = SeenCalls::default();
}

/// Put back what was believed before a join that never got anyone (the user hung up, or it
/// gave up while members were there): the call still runs as far as we know.
pub(crate) fn restore(s: &mut Session, was: SeenCall) {
    if !s.group_seen.is_over(&was.call_instance) {
        put(s, was);
    }
}

/// We hung up `gc` and the call goes on without us (not the starter's cancel: that ends it
/// for everyone). Who was in it then. The last member out — everyone it had has left — has
/// nothing to join: the call is over as far as it knows, whoever started it.
pub(crate) fn left_call(s: &mut Session, gc: &GroupCallCtl) {
    if s.group_seen.is_over(&gc.call_instance) {
        return;
    }
    let mut call = SeenCall::new(
        &gc.group_id,
        &gc.call_instance,
        &gc.ring_id,
        &gc.coordinator,
    );
    let was = gc.rejoin.as_ref().and_then(|r| r.was.as_ref());
    // A call we came back to with its ring's deadline unknown keeps it unknown.
    call.deadline = match was {
        Some(was) => was.deadline,
        None => Some(gc.deadline),
    };
    // Our account was in it on another of our devices — until we took the call over from it
    // (`group_takeover`): leaving now, our account leaves.
    call.elsewhere = was.is_some_and(|w| w.elsewhere) && gc.takeover.said_at == 0;
    let connected = gc.connected.lock().unwrap().clone();
    call.heard_at = if connected.is_empty() {
        was.map_or(0, |w| w.heard_at)
    } else {
        now_secs()
    };
    // Who we were hearing, and the pairs being brought back or sat in for (they were in it
    // a moment ago, or are on their way) — not those who left. A way back in offers and
    // pursues every member of the group: of those, only the ones we heard here or believed
    // in the call when we came (one who left before we got in never tells us).
    let believed = |k: &&String| {
        gc.rejoin.is_none()
            || gc.takeover.heard.contains_key(*k)
            || was.is_some_and(|w| w.present.contains_key(*k))
    };
    let keys = gc
        .legs_added
        .iter()
        .chain(gc.recovering.keys())
        .filter(|k| !connected.contains_key(*k) && believed(k))
        .cloned()
        .collect::<Vec<_>>();
    for (key, name) in connected {
        call.present.insert(key, name);
    }
    for key in keys {
        if let Some(name) = super::auth::member_username(&s.history, &key) {
            call.present.insert(key, name);
        }
    }
    call.left = gc.departed.clone();
    call.present.retain(|_, name| !call.left.contains(name));
    if call.present.is_empty() && !call.left.is_empty() && !call.elsewhere {
        forget(s, &gc.group_id);
        return;
    }
    put(s, call);
}

/// Our side of `gc` ended by itself — its media engine stopped (the audio failed, an
/// error) — and nobody was told: the others go on, and bring our pairs back for a while.
/// Offered to join as after our hang-up (`left_call`) if anyone was in it with us or on the
/// way back to us; a return that never heard anyone puts back what we believed before it.
pub(crate) fn engine_stopped(s: &mut Session, gc: &GroupCallCtl) {
    let connected = !gc.connected.lock().unwrap().is_empty();
    let heard = connected || gc.clock.ever_heard();
    match gc.rejoin.as_ref().and_then(|r| r.was.clone()) {
        Some(was) if !heard => restore(s, was),
        _ if !connected && gc.legs_added.is_empty() && gc.recovering.is_empty() => {}
        _ => left_call(s, gc),
    }
}

/// A ring for a call of a group ended on this device without it joining: declined, missed,
/// handled on another of our devices (`elsewhere`: answered there), or a claim that came to
/// nothing. Every member whose offer it held is in that call, and the rooms of the pairs
/// they own are kept until their offers expire (not when our other device answered: it
/// used them).
///
/// A ring whose every offer was withdrawn while it rang (each of those members left before
/// it ended) leaves nobody this device knows of in the call: nothing to join — unless a
/// member's word reached us outside the ring meanwhile (a `resume` offer: `offer_seen`). It
/// used to be believed running all the same, with nobody in it, and since no leave was still
/// to come, "Join call" stayed on the group for good.
pub(crate) fn ring_over(s: &mut Session, offer: &PendingGroupOffer, elsewhere: bool) {
    if s.group_seen.is_over(&offer.call_instance) {
        return;
    }
    if offer.offers.is_empty() && !elsewhere {
        let seen = s
            .group_seen
            .calls
            .get(&offer.group_id)
            .filter(|c| c.call_instance == offer.call_instance)
            .map(|c| c.present.is_empty());
        match seen {
            Some(true) => forget(s, &offer.group_id),
            // Kept while we rang, when the button was not ours to show.
            Some(false) => changed(s, &offer.group_id, false),
            None => {}
        }
        return;
    }
    let my_key = my_key(s);
    let mut call = SeenCall::new(
        &offer.group_id,
        &offer.call_instance,
        &offer.ring_id,
        &offer.coordinator,
    );
    call.deadline = Some(offer.deadline);
    call.elsewhere = elsewhere;
    call.heard_at = now_secs();
    for (key, (username, call_id, key_b64)) in &offer.offers {
        call.present.insert(key.clone(), username.clone());
        // Answered on another of our devices: these rooms were its to use.
        if !elsewhere && key.as_str() < my_key.as_str() {
            call.rooms.insert(
                key.clone(),
                HeldRoom {
                    username: username.clone(),
                    call_id: call_id.clone(),
                    key_b64: key_b64.clone(),
                    offered_at: offer.deadline.created_at,
                    until: offer.deadline.expires_at,
                    caps: offer.peer_caps.get(key),
                },
            );
        }
    }
    put(s, call);
}

/// An authenticated offer for a call of a group this device is a member of and is not in
/// (the offer handler has verified its sender, the group and its coordinator).
pub(crate) struct OfferSeen<'a> {
    pub(crate) group_id: &'a str,
    pub(crate) call_instance: &'a str,
    pub(crate) ring_id: &'a str,
    pub(crate) coordinator: GroupCoordinator,
    pub(crate) sender_key: &'a str,
    pub(crate) username: String,
    pub(crate) ticket: (&'a str, &'a str),
    pub(crate) created_at: u64,
    pub(crate) expires_at: u64,
    /// What the sender's device advertised in it.
    pub(crate) caps: &'a [String],
    /// The ring's own deadlines, for an offer that carries them (not a `resume` one).
    pub(crate) deadline: Option<GroupRingDeadline>,
}

/// The sender of `o` is in its call: noted, and its room kept if it owns our pair.
pub(crate) fn offer_seen(s: &mut Session, o: OfferSeen<'_>) {
    if s.group_seen.is_over(o.call_instance) || o.username.is_empty() {
        return;
    }
    let my_key = my_key(s);
    let mut call = match s.group_seen.calls.get(o.group_id) {
        Some(c) if c.call_instance == o.call_instance => c.clone(),
        _ => SeenCall::new(o.group_id, o.call_instance, o.ring_id, &o.coordinator),
    };
    if call.deadline.is_none() {
        call.deadline = o.deadline;
    }
    call.seen_at = now_secs();
    call.heard_at = now_secs();
    call.left.remove(&o.username);
    call.present.insert(o.sender_key.into(), o.username.clone());
    let newest = call
        .rooms
        .get(o.sender_key)
        .is_none_or(|held| o.created_at >= held.offered_at);
    if o.sender_key < my_key.as_str() && newest {
        call.rooms.insert(
            o.sender_key.into(),
            HeldRoom {
                username: o.username,
                call_id: o.ticket.0.into(),
                key_b64: o.ticket.1.into(),
                offered_at: o.created_at,
                until: o.expires_at,
                caps: Some(o.caps.to_vec()),
            },
        );
    }
    call.rooms.retain(|_, held| held.until >= now_secs());
    put(s, call);
}

/// A member's terminal for a call of `group_id` this device is not in: they left it.
///
/// A leave is the member's, whichever of their devices sends it: one device of an account is
/// in a call at a time, and the one that takes the call over from another leaves it later
/// without the other having said a word (`group_takeover`) — the device we heard come in
/// is not the one that leaves. Not a refusal as busy: that device was not in it, another of
/// theirs may be.
pub(crate) fn terminal_seen(
    s: &mut Session,
    group_id: &str,
    call_instance: &str,
    sender_key: &str,
    username: &str,
    busy: bool,
) {
    let empty = {
        let Some(call) = s
            .group_seen
            .calls
            .get_mut(group_id)
            .filter(|c| c.call_instance == call_instance)
        else {
            return;
        };
        let before = call.present.len();
        call.present.remove(sender_key);
        call.rooms.remove(sender_key);
        if !busy {
            let theirs: Vec<String> = call
                .present
                .iter()
                .filter(|(_, name)| *name == username)
                .map(|(key, _)| key.clone())
                .collect();
            for key in theirs {
                call.present.remove(&key);
                call.rooms.remove(&key);
            }
        }
        if !call.present.values().any(|name| name == username) {
            call.left.insert(username.to_string());
        }
        // Our account in it on another of our devices keeps it joinable from here — until
        // the last member we knew in it with that device leaves: then there is nobody to
        // join but our own device, and it is not told of its sibling's leave.
        call.present.is_empty() && (!call.elsewhere || call.present.len() < before)
    };
    // Everybody we knew of has left: as far as this device can tell, it is over.
    if empty {
        forget(s, group_id);
    }
}

/// We handed `gc` over to another of our devices (`group_takeover`): as after our hang-up,
/// and our account is in it there — joinable from here, to take it back.
pub(crate) fn moved(s: &mut Session, gc: &GroupCallCtl) {
    left_call(s, gc);
    if s.group_seen.is_over(&gc.call_instance) {
        return;
    }
    let mut call = match s.group_seen.calls.get(&gc.group_id) {
        Some(c) if c.call_instance == gc.call_instance => c.clone(),
        _ => {
            let mut call = SeenCall::new(
                &gc.group_id,
                &gc.call_instance,
                &gc.ring_id,
                &gc.coordinator,
            );
            call.deadline = Some(gc.deadline);
            call.heard_at = now_secs();
            call
        }
    };
    call.elsewhere = true;
    put(s, call);
}

fn my_key(s: &Session) -> String {
    s.account
        .as_ref()
        .map(|a| a.ratchet_ref().identity_key())
        .unwrap_or_default()
}
