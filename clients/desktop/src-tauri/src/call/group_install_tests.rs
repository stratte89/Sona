//! One install of a group call is not another (`GroupCallCtl::install`).
//!
//! A call's identity across its members (`call_instance`) is the same every time this
//! device gets into it: pressing "Join call", hanging up before anyone was heard, and
//! pressing it again installs the same call twice. What was left running for the first
//! install — the return's watch (`group_rejoin::probe`), the no-answer timeout, a pair's
//! recovery round, the media pump — used to find the second by `call_instance` alone and
//! act on it: the first press's watch gave up on the second press after a few seconds,
//! left the call for good on this device and rang everyone with a fresh call while the
//! real one ran (found 2026-12-12).

use std::sync::atomic::Ordering::Relaxed;
use std::time::Duration;

use client_core::groupcall::GroupCallEvent;
use tokio::sync::mpsc;

use super::group_control::spawn_group_no_answer_timeout;
use super::group_end::group_call_hangup_inner;
use super::group_media_tests::{channel, page, settle};
use super::group_pump::Pump;
use super::group_recover::{register, run_owner, CADENCE};
use super::group_recover_mesh::*;
use super::group_stage::GroupStage;
use super::group_test_mesh::*;
use crate::call::system::switches_tests::a_group_call;
use crate::engine::observed;
use crate::*;

/// Which install of a call a session holds (its `connected` map is made per install).
fn which(call: &GroupCallCtl) -> usize {
    Arc::as_ptr(&call.connected) as usize
}

/// A member who left presses "Join call"; nobody answers within a moment and the member
/// hangs up (the button offers the call again), then presses it again. The first press's
/// watch comes due while the second is still getting in: it must leave the second alone —
/// not end it, not tell the members we are not coming, not mark the call over, not ring a
/// fresh call. `long_ago`: the belief's last word is old (the watch's first look would
/// call it over); otherwise it is fresh (its 20 s look would give up on it).
async fn second_press_survives_the_first(long_ago: bool) {
    let mesh = mesh(CADENCE).await;
    let k = (0..3).find(|&k| k != mesh.alice()).unwrap();
    mesh.leave(k, false).await;
    // The others do not answer our return (a slow path: nothing of theirs gets through).
    for j in (0..3).filter(|&j| j != k) {
        let gc = mesh.nodes[j].dev.inner.lock().await.group_call.take();
        drop(gc);
    }
    let dev = &mesh.nodes[k].dev;
    observed::take();
    let first = mesh
        .rejoin(k, CADENCE, |_, r| {
            r.probe = Duration::from_secs(1);
            r.give_up = Duration::from_secs(2);
        })
        .await;
    // Its watch running (as on the engine's runtime, at once).
    tokio::time::sleep(Duration::from_millis(100)).await;
    // Hung up before anyone was heard: the call is offered to join again.
    group_call_hangup_inner(&dev.inner).await.expect("hung up");
    assert!(mesh.seen(k).await.is_some(), "not offered again");
    let second = mesh
        .rejoin(k, CADENCE, |seen, r| {
            if long_ago {
                seen.heard_at = now_secs() - 120;
            }
            r.probe = Duration::from_secs(30);
            r.give_up = Duration::from_secs(60);
        })
        .await;
    let installed = dev.inner.lock().await.group_call.as_ref().map(which);
    assert!(installed.is_some());
    // Past the first press's give-up.
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(
        !first.await.unwrap(),
        "the first press's watch called the call over"
    );
    let s = dev.inner.lock().await;
    assert_eq!(
        s.group_call.as_ref().map(which),
        installed,
        "the second press was ended by the first press's watch"
    );
    assert!(
        !s.group_seen.is_over(&mesh.g.ring.call_instance),
        "the call was marked over for good"
    );
    drop(s);
    let said = observed::take();
    assert!(
        !said.iter().any(|e| e.contains(r#""kind":"rejoin_over""#)
            || e.contains("Couldn't get into the call")
            || e.contains(r#""kind":"ended""#)),
        "the page was told the second press ended: {said:?}"
    );
    second.abort();
}

#[tokio::test]
async fn a_second_join_is_not_called_over_by_the_first_s_watch() {
    second_press_survives_the_first(true).await;
}

#[tokio::test]
async fn a_second_join_is_not_given_up_on_by_the_first_s_watch() {
    second_press_survives_the_first(false).await;
}

/// The no-answer timeout armed when we joined the call belongs to that install: we were
/// in, left, and are getting back in (a rejoin, no timeout of its own) when the ring's
/// deadlines pass — the old timer must not end the return as "Unanswered".
#[tokio::test]
async fn the_join_s_no_answer_timer_leaves_a_later_return_alone() {
    let g = group(client_core::callstate::CALL_RING_TIMEOUT_SECS);
    let bob = device(&g, "bob", BOB);
    let mut ring = g.ring.clone();
    let now = now_secs();
    ring.deadline = GroupRingDeadline {
        created_at: now,
        ring_expires_at: now + 1,
        expires_at: now + 3,
    };
    bob.in_call(&g, &ring).await;
    spawn_group_no_answer_timeout(
        bob.inner.clone(),
        bob.client.clone(),
        ring.call_instance.clone(),
    );
    tokio::time::sleep(Duration::from_millis(200)).await;
    // We were heard in it, and left.
    {
        let mut s = bob.inner.lock().await;
        let gc = s.group_call.take().unwrap();
        gc.clock.heard();
        let _ = gc.stop.send(true);
    }
    // Back in: a return, nobody heard yet.
    bob.in_call(&g, &ring).await;
    let installed = {
        let mut s = bob.inner.lock().await;
        let gc = s.group_call.as_mut().unwrap();
        gc.rejoin = Some(Default::default());
        which(gc)
    };
    let past = ring.deadline.expires_at + 2;
    while now_secs() < past {
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let s = bob.inner.lock().await;
    assert_eq!(
        s.group_call.as_ref().map(which),
        Some(installed),
        "the old install's no-answer timer ended our return"
    );
    let events: Vec<String> = s
        .history
        .group(&g.group_id)
        .map(|g| g.messages.iter().map(|m| m.body.clone()).collect())
        .unwrap_or_default();
    assert!(
        !events.iter().any(|e| e.contains("Unanswered")),
        "{events:?}"
    );
}

/// A pair's recovery round of the first install, its offer still on its way to the relay
/// when that install ends and the next one of the same call is installed: when the post
/// returns, the round does nothing to the new install (no room joined, no ticket taken).
#[tokio::test]
async fn a_recovery_round_of_one_install_does_not_act_on_the_next() {
    let Pair {
        g,
        owner,
        peer,
        peer_name,
        ..
    } = real_pair();
    owner.in_call(&g, &g.ring).await;
    owner.asked.hold_posts();
    let pair = {
        let mut s = owner.inner.lock().await;
        let gc = s.group_call.as_mut().unwrap();
        let recovery = register(gc, &peer.key).unwrap();
        let pair = super::group_recover::Pair {
            inner: owner.inner.clone(),
            client: owner.client.clone(),
            call_instance: g.ring.call_instance.clone(),
            install: gc.install,
            peer_key: peer.key.clone(),
            username: peer_name.to_string(),
        };
        (pair, recovery)
    };
    let round = tokio::spawn(run_owner(pair.0, pair.1, None));
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while owner.asked.holding.load(Relaxed) == 0 {
        assert!(tokio::time::Instant::now() < deadline, "no offer posted");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    // The install ends; the call is installed again.
    {
        let gc = owner.inner.lock().await.group_call.take().unwrap();
        let _ = gc.stop.send(true);
    }
    owner.in_call(&g, &g.ring).await;
    owner.asked.let_posts_in();
    let _ = round.await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    let s = owner.inner.lock().await;
    let gc = s.group_call.as_ref().unwrap();
    assert!(
        !gc.my_tickets.contains_key(peer_name)
            && !gc.legs_added.contains(&peer.key)
            && gc.used_call_ids.is_empty()
            && !gc.recovering.contains_key(&peer.key),
        "the old install's round acted on the new one"
    );
    assert!(
        owner.asked.rooms.lock().unwrap().is_empty(),
        "a room joined for the old install's round"
    );
}

/// The media pump of an install that ended goes on reading its engine's last events: they
/// are not the next install's — a leg it reports connected does not count as heard there,
/// and its engine's end does not end the next install.
#[tokio::test]
async fn an_ended_install_s_pump_leaves_the_next_install_alone() {
    let g = group(client_core::callstate::CALL_RING_TIMEOUT_SECS);
    let dev = device(&g, "bob", BOB);
    let first = {
        let mut call = a_group_call("ring", crate::call::switches::CallMedia::inert());
        call.call_instance = g.ring.call_instance.clone();
        call.ring_id = g.ring.ring_id.clone();
        call.group_id = g.group_id.clone();
        call.coordinator = g.ring.coordinator.clone();
        call.deadline = g.ring.deadline;
        call.my_key = BOB.into();
        call
    };
    let (events, rx) = mpsc::unbounded_channel();
    let pump = Pump {
        inner: dev.inner.clone(),
        client: dev.client.clone(),
        call_instance: first.call_instance.clone(),
        install: first.install,
        ring_id: first.ring_id.clone(),
        connected: first.connected.clone(),
        gains: first.gains.clone(),
        caps: first.peer_caps.clone(),
        stage: GroupStage::new(false),
        toggles: first.media.toggles.clone(),
        ui: channel().0,
        on: false,
        window: Duration::from_secs(120),
        drop_grace: Duration::from_millis(30),
    };
    tokio::spawn(pump.run(rx));
    // The first install ended (hung up); the call is installed again, as a return.
    drop(first);
    dev.in_call(&g, &g.ring).await;
    let installed = {
        let mut s = dev.inner.lock().await;
        let gc = s.group_call.as_mut().unwrap();
        gc.rejoin = Some(Default::default());
        which(gc)
    };
    page();
    events
        .send(GroupCallEvent::PeerConnected {
            peer_key: CAROL.into(),
        })
        .unwrap();
    settle().await;
    events.send(GroupCallEvent::Ended).unwrap();
    settle().await;
    let s = dev.inner.lock().await;
    let gc = s.group_call.as_ref();
    assert_eq!(gc.map(which), Some(installed), "the old pump ended it");
    let gc = gc.unwrap();
    assert!(
        !gc.clock.ever_heard() && gc.connected.lock().unwrap().is_empty(),
        "the old pump's leg counted as heard in the new install"
    );
    drop(s);
    assert!(page().is_empty(), "the page heard the old pump");
}
