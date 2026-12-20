//! A pair leg dropping and coming back (`group_legs`): the owner's re-offer, the other
//! side's rejoin, and their neighbours — through the real `establish_group_leg`, the real
//! offer handler, and `leg_dropped` (the media pump's `PeerLeft`), with a stand-in relay per
//! device that records which rooms each asks to join and which envelopes it posts. Where an
//! offer travels between the two, it is sealed by one real account and opened by the other.

use super::group_legs::{join_leg, leg_dropped, LegDropped};
use super::group_signal::handle_group_answer_signal;
use super::group_test_mesh::*;
use crate::engine::observed;
use crate::*;
use client_core::callstate::{CallTerminalReason, CALL_RING_TIMEOUT_SECS};

/// The pair's leg is up on both ends, as the call left it: one room, `room`, used once.
async fn leg_up(p: &Pair, room: &Ticket) {
    p.owner.in_call(&p.g, &p.g.ring).await;
    p.peer.in_call(&p.g, &p.g.ring).await;
    {
        let mut s = p.owner.inner.lock().await;
        let call = s.group_call.as_mut().unwrap();
        call.legs_added.insert(p.peer.key.clone());
        call.used_call_ids.insert(room.0.clone());
        call.my_tickets.insert(p.peer_name.into(), room.clone());
    }
    let mut s = p.peer.inner.lock().await;
    let call = s.group_call.as_mut().unwrap();
    call.legs_added.insert(p.owner.key.clone());
    call.used_call_ids.insert(room.0.clone());
}

/// The owner's side noticed the drop and, after the grace, re-offered: what the media pump
/// does. Returns the fresh room.
async fn owner_reoffers(p: &Pair) -> String {
    let dropped = leg_dropped(
        &mut *p.owner.inner.lock().await,
        &p.g.ring.call_instance,
        &p.peer.key,
        Some(p.peer_name.into()),
    );
    assert_eq!(dropped.reoffer_as.as_deref(), Some(p.peer_name));
    establish_group_leg(
        p.owner.inner.clone(),
        p.owner.client.clone(),
        p.g.ring.call_instance.clone(),
        p.peer.key.clone(),
        p.peer_name.into(),
        None,
    )
    .await;
    let s = p.owner.inner.lock().await;
    s.group_call.as_ref().unwrap().my_tickets[p.peer_name]
        .0
        .clone()
}

/// The other side's leg ends now: what the media pump does with `PeerLeft`.
async fn peer_notices(p: &Pair) -> LegDropped {
    let dropped = leg_dropped(
        &mut *p.peer.inner.lock().await,
        &p.g.ring.call_instance,
        &p.owner.key,
        Some(p.owner_name.into()),
    );
    // The room is already taken for the pair, under the lock; what the pump spawns is the
    // join.
    if let Some((_, (call_id, key_b64))) = dropped.rejoin.clone() {
        join_leg(
            p.peer.inner.clone(),
            p.peer.client.clone(),
            p.g.ring.call_instance.clone(),
            p.owner.key.clone(),
            call_id,
            key_b64,
            false,
        )
        .await;
    }
    dropped
}

/// The fault: the owner's side of a leg dies first (its network went); it re-offers a fresh
/// room after the grace, and that offer reaches the other side while its leg still looks
/// up — the relay has not given up on the owner's old socket yet. The ticket used to be
/// dropped on the floor (`legs_added` still held the owner), and when the other side then
/// noticed the drop it waited, as the non-owner, for an offer that had already come: the
/// pair never came back. Now it is held, and taken at that moment: both ends meet in the
/// fresh room.
#[tokio::test]
async fn an_owners_reoffer_before_we_notice_the_drop_brings_the_pair_back() {
    let p = real_pair();
    leg_up(&p, &ticket()).await;
    let fresh = owner_reoffers(&p).await;
    let posted = p.owner.take_posted();
    assert_eq!(posted.len(), 1, "one re-offer");
    // Handled — held — before `receive` returns: nothing of it is left to a spawned task.
    p.peer.receive(posted[0].clone()).await;
    assert!(
        p.peer.asked.rooms.lock().unwrap().is_empty(),
        "joined before its own leg ended"
    );
    peer_notices(&p).await;
    assert_eq!(p.owner.rooms(1).await, vec![fresh.clone()]);
    assert_eq!(
        p.peer.rooms(1).await,
        vec![fresh],
        "the other end never joined the owner's fresh room"
    );
}

/// Neighbour: the owner is asked for the pair twice at once — its own re-offer after the
/// drop, and the member's own new offer (it rejoined) — while the first is still being
/// posted. Two rooms used to be minted and offered, and the two ends could each take a
/// different one and wait apart for the rest of the call. One room now, offered once, and
/// joined from both ends.
#[tokio::test]
async fn two_asks_for_the_same_pair_mint_one_room() {
    let p = real_pair();
    leg_up(&p, &ticket()).await;
    // The leg is gone on the owner's side.
    let _ = leg_dropped(
        &mut *p.owner.inner.lock().await,
        &p.g.ring.call_instance,
        &p.peer.key,
        Some(p.peer_name.into()),
    );
    let establish = |theirs: Option<Ticket>| {
        establish_group_leg(
            p.owner.inner.clone(),
            p.owner.client.clone(),
            p.g.ring.call_instance.clone(),
            p.peer.key.clone(),
            p.peer_name.into(),
            theirs,
        )
    };
    tokio::join!(establish(None), establish(Some(ticket())));
    let posted = p.owner.take_posted();
    assert_eq!(posted.len(), 1, "two rooms offered for one pair");
    let fresh = {
        let s = p.owner.inner.lock().await;
        s.group_call.as_ref().unwrap().my_tickets[p.peer_name]
            .0
            .clone()
    };
    assert_eq!(p.owner.rooms(1).await, vec![fresh.clone()]);
    // The other side, having already noticed, joins what it was offered: the same room.
    let _ = peer_notices(&p).await;
    p.peer.receive(posted[0].clone()).await;
    assert_eq!(p.peer.rooms(1).await, vec![fresh]);
}

/// Neighbour: a re-offer for a pair whose leg is healthy (it never drops). It must not
/// tear the leg down, and it is not kept for ever: the newest replaces an older one, it
/// expires after one signal lifetime, and the owner leaving the call drops it.
#[tokio::test]
async fn a_reoffer_for_a_healthy_leg_is_held_not_acted_on_and_not_kept() {
    let g = group(CALL_RING_TIMEOUT_SECS);
    let bob = device(&g, "bob", BOB);
    bob.in_call(&g, &g.ring).await;
    bob.inner
        .lock()
        .await
        .group_call
        .as_mut()
        .unwrap()
        .legs_added
        .insert(DAVE.into());
    let resume = |t: &Ticket| {
        let mut o = offer(&g.group_id, &g.ring, "dave", DAVE, t);
        if let InboundEvent::GroupCallOfferedV2 { resume, .. } = &mut o {
            *resume = true;
        }
        o
    };
    let (older, newer) = (ticket(), ticket());
    bob.deliver(resume(&older)).await;
    bob.deliver(resume(&newer)).await;
    {
        let s = bob.inner.lock().await;
        let call = s.group_call.as_ref().unwrap();
        assert!(
            call.legs_added.contains(DAVE),
            "the healthy leg was torn down"
        );
        assert_eq!(
            call.held_reoffers[DAVE].call_id, newer.0,
            "the newest is kept"
        );
        assert!(call.held_reoffers[DAVE].until <= now_secs() + 60);
    }
    assert!(bob.asked.rooms.lock().unwrap().is_empty(), "acted on");
    // Expired by the time the leg ends: not used, and gone.
    bob.inner
        .lock()
        .await
        .group_call
        .as_mut()
        .unwrap()
        .held_reoffers
        .get_mut(DAVE)
        .unwrap()
        .until = now_secs() - 1;
    let dropped = leg_dropped(
        &mut *bob.inner.lock().await,
        &g.ring.call_instance,
        DAVE,
        Some("dave".into()),
    );
    assert_eq!(dropped, LegDropped::default(), "Bob does not own the pair");
    assert!(bob
        .inner
        .lock()
        .await
        .group_call
        .as_ref()
        .unwrap()
        .held_reoffers
        .is_empty());
    // Held again; then Dave leaves the call: nothing of his is kept to rejoin.
    bob.inner
        .lock()
        .await
        .group_call
        .as_mut()
        .unwrap()
        .legs_added
        .insert(DAVE.into());
    bob.deliver(resume(&ticket())).await;
    let leave = terminal(&g, DAVE, CallTerminalReason::DeclinedHere);
    handle_group_answer_signal(&bob.inner, &bob.client, leave).await;
    let s = bob.inner.lock().await;
    assert!(s.group_call.as_ref().unwrap().held_reoffers.is_empty());
}

/// Neighbour: a re-offer after we have left the call — silent (`resume`) or a member's new
/// offer — finds no call to join and rings nothing.
#[tokio::test]
async fn a_reoffer_after_we_left_the_call_does_nothing() {
    let g = group(CALL_RING_TIMEOUT_SECS);
    let bob = device(&g, "bob", BOB);
    bob.in_call(&g, &g.ring).await;
    let _ = group_call_hangup_inner(&bob.inner).await;
    assert!(bob.inner.lock().await.group_call.is_none());
    observed::take();
    let mut silent = offer(&g.group_id, &g.ring, "dave", DAVE, &ticket());
    if let InboundEvent::GroupCallOfferedV2 { resume, .. } = &mut silent {
        *resume = true;
    }
    bob.deliver(silent).await;
    bob.deliver(offer(&g.group_id, &g.ring, "dave", DAVE, &ticket()))
        .await;
    nothing_rang();
    let s = bob.inner.lock().await;
    assert!(s.group_call.is_none() && s.group_incoming.is_none());
    assert!(bob.asked.rooms.lock().unwrap().is_empty());
}

/// The owner's rooms arrive out of order — the newer one first (a device that was offline
/// is handed its queued offers together, and nothing promises their order). The newer room
/// is the owner's: the one it is waiting in. "Newer" is the owner's own stamp on the offer,
/// not the order they happened to be handled in; with equal stamps, the later delivery.
#[tokio::test]
async fn the_owners_newest_room_is_kept_whatever_order_its_offers_come_in() {
    let g = group(CALL_RING_TIMEOUT_SECS);
    let bob = device(&g, "bob", BOB);
    bob.in_call(&g, &g.ring).await;
    bob.inner
        .lock()
        .await
        .group_call
        .as_mut()
        .unwrap()
        .legs_added
        .insert(DAVE.into());
    let now = now_secs();
    let (newer, older, same) = (ticket(), ticket(), ticket());
    bob.deliver(offer_at(
        &g.group_id,
        &g.ring,
        "dave",
        DAVE,
        &newer,
        now,
        true,
    ))
    .await;
    bob.deliver(offer_at(
        &g.group_id,
        &g.ring,
        "dave",
        DAVE,
        &older,
        now - 10,
        true,
    ))
    .await;
    let held = |bob: &Device| {
        let inner = bob.inner.clone();
        async move {
            let s = inner.lock().await;
            let call = s.group_call.as_ref().unwrap();
            call.held_reoffers
                .get(DAVE)
                .map(|held| held.call_id.clone())
        }
    };
    assert_eq!(
        held(&bob).await,
        Some(newer.0.clone()),
        "the older room replaced the newer"
    );
    bob.deliver(offer_at(
        &g.group_id,
        &g.ring,
        "dave",
        DAVE,
        &same,
        now,
        true,
    ))
    .await;
    assert_eq!(
        held(&bob).await,
        Some(same.0),
        "equal stamps: the later delivery"
    );
}

/// **A2.** The member took the owner's room, and the owner had already moved on to a newer
/// one (an older offer came in first: a device back from an outage is handed its queued
/// offers together). The member's leg to the older room is never heard and never drops —
/// a leg is dropped for silence only once it has been heard — so the newer room used to be
/// held behind it for good, and the pair waited apart. A newer room is taken at once while
/// the peer has never been heard on ours; never an older one; and once the pair is heard
/// where it is, a newer one is held as before.
#[tokio::test]
async fn a_newer_room_is_taken_while_the_owner_was_never_heard_in_ours() {
    let g = group(CALL_RING_TIMEOUT_SECS);
    let bob = device(&g, "bob", BOB);
    bob.asked.admit_joins();
    bob.in_call(&g, &g.ring).await;
    let now = now_secs();
    let (older, newer, oldest, newest) = (ticket(), ticket(), ticket(), ticket());
    let from_dave =
        |room: &Ticket, at: u64| offer_at(&g.group_id, &g.ring, "dave", DAVE, room, at, true);
    bob.deliver(from_dave(&older, now - 20)).await;
    assert_eq!(bob.rooms(1).await, sorted(vec![older.0.clone()]));
    bob.deliver(from_dave(&newer, now - 10)).await;
    assert_eq!(
        bob.rooms(2).await,
        sorted(vec![older.0.clone(), newer.0.clone()]),
        "the newer room was held behind one Dave was never heard in"
    );
    bob.deliver(from_dave(&oldest, now - 30)).await;
    assert_eq!(
        bob.rooms(3).await,
        sorted(vec![older.0.clone(), newer.0.clone()]),
        "went back to an older room"
    );
    let held_any = |bob: &Device| {
        let inner = bob.inner.clone();
        async move {
            let s = inner.lock().await;
            s.group_call
                .as_ref()
                .unwrap()
                .held_reoffers
                .contains_key(DAVE)
        }
    };
    assert!(!held_any(&bob).await, "an older room kept to go back to");
    // Heard where it is: a newer room waits for that leg to end.
    bob.inner
        .lock()
        .await
        .group_call
        .as_ref()
        .unwrap()
        .connected
        .lock()
        .unwrap()
        .insert(DAVE.into(), "dave".into());
    bob.deliver(from_dave(&newest, now)).await;
    assert_eq!(
        bob.rooms(3).await,
        sorted(vec![older.0.clone(), newer.0.clone()]),
        "a pair that is heard was moved"
    );
    let s = bob.inner.lock().await;
    let held = &s.group_call.as_ref().unwrap().held_reoffers;
    assert_eq!(held.get(DAVE).map(|h| h.call_id.clone()), Some(newest.0));
}
