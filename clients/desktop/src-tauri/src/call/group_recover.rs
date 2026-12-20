//! A group pair whose leg dropped, brought back as persistently as a dropped 1:1 call is
//! resumed (`resume_offer`).
//!
//! The pair's owner (the smaller key) used to post one fresh room after the drop and stop
//! there: if that post failed — its own network was the one that went — nothing tried
//! again, and the pair stayed apart for the rest of the call. Now each end keeps at it
//! until the pair is heard again, the other leaves, or the call ends:
//!
//! * **The owner** offers the member a room, freshly stamped each time (an offer is only
//!   good for a minute), and sits in it itself. A round that does not get out is tried
//!   again within seconds, and at once when the network is back (`Engine::network_back`);
//!   one that does is posted again every [`Cadence::again`] while the member has not come.
//!   The room is a fresh one when ours in it has ended, when it is getting old (the relay
//!   reaps a room that has had one member for two minutes), and when the member asks
//!   again long after we offered it (it may have used that room once already, alone).
//! * **The member** waits for the owner's room; when none has brought the pair back after
//!   [`Cadence::again`], it says it is there — a resume-flagged offer, which the owner
//!   takes as presence (`group_offer`) — and goes on saying so on the same terms.
//!
//! **What bounds it.** Only offers that reached the relay count — the owner's only once its
//! own leg is in the room offered (one whose join failed is offered, and joined, again on
//! the same cadence): at most [`MAX_LEG_REOFFERS`] each way without the pair coming back,
//! and then that side waits for the other to ask. A device whose network is gone keeps trying for as long as the
//! call lasts without spending any of that, so whichever end comes back first finds the
//! other still listening — or asks it, which starts its side again. A member gone for
//! longer than an offer lives (a minute) comes back that way too, while the call lasts.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex as StdMutex;
use std::time::Duration;

use tokio::sync::Notify;
use tokio::time::Instant;

use crate::*;

/// How a dropped pair is pursued.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Cadence {
    /// Between rounds that did not get out: quick at first — a relay restart is over in
    /// seconds — then the last, for as long as it takes.
    pub(crate) retry: [Duration; 3],
    /// Between rounds that did; and the member's wait for the owner's room before it
    /// first asks.
    pub(crate) again: Duration,
    /// One post may take this long: the HTTP client has no timeout of its own, and on a
    /// network that drops everything a post never returns.
    pub(crate) post: Duration,
    /// A member coming back into the call (`group_rejoin`) whose pair we do not own: once we
    /// have taken its room, we say we are here after this unless the pair is heard first —
    /// in case it is not sitting in that room (it could not tell which of our devices is in
    /// the call). `None`: never (what a 0.1.69 member does; tests play one with it).
    pub(crate) rejoin_ask: Option<Duration>,
    /// What 0.1.71 adds around a call of the group: a member ringing the group while it runs
    /// is shown into it, and a ring of ours nobody is in yet moves into one that runs
    /// (`group_redirect`); another of our devices in it hands it over (`group_takeover`).
    /// `false` plays a 0.1.70 device in tests.
    pub(crate) redirect: bool,
}

/// What a call runs with.
pub(crate) const CADENCE: Cadence = Cadence {
    retry: [
        Duration::from_secs(1),
        Duration::from_secs(2),
        Duration::from_secs(3),
    ],
    again: Duration::from_secs(10),
    post: Duration::from_secs(8),
    rejoin_ask: Some(super::group_rejoin::REASK),
    redirect: true,
};

impl Cadence {
    /// For tests that do not exercise recovery: nothing after the first round.
    #[cfg(test)]
    pub(crate) const STILL: Cadence = Cadence {
        retry: [Duration::from_secs(3600); 3],
        again: Duration::from_secs(3600),
        post: Duration::from_secs(8),
        rejoin_ask: None,
        redirect: true,
    };
}

/// A room is not offered again once this old: the relay reaps a room that has had one
/// member for 120 s, and an owner waiting alone in it would wait in a room nobody can join.
const ROOM_MAX_AGE: Duration = Duration::from_secs(90);

/// One pair's recovery, as the call holds it (`GroupCallCtl::recovering`).
#[derive(Clone, Default)]
pub(crate) struct Recovery {
    kick: Arc<Notify>,
    /// Owner: the member asked again long after our room went out — offer a fresh one.
    fresh: Arc<AtomicBool>,
    /// The last round did not get out.
    offline: Arc<AtomicBool>,
    /// Owner: when the room we are offering first reached the relay.
    delivered_at: Arc<StdMutex<Option<Instant>>>,
    /// Another device of the member's is heard in the call now: nothing to bring back.
    superseded: Arc<AtomicBool>,
}

impl Recovery {
    /// Owner: the member says it is there (`group_offer`). If nothing of ours is getting
    /// out, try now; if our room went out long enough ago for them to have had it, give
    /// them a fresh one; if it went out moments ago, it is on its way.
    pub(crate) fn asked(&self, again: Duration) {
        if self.offline.load(Ordering::SeqCst) {
            self.kick.notify_one();
        } else if self
            .delivered_at
            .lock()
            .unwrap()
            .is_some_and(|at| at.elapsed() >= again)
        {
            self.fresh.store(true, Ordering::SeqCst);
            self.kick.notify_one();
        }
    }

    /// The pair is heard: whatever is waiting for it, stop.
    pub(crate) fn heard(&self) {
        self.kick.notify_one();
    }

    /// Another device of the member's is heard in the call (`mark_heard`): the call moved
    /// there, and this pair is not brought back.
    pub(crate) fn supersede(&self) {
        self.superseded.store(true, Ordering::SeqCst);
        self.kick.notify_one();
    }

    /// The last round did not get out.
    #[cfg(test)]
    pub(crate) fn is_offline(&self) -> bool {
        self.offline.load(Ordering::SeqCst)
    }

    fn same(&self, other: &Recovery) -> bool {
        Arc::ptr_eq(&self.kick, &other.kick)
    }
}

/// The call `call_instance`, if this device is still in it.
fn live<'a>(s: &'a mut Session, call_instance: &str) -> Option<&'a mut GroupCallCtl> {
    s.group_call
        .as_mut()
        .filter(|g| g.call_instance == call_instance)
}

fn heard(gc: &GroupCallCtl, peer_key: &str) -> bool {
    gc.connected.lock().unwrap().contains_key(peer_key)
}

/// Another device of `username`'s account is heard in the call: the account is in it, and
/// the pair with its device `peer_key` has nothing to come back for — the member moved the
/// call to that device (`group_takeover`), or is in it there anyway.
pub(crate) fn sibling_heard(gc: &GroupCallCtl, peer_key: &str, username: &str) -> bool {
    gc.connected
        .lock()
        .unwrap()
        .iter()
        .any(|(key, name)| key != peer_key && name == username)
}

/// The call moved from a member's device to another of theirs (`group_takeover`): the old
/// one's legs ended — or were down already — as the new one came up (`Takeover::moved`),
/// and the new one is heard. The old one is not brought back, nor taken back in on its own
/// word: back from an outage longer than the word that told it to go, it would put the
/// member in twice. Not a device that left with a leave (its return is deliberate), one
/// whose leg merely blipped long after the other came (both in, one of them older than
/// 0.1.71), nor one never heard here — a device coming in to take the call over is brought
/// in while the one it takes over from is still heard.
pub(crate) fn replaced(gc: &GroupCallCtl, peer_key: &str, username: &str) -> bool {
    !heard(gc, peer_key)
        && gc.takeover.moved.contains(peer_key)
        && sibling_heard(gc, peer_key, username)
}

/// A leg ending this soon after another device of its member came up is the call moving.
const MOVE_WINDOW: Duration = Duration::from_secs(30);

/// Another device of `username`'s, heard in the call, came up within [`MOVE_WINDOW`].
fn sibling_just_came(gc: &GroupCallCtl, peer_key: &str, username: &str) -> bool {
    let connected = gc.connected.lock().unwrap();
    connected.iter().any(|(key, name)| {
        key != peer_key
            && name == username
            && gc
                .takeover
                .heard
                .get(key)
                .is_some_and(|at| at.elapsed() < MOVE_WINDOW)
    })
}

/// The pair needs no bringing back: heard, or its member's other device has the call
/// ([`replaced`]; [`Recovery::supersede`] wakes a recovery to see it).
fn back(gc: &GroupCallCtl, pair: &Pair, recovery: &Recovery) -> bool {
    if gc.takeover.left.contains(&pair.peer_key) {
        return true;
    }
    heard(gc, &pair.peer_key)
        || recovery.superseded.load(Ordering::SeqCst)
        || replaced(gc, &pair.peer_key, &pair.username)
}

/// A pair is heard again (the media pump's `PeerConnected`), under the session lock: its
/// budget is whole again, and its recovery stops. The first pair heard is when the call
/// connected for this device (`GroupCallCtl::clock`: the history chip's duration,
/// and what tells the no-answer timeout this call was answered). Returns the member's name.
pub(crate) fn mark_heard(s: &mut Session, call_instance: &str, peer_key: &str) -> String {
    let name = super::auth::member_username(&s.history, peer_key)
        .unwrap_or_else(|| peer_key.chars().take(8).collect());
    // Another device of theirs that is down — being brought back, or about to be — has
    // nothing to come back for now: the member moved the call to this one (`group_takeover`).
    let siblings: Vec<String> = live(s, call_instance)
        .map(|gc| {
            let connected = gc.connected.lock().unwrap();
            gc.recovering
                .keys()
                .chain(gc.takeover.heard.keys())
                // (Not one that said it left: its return is deliberate.)
                .filter(|key| !connected.contains_key(*key) && !gc.takeover.left.contains(*key))
                .cloned()
                .collect::<std::collections::HashSet<_>>()
        })
        .unwrap_or_default()
        .into_iter()
        .filter(|key| {
            key != peer_key
                && super::auth::member_username(&s.history, key).as_deref() == Some(name.as_str())
        })
        .collect();
    if let Some(gc) = live(s, call_instance) {
        for key in &siblings {
            if let Some(recovery) = gc.recovering.get(key) {
                recovery.supersede();
            }
            gc.takeover.moved.insert(key.clone());
        }
        gc.clock.heard();
        gc.reoffer_attempts.remove(&name);
        gc.takeover
            .heard
            .insert(peer_key.to_string(), std::time::Instant::now());
        gc.takeover.moved.remove(peer_key);
        gc.takeover.left.remove(peer_key);
        gc.connected
            .lock()
            .unwrap()
            .insert(peer_key.to_string(), name.clone());
        if let Some(recovery) = gc.recovering.get(peer_key) {
            recovery.heard();
        }
    }
    super::group_offer::tell_caps(s, call_instance, peer_key, &name);
    name
}

/// Who a recovery is for.
#[derive(Clone)]
pub(crate) struct Pair {
    pub(crate) inner: Arc<Mutex<Session>>,
    pub(crate) client: Arc<Client>,
    pub(crate) call_instance: String,
    /// The install of the call it is for (`GroupCallCtl::install`): a round still out when
    /// that install ends does nothing to the next install of the same call.
    pub(crate) install: u64,
    pub(crate) peer_key: String,
    pub(crate) username: String,
}

impl Pair {
    /// Its install of the call, if this device is still in it.
    fn live<'a>(&self, s: &'a mut Session) -> Option<&'a mut GroupCallCtl> {
        s.group_call
            .as_mut()
            .filter(|g| g.is(&self.call_instance, self.install))
    }
}

/// The room the owner is offering.
struct Room {
    ticket: (String, String),
    minted: Instant,
    /// We have taken it for our own leg (and joined it, or tried to).
    joined: bool,
}

enum Round {
    /// Got out (to the relay).
    Out,
    /// Nothing tried yet: wait as after one round that did not get out, then go.
    Wait,
    /// Did not get out; the round began then.
    NotOut(Instant),
    /// Nothing more to do: heard, left, ended, or out of budget.
    Done,
}

/// The media pump's `PeerLeft` for `peer_key`: what the dropped leg leaves to do, done.
/// `name`: the username the leg connected as, when it did.
pub(crate) async fn peer_left(
    inner: &Arc<Mutex<Session>>,
    client: &Arc<Client>,
    call_instance: &str,
    peer_key: &str,
    name: Option<String>,
) {
    let (dropped, member_waits, install) = {
        let mut s = inner.lock().await;
        // What follows is for this install of the call (0, never minted: none).
        let install = live(&mut s, call_instance).map_or(0, |g| g.install);
        // Its member is heard on another device that has just come: the call moved there,
        // nothing comes back (and no room of theirs held for this device is joined). Nor
        // for a device that said it left while the other was heard.
        let member = name
            .clone()
            .or_else(|| super::auth::member_username(&s.history, peer_key))
            .unwrap_or_default();
        if let Some(gc) = live(&mut s, call_instance) {
            let left = gc.takeover.left.contains(peer_key);
            let moved = !left && sibling_just_came(gc, peer_key, &member);
            if moved || left {
                gc.legs_added.remove(peer_key);
                gc.held_reoffers.remove(peer_key);
                if moved {
                    gc.takeover.moved.insert(peer_key.to_string());
                    crate::diag!("[group] a member's device went as another of theirs came: moved");
                }
                return;
            }
        }
        let dropped = super::group_legs::leg_dropped(&mut s, call_instance, peer_key, name.clone());
        // Not ours to offer, and nothing of the owner's held: wait for the owner's room,
        // and ask for one if it does not come.
        let member_waits = (dropped.rejoin.is_none() && dropped.reoffer_as.is_none())
            .then(|| {
                let name = name.or_else(|| super::auth::member_username(&s.history, peer_key))?;
                let gc = live(&mut s, call_instance)?;
                (gc.my_key.as_str() > peer_key && !gc.departed.contains(&name))
                    .then(|| register(gc, peer_key).map(|r| (r, name)))
                    .flatten()
            })
            .flatten();
        (dropped, member_waits, install)
    };
    // The way back comes on the delivery socket: keep it proving itself meanwhile. (Not
    // in tests: it is process-wide, and would cut every other test's backoffs short.)
    #[cfg(not(test))]
    crate::delivery_link::call_dropped(Instant::now() + Duration::from_secs(120));
    let pair = |username: String| Pair {
        inner: inner.clone(),
        client: client.clone(),
        call_instance: call_instance.to_string(),
        install,
        peer_key: peer_key.to_string(),
        username,
    };
    if let Some((_, (call_id, key_b64))) = dropped.rejoin {
        eng().spawn(super::group_legs::join_leg(
            inner.clone(),
            client.clone(),
            call_instance.to_string(),
            peer_key.to_string(),
            call_id,
            key_b64,
            false,
        ));
    }
    if let Some(name) = dropped.reoffer_as {
        let pair = pair(name);
        eng().spawn(async move {
            // Grace: if the peer meant to leave, their terminal lands within it and marks
            // them departed.
            tokio::time::sleep(Duration::from_millis(LEG_REOFFER_DELAY_MS)).await;
            let cancelled = {
                let mut s = pair.inner.lock().await;
                pair.live(&mut s)
                    .is_none_or(|g| g.departed.contains(&pair.username))
            };
            if !cancelled {
                super::group::establish_group_leg(
                    pair.inner,
                    pair.client,
                    pair.call_instance,
                    pair.peer_key,
                    pair.username,
                    None,
                )
                .await;
            }
        });
    }
    if let Some((recovery, name)) = member_waits {
        eng().spawn(run_member(pair(name), recovery));
    }
}

/// A recovery for the pair with `peer_key`, if none is running: registered, to be run.
pub(crate) fn register(gc: &mut GroupCallCtl, peer_key: &str) -> Option<Recovery> {
    if gc.recovering.contains_key(peer_key) {
        return None;
    }
    let recovery = Recovery::default();
    gc.recovering.insert(peer_key.to_string(), recovery.clone());
    Some(recovery)
}

/// The owner's side: its first round now (the caller awaits it), the rest in a task.
/// `sitting_in`: the room we are in for them already, which that round offers again.
pub(crate) async fn run_owner(
    pair: Pair,
    recovery: Recovery,
    sitting_in: Option<(String, String)>,
) {
    let mut owner = Owner {
        pair,
        recovery,
        room: sitting_in.map(|ticket| Room {
            ticket,
            minted: Instant::now(),
            joined: true,
        }),
        failed: 0,
    };
    let first = owner.round().await;
    eng().spawn(owner.go_on(first));
}

/// The owner's side, its first round after a moment (our own join of the pair's room
/// failed).
async fn run_owner_later(pair: Pair, recovery: Recovery) {
    let owner = Owner {
        pair,
        recovery,
        room: None,
        failed: 0,
    };
    owner.go_on(Round::Wait).await;
}

/// A join of the pair's room failed and nothing else is bringing the pair back: our side
/// does — the owner after a moment, the member as it waits for the owner's room. (Spawned
/// from here, not from `join_leg`: the owner's rounds join rooms themselves.)
pub(crate) fn after_failed_join(pair: Pair, recovery: Recovery, owner: bool) {
    if owner {
        eng().spawn(run_owner_later(pair, recovery));
    } else {
        eng().spawn(run_member(pair, recovery));
    }
}

struct Owner {
    pair: Pair,
    recovery: Recovery,
    room: Option<Room>,
    failed: usize,
}

impl Owner {
    async fn go_on(mut self, mut round: Round) {
        let Some((cadence, mut stop)) = watch(&self.pair).await else {
            return finish(&self.pair, &self.recovery).await;
        };
        loop {
            let pause = match round {
                Round::Done => break,
                Round::Wait => cadence.retry[0],
                Round::Out => {
                    self.failed = 0;
                    cadence.again
                }
                Round::NotOut(began) => {
                    self.failed += 1;
                    cadence.retry[(self.failed - 1).min(cadence.retry.len() - 1)]
                        .saturating_sub(began.elapsed())
                }
            };
            if !wait(pause, &self.recovery, self.failed > 0, &mut stop).await {
                break;
            }
            round = self.round().await;
        }
        finish(&self.pair, &self.recovery).await;
    }

    /// Offer the member our room, freshly stamped, and sit in it.
    async fn round(&mut self) -> Round {
        let p = &self.pair;
        let began = Instant::now();
        let (offers, ticket, post) = {
            let mut s = p.inner.lock().await;
            if !is_current(&s, &p.client) {
                return Round::Done;
            }
            let Some(gc) = p.live(&mut s) else {
                return Round::Done;
            };
            if gc.departed.contains(&p.username) || back(gc, p, &self.recovery) {
                return Round::Done;
            }
            if gc.reoffer_attempts.get(&p.username).copied().unwrap_or(0) >= MAX_LEG_REOFFERS {
                crate::diag!(
                    "[group] {}: {MAX_LEG_REOFFERS} rooms offered, none taken: waiting for them",
                    p.username
                );
                return Round::Done;
            }
            let in_place = gc.legs_added.contains(&p.peer_key);
            let stale = self.room.as_ref().is_none_or(|room| {
                self.recovery.fresh.swap(false, Ordering::SeqCst)
                    || room.minted.elapsed() >= ROOM_MAX_AGE
                    || (room.joined && !in_place)
            });
            if stale {
                let fresh = client_core::call::CallTicket::mint();
                self.room = Some(Room {
                    ticket: (fresh.call_id, fresh.key_b64),
                    minted: Instant::now(),
                    joined: false,
                });
                *self.recovery.delivered_at.lock().unwrap() = None;
                self.recovery.fresh.store(false, Ordering::SeqCst);
            }
            let ticket = self.room.as_ref().expect("minted above").ticket.clone();
            let (group_id, ring_id, coordinator) = (
                gc.group_id.clone(),
                gc.ring_id.clone(),
                gc.coordinator.clone(),
            );
            let post = gc.recover_cadence.post;
            let Some(offers) = seal_group_offer(
                &p.client,
                &mut s,
                &group_id,
                &p.call_instance,
                &ring_id,
                &coordinator,
                &p.username,
                &ticket,
            ) else {
                return Round::Done;
            };
            let _ = s.persist();
            (offers, ticket, post)
        };
        if !posted(&p.client, &offers, post).await {
            self.recovery.offline.store(true, Ordering::SeqCst);
            return Round::NotOut(began);
        }
        self.recovery.offline.store(false, Ordering::SeqCst);
        let room = self.room.as_mut().expect("minted above");
        let join = {
            let mut s = p.inner.lock().await;
            let Some(gc) = p.live(&mut s) else {
                return Round::Done;
            };
            // Heard while the offer was out — it was sealed under the same lock as the
            // check and posted at once, but a post takes its time: nothing more, and no
            // room joined. What went out is inert at the member: a room it is in is refused
            // (a key is used once), a newer one is held behind a leg that is heard.
            if back(gc, p, &self.recovery) {
                return Round::Done;
            }
            gc.my_tickets.insert(p.username.clone(), ticket.clone());
            self.recovery
                .delivered_at
                .lock()
                .unwrap()
                .get_or_insert_with(Instant::now);
            // Our own leg: into the room we offer (replacing one the member never came to).
            let join = !room.joined && gc.used_call_ids.insert(ticket.0.clone());
            if join {
                gc.legs_added.insert(p.peer_key.clone());
                room.joined = true;
            } else {
                // Sitting in it already: a round the member could have answered.
                *gc.reoffer_attempts.entry(p.username.clone()).or_insert(0) += 1;
            }
            join
        };
        if join {
            let in_room = super::group_legs::join_leg(
                p.inner.clone(),
                p.client.clone(),
                p.call_instance.clone(),
                p.peer_key.clone(),
                ticket.0,
                ticket.1,
                true,
            )
            .await;
            // A round counts only once our own leg is in the room it offers: one whose
            // join failed (our joins failing while our posts get out) offered a room
            // nobody could meet us in. It spends nothing, and the same room goes out again
            // on the usual cadence (the member may be waiting in it) and is joined again —
            // its key was never derived (`join_leg`). Counted, three such rounds used to
            // spend the budget, and with the member's asks spent too the pair stayed apart
            // until one of them left the call (internal/NOTES.md, "A dropped pair that
            // never came back").
            if in_room {
                // (Not once the pair is heard: that gave the budget back whole.)
                if let Some(gc) = p
                    .live(&mut *p.inner.lock().await)
                    .filter(|gc| !heard(gc, &p.peer_key))
                {
                    *gc.reoffer_attempts.entry(p.username.clone()).or_insert(0) += 1;
                }
            } else {
                room.joined = false;
            }
        }
        Round::Out
    }
}

/// The member's side: wait for the owner's room; ask for one while none brings the pair
/// back.
pub(crate) async fn run_member(pair: Pair, recovery: Recovery) {
    run_member_paced(pair, recovery, Vec::new()).await
}

/// [`run_member`], its first waits (before the first ask, and after each ask that got out)
/// taken from `first` before the cadence's own: a member coming back into the call asks at
/// once and again soon after (`group_rejoin`).
pub(crate) async fn run_member_paced(pair: Pair, recovery: Recovery, first: Vec<Duration>) {
    let Some((cadence, mut stop)) = watch(&pair).await else {
        return finish(&pair, &recovery).await;
    };
    let mut first = std::collections::VecDeque::from(first);
    let mut failed = 0usize;
    let mut pause = first.pop_front().unwrap_or(cadence.again);
    while wait(pause, &recovery, failed > 0, &mut stop).await {
        let began = Instant::now();
        let offers = {
            let mut s = pair.inner.lock().await;
            if !is_current(&s, &pair.client) {
                break;
            }
            let Some(gc) = pair.live(&mut s) else {
                break;
            };
            if gc.departed.contains(&pair.username) || back(gc, &pair, &recovery) {
                break;
            }
            if gc
                .reoffer_attempts
                .get(&pair.username)
                .copied()
                .unwrap_or(0)
                >= MAX_LEG_REOFFERS
            {
                crate::diag!(
                    "[group] {}: asked {MAX_LEG_REOFFERS} times, no room: waiting for them",
                    pair.username
                );
                break;
            }
            let (group_id, ring_id, coordinator) = (
                gc.group_id.clone(),
                gc.ring_id.clone(),
                gc.coordinator.clone(),
            );
            // Presence: what the owner joins is its own room, never this one.
            let presence = client_core::call::CallTicket::mint();
            let Some(offers) = seal_group_offer(
                &pair.client,
                &mut s,
                &group_id,
                &pair.call_instance,
                &ring_id,
                &coordinator,
                &pair.username,
                &(presence.call_id, presence.key_b64),
            ) else {
                break;
            };
            offers
        };
        if posted(&pair.client, &offers, cadence.post).await {
            failed = 0;
            if let Some(gc) = pair.live(&mut *pair.inner.lock().await) {
                *gc.reoffer_attempts
                    .entry(pair.username.clone())
                    .or_insert(0) += 1;
            }
            pause = first.pop_front().unwrap_or(cadence.again);
        } else {
            failed += 1;
            pause = cadence.retry[(failed - 1).min(cadence.retry.len() - 1)]
                .saturating_sub(began.elapsed());
        }
        recovery.offline.store(failed > 0, Ordering::SeqCst);
    }
    finish(&pair, &recovery).await;
}

/// The call's cadence, and its end.
async fn watch(pair: &Pair) -> Option<(Cadence, tokio::sync::watch::Receiver<bool>)> {
    let mut s = pair.inner.lock().await;
    let gc = pair.live(&mut s)?;
    Some((gc.recover_cadence, gc.stop.subscribe()))
}

/// Out `pause`, or until kicked (the member asked, the pair is heard), or — after a round
/// that did not get out — until the network is back. `false`: the call ended.
async fn wait(
    pause: Duration,
    recovery: &Recovery,
    offline: bool,
    stop: &mut tokio::sync::watch::Receiver<bool>,
) -> bool {
    if *stop.borrow() {
        return false;
    }
    tokio::select! {
        _ = tokio::time::sleep(pause) => true,
        _ = recovery.kick.notified() => true,
        _ = eng().network_back(), if offline => true,
        changed = stop.changed() => changed.is_ok() && !*stop.borrow(),
    }
}

/// Post, bounded: whether any copy reached the relay.
async fn posted(client: &Client, offers: &[client_core::Envelope], within: Duration) -> bool {
    tokio::time::timeout(within, client.post_envelopes_concurrent(offers))
        .await
        .is_ok_and(|results| results.iter().any(Result::is_ok))
}

async fn finish(pair: &Pair, recovery: &Recovery) {
    if let Some(gc) = pair.live(&mut *pair.inner.lock().await) {
        if gc
            .recovering
            .get(&pair.peer_key)
            .is_some_and(|r| r.same(recovery))
        {
            gc.recovering.remove(&pair.peer_key);
        }
    }
}

/// Seal our resume-flagged offer of `ticket` for the pair with `username` (and, on a
/// multi-device account, its other devices), stamped now. `None` when the member is not
/// reachable.
#[allow(clippy::too_many_arguments)]
pub(crate) fn seal_group_offer(
    client: &Arc<Client>,
    s: &mut Session,
    group_id: &str,
    call_instance: &str,
    ring_id: &str,
    coordinator: &GroupCoordinator,
    username: &str,
    ticket: &(String, String),
) -> Option<Vec<client_core::Envelope>> {
    let offer_id = client_core::callstate::random_call_id();
    let created_at = now_secs();
    let ring_expires_at = created_at.saturating_add(client_core::callstate::CALL_RING_TIMEOUT_SECS);
    let expires_at = created_at.saturating_add(client_core::callstate::CALL_SIGNAL_TTL_SECS);
    let member = s
        .history
        .group(group_id)
        .and_then(|g| g.members.iter().find(|m| m.username == username).cloned())?;
    let caller_device_id = s.history.self_device_id();
    let multi = s.multi_device;
    let sess = &mut *s;
    let account = sess.account.as_mut()?;
    let contact = client.member_contact_pinned(account, &member)?;
    let (call_id, key_b64) = ticket;
    let primary = client
        .prepare_group_call_offer_v2(
            account,
            &contact,
            group_id,
            call_instance,
            ring_id,
            &offer_id,
            call_id,
            key_b64,
            created_at,
            ring_expires_at,
            expires_at,
            &caller_device_id,
            &coordinator.username,
            &coordinator.identity_key,
            &coordinator.device_id,
            &coordinator.reply_to_mailbox,
            true,
        )
        .ok()?;
    let mut offers = vec![primary];
    if multi {
        if let Ok(mut extras) = client.extra_group_call_offer_envelopes_v2(
            account,
            &sess.history,
            &contact,
            group_id,
            call_instance,
            ring_id,
            &offer_id,
            call_id,
            key_b64,
            created_at,
            ring_expires_at,
            expires_at,
            &caller_device_id,
            &coordinator.username,
            &coordinator.identity_key,
            &coordinator.device_id,
            &coordinator.reply_to_mailbox,
            true,
        ) {
            offers.append(&mut extras);
        }
    }
    Some(offers)
}
