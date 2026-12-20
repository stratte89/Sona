//! One account in a group call on two devices: the newer takes the call over
//! (`group_takeover`). In the call of three of `group_recover_mesh` with one member's account
//! on a second, linked device (the mesh's last node): real accounts on both devices, their own
//! roster and sessions, real sealing of the self-sync terminal, the real self-sync, offer and
//! terminal handlers; the engines and mailboxes played.

use std::sync::Arc;
use std::time::Duration;

use client_core::callstate::{CallTerminalReason, CALL_RING_TIMEOUT_SECS, CALL_SIGNAL_TTL_SECS};
use client_core::groupcall::GroupCallEvent;
use serde_json::json;

use super::group_recover::{Cadence, CADENCE};
use super::group_recover_mesh::*;
use super::group_seen::SeenCall;
use super::group_test_mesh::*;
use crate::engine::observed;
use crate::*;

/// A device on 0.1.70: it does not hand a call over.
const OLD: Cadence = Cadence {
    redirect: false,
    ..CADENCE
};

fn quick(_: &mut SeenCall, r: &mut super::group_rejoin::Rejoin) {
    r.probe = Duration::from_secs(6);
    r.give_up = Duration::from_secs(12);
}

/// The call of three, `name`'s account also on a linked device (the last node) not in it.
/// Returns the mesh, the index of `name`'s device in the call (A) and of the linked one (B).
async fn with_second_device(name: &str, cadence: Cadence) -> (Arc<Mesh>, usize, usize) {
    let mesh = mesh_of_with(3, cadence, false, CALL_RING_TIMEOUT_SECS, Some(name)).await;
    let a = mesh
        .nodes
        .iter()
        .position(|n| n.name == name && n.device_id == client_core::PRIMARY_DEVICE_ID)
        .unwrap();
    (mesh.clone(), a, mesh.nodes.len() - 1)
}

/// The members in the call other than A (by index: the mesh's linked device is the last).
fn others(mesh: &Mesh, a: usize) -> Vec<usize> {
    (0..mesh.nodes.len() - 1).filter(|&j| j != a).collect()
}

/// B was rung for the call and saw it answered on A: it believes the call runs, its account
/// in it ("Join call" on B).
async fn rung_and_answered_on_a(mesh: &Mesh, a: usize, b: usize) {
    let mut s = mesh.nodes[b].dev.inner.lock().await;
    let offers = others(mesh, a)
        .into_iter()
        .map(|j| {
            let t = ticket();
            (
                mesh.nodes[j].dev.key.clone(),
                (mesh.nodes[j].name.clone(), t.0, t.1),
            )
        })
        .collect();
    let offer = PendingGroupOffer {
        call_instance: mesh.g.ring.call_instance.clone(),
        ring_id: mesh.g.ring.ring_id.clone(),
        ring_handle: "ring".into(),
        group_id: mesh.g.group_id.clone(),
        group_name: "G".into(),
        rang_by_username: "alice".into(),
        coordinator: mesh.g.ring.coordinator.clone(),
        deadline: mesh.g.ring.deadline,
        offers,
        peer_caps: Default::default(),
    };
    super::group_seen::ring_over(&mut s, &offer, true);
}

/// What A's device does when its engine stops, played: its legs end at the members' ends
/// (the media pumps see them go). And B's controls delivered as they are queued — the
/// self-sync terminal goes through the durable outbox. (A's are not: it must say nothing.)
/// Runs until aborted.
fn deliveries(mesh: &Arc<Mesh>, a: usize, b: usize) -> tokio::task::JoinHandle<()> {
    let mesh = mesh.clone();
    tokio::spawn(async move {
        let mut gone = false;
        loop {
            mesh.flush_controls(b).await;
            let left = mesh.nodes[a].dev.inner.lock().await.group_call.is_none();
            if left && !gone {
                gone = true;
                mesh.legs_gone(a).await;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
}

/// Until B is heard by every member in the call and A by none, every member knows it, and
/// no recovery runs (bounded).
async fn moved_to(mesh: &Mesh, a: usize, b: usize, within: Duration) {
    let deadline = tokio::time::Instant::now() + within;
    loop {
        let heard = {
            let e = mesh.engines.lock().unwrap();
            others(mesh, a)
                .iter()
                .all(|&j| e.heard.contains(&pair(j, b)) && !e.heard.contains(&pair(j, a)))
        };
        let mut known = heard;
        for j in others(mesh, a) {
            let s = mesh.nodes[j].dev.inner.lock().await;
            let call = s.group_call.as_ref().unwrap();
            let connected = call.connected.lock().unwrap();
            known &= connected.contains_key(&mesh.nodes[b].dev.key)
                && !connected.contains_key(&mesh.nodes[a].dev.key)
                && call.recovering.is_empty();
        }
        if known && mesh.running().await == 0 {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the call never moved to B: heard {:?}",
            mesh.engines.lock().unwrap().heard
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// B presses "Join call" while A is in the call: A hands it over — no leave to anybody, its
/// page told the call moved, "Join call" on A — and the members have B in it, never both for
/// long, never the member gone: nobody marks them as having left, nothing of the others'
/// call is touched, nothing rings.
async fn b_takes_the_call(name: &str, elsewhere: bool) -> (Arc<Mesh>, usize, usize) {
    let (mesh, a, b) = with_second_device(name, CADENCE).await;
    rung_and_answered_on_a(&mesh, a, b).await;
    observed::take();
    let feed = deliveries(&mesh, a, b);
    let watch = mesh
        .rejoin(b, CADENCE, |seen, r| {
            seen.elsewhere = elsewhere;
            quick(seen, r);
        })
        .await;
    moved_to(&mesh, a, b, Duration::from_secs(15)).await;
    assert!(!watch.await.unwrap(), "B's way in was given up on");
    feed.abort();
    let account = mesh.nodes[a].name.clone();
    {
        let s = mesh.nodes[a].dev.inner.lock().await;
        assert!(s.group_call.is_none(), "A is still in the call");
        assert!(
            s.history.call_outbox_due(now_secs()).is_empty(),
            "A told someone something"
        );
    }
    let seen = mesh.seen(a).await.expect("no Join call on A");
    assert!(seen.elsewhere, "A does not know its account is in it");
    for j in others(&mesh, a) {
        let s = mesh.nodes[j].dev.inner.lock().await;
        let call = s.group_call.as_ref().unwrap();
        assert!(!call.departed.contains(&account), "{j} has them as gone");
    }
    {
        let e = mesh.engines.lock().unwrap();
        let rest = others(&mesh, a);
        let p = pair(rest[0], rest[1]);
        assert!(e.heard.contains(&p), "the others' pair dropped");
        assert_eq!(
            e.connects.get(&p).copied().unwrap_or(0),
            0,
            "the others' pair"
        );
    }
    let page = observed::take();
    assert!(
        page.iter().any(|e| e.contains(r#""kind":"moved""#)),
        "A's page not told: {page:?}"
    );
    assert!(
        page.iter().all(|e| !e.contains(r#""kind":"incoming""#)),
        "rang: {page:?}"
    );
    (mesh, a, b)
}

#[tokio::test]
async fn joining_on_the_second_device_moves_the_call_there() {
    b_takes_the_call("bob", true).await;
    b_takes_the_call("carol", true).await;
}

/// The same when B did not know A had answered (no pause for A to go first): B's legs may
/// come up while A's are still there; A's go when it hears, and nobody is shown leaving.
#[tokio::test]
async fn joining_on_the_second_device_moves_it_without_the_pause_too() {
    b_takes_the_call("bob", false).await;
}

/// A started the call: after the move its device still decides the answers of members
/// still ringing (their claims go to it), as when a starter leaves a call others are in.
#[tokio::test]
async fn the_starter_moving_its_call_keeps_deciding_answers() {
    let (mesh, a, _) = b_takes_the_call("alice", true).await;
    let mut s = mesh.nodes[a].dev.inner.lock().await;
    assert!(
        super::group_leave::arbitrating(
            &mut s,
            &mesh.g.group_id,
            &mesh.g.ring.call_instance,
            &mesh.g.ring.ring_id
        ),
        "nobody decides the answers of members still ringing"
    );
}

/// A shared its screen when B took the call: the share is switched off first — its
/// viewers see it stop — and A's legs close a moment after.
#[tokio::test]
async fn a_share_on_the_old_device_stops_before_it_leaves() {
    let (mesh, a, b) = with_second_device("bob", CADENCE).await;
    let screen = {
        let s = mesh.nodes[a].dev.inner.lock().await;
        let toggles = &s.group_call.as_ref().unwrap().media.toggles;
        toggles
            .screen_on
            .store(true, std::sync::atomic::Ordering::Relaxed);
        toggles.screen_on.clone()
    };
    let mut stopped = mesh.nodes[a]._stop.subscribe();
    let (call_instance, ring_id) = (
        mesh.g.ring.call_instance.clone(),
        mesh.g.ring.ring_id.clone(),
    );
    notice(&mesh, a, b, &call_instance, &ring_id, now_secs()).await;
    assert!(mesh.nodes[a].dev.inner.lock().await.group_call.is_none());
    assert!(
        !screen.load(std::sync::atomic::Ordering::Relaxed),
        "still sharing"
    );
    assert!(!*stopped.borrow_and_update(), "its legs closed at once");
    tokio::time::timeout(Duration::from_secs(2), stopped.changed())
        .await
        .expect("its legs never closed")
        .unwrap();
    assert!(*stopped.borrow());
}

/// B's self-sync terminal for the call, as A's delivery loop hands it over (`said_at`: when
/// B says it said it).
async fn notice(mesh: &Mesh, a: usize, b: usize, call_instance: &str, ring_id: &str, said_at: u64) {
    super::self_signal::handle_self_call_terminal(
        &mesh.nodes[a].dev.inner,
        InboundEvent::SelfCallTerminalV2 {
            sender_identity_key: mesh.nodes[b].dev.key.clone(),
            call_instance_id: call_instance.into(),
            offer_id: ring_id.into(),
            reason: CallTerminalReason::AnsweredElsewhere,
            actor_device_id: mesh.nodes[b].device_id.clone(),
            expires_at: said_at + CALL_SIGNAL_TTL_SECS,
        },
    )
    .await;
}

/// What A acts on, and what it does not: only our own device's word, naming itself, about
/// the very call A is in, said after A got into it.
#[tokio::test]
async fn only_our_own_newer_word_about_this_call_moves_it() {
    let (mesh, a, b) = with_second_device("bob", CADENCE).await;
    let (call, ring) = (
        mesh.g.ring.call_instance.clone(),
        mesh.g.ring.ring_id.clone(),
    );
    let in_call = |m: &Arc<Mesh>| {
        let m = m.clone();
        async move { m.nodes[a].dev.inner.lock().await.group_call.is_some() }
    };
    // Said before A got in (a late copy of something settled).
    notice(&mesh, a, b, &call, &ring, now_secs() - 30).await;
    assert!(in_call(&mesh).await, "a stale word moved it");
    // Another call's ring.
    notice(
        &mesh,
        a,
        b,
        &call,
        &client_core::callstate::random_call_id(),
        now_secs(),
    )
    .await;
    assert!(in_call(&mesh).await, "another ring moved it");
    // A member — not one of our devices — saying it.
    let member = others(&mesh, a)[0];
    super::self_signal::handle_self_call_terminal(
        &mesh.nodes[a].dev.inner,
        InboundEvent::SelfCallTerminalV2 {
            sender_identity_key: mesh.nodes[member].dev.key.clone(),
            call_instance_id: call.clone(),
            offer_id: ring.clone(),
            reason: CallTerminalReason::AnsweredElsewhere,
            actor_device_id: "0".into(),
            expires_at: now_secs() + CALL_SIGNAL_TTL_SECS,
        },
    )
    .await;
    assert!(in_call(&mesh).await, "a member moved it");
    // Our device naming another device than itself.
    super::self_signal::handle_self_call_terminal(
        &mesh.nodes[a].dev.inner,
        InboundEvent::SelfCallTerminalV2 {
            sender_identity_key: mesh.nodes[b].dev.key.clone(),
            call_instance_id: call.clone(),
            offer_id: ring.clone(),
            reason: CallTerminalReason::AnsweredElsewhere,
            actor_device_id: client_core::callstate::random_call_id(),
            expires_at: now_secs() + CALL_SIGNAL_TTL_SECS,
        },
    )
    .await;
    assert!(
        in_call(&mesh).await,
        "a word naming another device moved it"
    );
    // A decline on our other device is no answer.
    super::self_signal::handle_self_call_terminal(
        &mesh.nodes[a].dev.inner,
        InboundEvent::SelfCallTerminalV2 {
            sender_identity_key: mesh.nodes[b].dev.key.clone(),
            call_instance_id: call.clone(),
            offer_id: ring.clone(),
            reason: CallTerminalReason::DeclinedElsewhere,
            actor_device_id: mesh.nodes[b].device_id.clone(),
            expires_at: now_secs() + CALL_SIGNAL_TTL_SECS,
        },
    )
    .await;
    assert!(in_call(&mesh).await, "a decline moved it");
    // And the real thing does.
    notice(&mesh, a, b, &call, &ring, now_secs()).await;
    assert!(!in_call(&mesh).await, "it did not move");
}

/// Both devices press Join at the same moment: each hears the other, and exactly one keeps
/// the call — the one with the smaller device id, as each decides from the other's word.
#[tokio::test]
async fn two_devices_joining_at_once_leave_exactly_one_in_the_call() {
    let (mesh, a, b) = with_second_device("bob", CADENCE).await;
    rung_and_answered_on_a(&mesh, a, b).await;
    // B joins (its word queued, not delivered yet)...
    let _watch = mesh
        .rejoin(b, CADENCE, |seen, r| {
            seen.elsewhere = false;
            quick(seen, r);
        })
        .await;
    // ...and A, at the same moment, says the same to B.
    {
        let mut s = mesh.nodes[a].dev.inner.lock().await;
        let client = mesh.nodes[a].dev.client.clone();
        super::group_takeover::tell_siblings(
            &client,
            &mut s,
            &mesh.g.ring.call_instance,
            &mesh.g.ring.ring_id,
        );
    }
    mesh.flush_controls(a).await;
    mesh.flush_controls(b).await;
    let (in_a, in_b) = (
        mesh.nodes[a].dev.inner.lock().await.group_call.is_some(),
        mesh.nodes[b].dev.inner.lock().await.group_call.is_some(),
    );
    assert!(in_a != in_b, "in A {in_a}, in B {in_b}");
    let a_wins = mesh.nodes[a].device_id < mesh.nodes[b].device_id;
    assert_eq!(in_a, a_wins, "the larger device id kept it");
}

/// A is on 0.1.70: it cannot hand the call over, and stays — the member heard twice, as
/// before.
#[tokio::test]
async fn an_old_device_in_the_call_stays() {
    let (mesh, a, b) = with_second_device("bob", CADENCE).await;
    mesh.nodes[a]
        .dev
        .inner
        .lock()
        .await
        .group_call
        .as_mut()
        .unwrap()
        .recover_cadence = OLD;
    notice(
        &mesh,
        a,
        b,
        &mesh.g.ring.call_instance,
        &mesh.g.ring.ring_id,
        now_secs(),
    )
    .await;
    assert!(mesh.nodes[a].dev.inner.lock().await.group_call.is_some());
}

/// A is on 0.1.70 and stays beside B (the member heard twice); then A hangs up. Its leave is
/// that device's, not the member's: nobody marks the member gone, B stays heard, the page
/// says nothing.
#[tokio::test]
async fn an_old_device_leaving_beside_the_new_one_is_not_the_member_leaving() {
    let (mesh, a, b) = with_second_device("bob", CADENCE).await;
    mesh.nodes[a]
        .dev
        .inner
        .lock()
        .await
        .group_call
        .as_mut()
        .unwrap()
        .recover_cadence = OLD;
    rung_and_answered_on_a(&mesh, a, b).await;
    let watch = mesh.rejoin(b, CADENCE, quick).await;
    mesh.flush_controls(b).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        let both = {
            let e = mesh.engines.lock().unwrap();
            others(&mesh, a)
                .iter()
                .all(|&j| e.heard.contains(&pair(j, b)) && e.heard.contains(&pair(j, a)))
        };
        if both {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "B never in beside A"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(!watch.await.unwrap());
    observed::take();
    mesh.leave(a, false).await;
    let account = mesh.nodes[a].name.clone();
    for j in others(&mesh, a) {
        let s = mesh.nodes[j].dev.inner.lock().await;
        let call = s.group_call.as_ref().unwrap();
        assert!(!call.departed.contains(&account), "{j} has the member gone");
        assert!(call
            .connected
            .lock()
            .unwrap()
            .contains_key(&mesh.nodes[b].dev.key));
    }
    let page = observed::take();
    assert!(
        page.iter()
            .all(|e| !e.contains(r#""kind":"peer_declined""#) && !e.contains(r#""reason":"left""#)),
        "{page:?}"
    );
}

/// A's network went (its legs dropped, the members bringing its pairs back), and B takes
/// the call: the members stop pursuing A the moment B is heard, and A, back online, hears
/// it was taken and leaves quietly.
#[tokio::test]
async fn a_device_gone_dark_is_replaced_and_steps_aside_when_back() {
    let (mesh, a, b) = with_second_device("bob", CADENCE).await;
    rung_and_answered_on_a(&mesh, a, b).await;
    mesh.offline(a).await;
    // The members are after A's pairs.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while mesh.running().await == 0 {
        assert!(tokio::time::Instant::now() < deadline, "nobody pursues A");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let watch = mesh.rejoin(b, CADENCE, quick).await;
    // B in, at every member.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        let mut done = true;
        for j in others(&mesh, a) {
            let s = mesh.nodes[j].dev.inner.lock().await;
            let call = s.group_call.as_ref().unwrap();
            done &= call
                .connected
                .lock()
                .unwrap()
                .contains_key(&mesh.nodes[b].dev.key);
        }
        if done {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "B is not in");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // Every member's pursuit of A ends then, not at its next round (A's own goes on: it is
    // offline).
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let mut done = true;
        for j in others(&mesh, a) {
            let s = mesh.nodes[j].dev.inner.lock().await;
            done &= s.group_call.as_ref().unwrap().recovering.is_empty();
        }
        if done {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the members still pursue A"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(!watch.await.unwrap());
    // A is back: B's word reaches it.
    mesh.online(a).await;
    mesh.flush_controls(b).await;
    assert!(mesh.nodes[a].dev.inner.lock().await.group_call.is_none());
}

/// A was cut off for longer than B's word lives (its app running, its network gone), and B
/// took the call meanwhile. A comes back with its call still up and tries to bring its pairs
/// back: the members do not take it in again — the member is not heard twice — and B stays.
#[tokio::test]
async fn an_old_device_back_after_a_long_outage_is_not_taken_back_in() {
    let (mesh, a, b) = with_second_device("bob", CADENCE).await;
    rung_and_answered_on_a(&mesh, a, b).await;
    mesh.offline(a).await;
    let watch = mesh.rejoin(b, CADENCE, quick).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        let in_b = {
            let e = mesh.engines.lock().unwrap();
            others(&mesh, a)
                .iter()
                .all(|&j| e.heard.contains(&pair(j, b)))
        };
        if in_b {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "B never in");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(!watch.await.unwrap());
    // B's word to A has expired (never delivered); what the members sent A meanwhile too.
    mesh.engines
        .lock()
        .unwrap()
        .mailbox
        .retain(|(to, _)| *to != a);
    mesh.online(a).await;
    // A's own pursuit of its pairs gets out again; give it time to.
    tokio::time::sleep(Duration::from_secs(6)).await;
    assert!(
        mesh.nodes[a].dev.inner.lock().await.group_call.is_some(),
        "A's call ended (the test plays A not hearing B's word)"
    );
    let e = mesh.engines.lock().unwrap();
    for j in others(&mesh, a) {
        assert!(
            !e.heard.contains(&pair(j, a)),
            "{j} has A back: heard twice"
        );
        assert!(e.heard.contains(&pair(j, b)), "{j} lost B");
    }
}

/// The page of a member in the call: a device of another member whose leg ends while
/// another of that member's devices is heard is neither a leave nor a drop — with group
/// sharing off and on, and when the second device comes up within the grace after the first
/// one's leg ended.
#[tokio::test]
async fn a_member_who_moved_is_not_shown_leaving() {
    use super::group_pump_tests::voice_call_with;
    // A grace long enough that the second device's leg is surely handled within it after the
    // first one's ended, on a slow machine too (the pump picks between them unbiased).
    const GRACE: Duration = Duration::from_secs(1);
    const CAROL_2: &str = "z-key-carol-second";
    let send = |events: &tokio::sync::mpsc::UnboundedSender<GroupCallEvent>, e| {
        events.send(e).unwrap();
    };
    let connected = |key: &str| GroupCallEvent::PeerConnected {
        peer_key: key.into(),
    };
    let left = |key: &str| GroupCallEvent::PeerLeft {
        peer_key: key.into(),
    };
    for on in [false, true] {
        for second_first in [true, false] {
            let (dev, events) = voice_call_with(on, Duration::from_millis(300), GRACE).await;
            dev.inner
                .lock()
                .await
                .history
                .pin_roster(
                    "carol",
                    1,
                    1,
                    CAROL,
                    vec![
                        client_core::history::RosterDevice {
                            device_id: client_core::PRIMARY_DEVICE_ID.into(),
                            identity_key: CAROL.into(),
                            signing_key: String::new(),
                        },
                        client_core::history::RosterDevice {
                            device_id: client_core::callstate::random_call_id(),
                            identity_key: CAROL_2.into(),
                            signing_key: String::new(),
                        },
                    ],
                )
                .unwrap();
            send(&events, connected(CAROL));
            super::group_media_tests::settle().await;
            if second_first {
                send(&events, connected(CAROL_2));
                send(&events, left(CAROL));
            } else {
                // Within the grace a drop is given before the page hears of it.
                send(&events, left(CAROL));
                send(&events, connected(CAROL_2));
            }
            tokio::time::sleep(GRACE + Duration::from_millis(500)).await;
            let page = super::group_media_tests::page();
            let lefts: Vec<_> = page
                .iter()
                .filter(|e| e["kind"] == json!("peer_left"))
                .collect();
            if on || second_first {
                assert!(
                    lefts.is_empty(),
                    "on {on}, second first {second_first}: {page:?}"
                );
            } else {
                // With group sharing off the page hears a leg go at once, as v0.1.69's did —
                // nameless as to why (no toast), and the member is back at once.
                assert!(lefts.iter().all(|e| e.get("reason").is_none()), "{page:?}");
                assert_eq!(
                    page.last().map(|e| e["kind"].clone()),
                    Some(json!("peer_connected")),
                    "{page:?}"
                );
            }
            let s = dev.inner.lock().await;
            assert!(
                s.group_call
                    .as_ref()
                    .is_some_and(|c| c.recovering.is_empty()),
                "on {on}, second first {second_first}: carol's first device pursued"
            );
        }
    }
}

/// Whether device `k` is in the mesh's call.
async fn in_call(mesh: &Mesh, k: usize) -> bool {
    mesh.nodes[k].dev.inner.lock().await.group_call.is_some()
}

/// A is in the call; B presses Join at the same moment as A says it is in, and A's word
/// reaches B while B is still on its way in (no call installed there yet). B weighs it once
/// it is in: same moment, A's device id the smaller — B hands over, A keeps it. (A word that
/// came early used to be spent on a tombstone: both stayed in, the member heard twice.)
#[tokio::test]
async fn a_word_that_reaches_a_device_on_its_way_in_is_weighed_once_it_is_in() {
    let (mesh, a, b) = with_second_device("bob", CADENCE).await;
    rung_and_answered_on_a(&mesh, a, b).await;
    {
        let mut s = mesh.nodes[a].dev.inner.lock().await;
        let client = mesh.nodes[a].dev.client.clone();
        super::group_takeover::tell_siblings(
            &client,
            &mut s,
            &mesh.g.ring.call_instance,
            &mesh.g.ring.ring_id,
        );
    }
    mesh.flush_controls(a).await;
    assert!(!in_call(&mesh, b).await);
    let _watch = mesh
        .rejoin(b, CADENCE, |seen, r| {
            seen.elsewhere = false;
            quick(seen, r);
        })
        .await;
    // At its own way in, before anything more is said.
    assert!(
        !in_call(&mesh, b).await,
        "B did not weigh the word it got on its way in"
    );
    mesh.flush_controls(b).await;
    mesh.flush_controls(a).await;
    assert!(in_call(&mesh, a).await, "A left too");
    assert!(!in_call(&mesh, b).await, "both in: heard twice");
}

/// The same, but A's early word is lost on B (or outlived): B gets in and says so; A, the
/// smaller device id, keeps the call — and says its word again, which B, in by then, heeds.
#[tokio::test]
async fn the_device_that_keeps_the_call_says_so_again() {
    let (mesh, a, b) = with_second_device("bob", CADENCE).await;
    rung_and_answered_on_a(&mesh, a, b).await;
    {
        let mut s = mesh.nodes[a].dev.inner.lock().await;
        let client = mesh.nodes[a].dev.client.clone();
        super::group_takeover::tell_siblings(
            &client,
            &mut s,
            &mesh.g.ring.call_instance,
            &mesh.g.ring.ring_id,
        );
    }
    mesh.flush_controls(a).await;
    mesh.nodes[b]
        .dev
        .inner
        .lock()
        .await
        .group_seen
        .sibling_words
        .clear();
    let _watch = mesh
        .rejoin(b, CADENCE, |seen, r| {
            seen.elsewhere = false;
            quick(seen, r);
        })
        .await;
    assert!(in_call(&mesh, b).await);
    mesh.flush_controls(b).await;
    assert!(
        in_call(&mesh, a).await,
        "A handed over though its id is the smaller"
    );
    mesh.flush_controls(a).await;
    assert!(!in_call(&mesh, b).await, "both in: heard twice");
}

/// Bob is in on A and on B (B on 0.1.70: its Join says nothing, both stay). Bob hangs up A —
/// that device's leave, not his — and later presses "Join call" on A: A is taken back in
/// (it was kept out for good: heard before, not now, B heard).
#[tokio::test]
async fn a_device_that_hung_up_beside_another_can_join_again() {
    for terminal_first in [false, true] {
        let (mesh, a, b) = with_second_device("bob", CADENCE).await;
        rung_and_answered_on_a(&mesh, a, b).await;
        let _watch = mesh
            .rejoin(b, OLD, |seen, r| {
                seen.elsewhere = false;
                quick(seen, r);
            })
            .await;
        both_heard(&mesh, a, b, true).await;
        mesh.leave(a, terminal_first).await;
        assert!(!in_call(&mesh, a).await);
        let watch = mesh.rejoin(a, CADENCE, quick).await;
        both_heard(&mesh, a, b, true).await;
        assert!(!watch.await.unwrap(), "A's way back was given up on");
    }
}

/// Bob is in on A and on B (B on 0.1.70) since a while ago, and A's network blips: A is
/// brought back as any member's dropped pair is (it was kept out for good).
#[tokio::test]
async fn a_blip_of_a_device_beside_another_is_brought_back() {
    let (mesh, a, b) = with_second_device("bob", CADENCE).await;
    rung_and_answered_on_a(&mesh, a, b).await;
    let _watch = mesh
        .rejoin(b, OLD, |seen, r| {
            seen.elsewhere = false;
            quick(seen, r);
        })
        .await;
    both_heard(&mesh, a, b, true).await;
    // B came long ago.
    let key_b = mesh.nodes[b].dev.key.clone();
    for j in others(&mesh, a) {
        let mut s = mesh.nodes[j].dev.inner.lock().await;
        let call = s.group_call.as_mut().unwrap();
        call.takeover.heard.insert(
            key_b.clone(),
            std::time::Instant::now() - Duration::from_secs(120),
        );
    }
    mesh.drop_pairs(|i, j| i == a || j == a).await;
    both_heard(&mesh, a, b, true).await;
}

/// Until every member hears A (if `a_too`) and B, and knows it (bounded).
async fn both_heard(mesh: &Mesh, a: usize, b: usize, a_too: bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        let heard = {
            let e = mesh.engines.lock().unwrap();
            others(mesh, a).iter().all(|&j| {
                e.heard.contains(&pair(j, b)) && (!a_too || e.heard.contains(&pair(j, a)))
            })
        };
        let mut known = heard;
        for j in others(mesh, a) {
            let s = mesh.nodes[j].dev.inner.lock().await;
            let connected = s.group_call.as_ref().unwrap().connected.clone();
            let connected = connected.lock().unwrap();
            known &= connected.contains_key(&mesh.nodes[b].dev.key)
                && (!a_too || connected.contains_key(&mesh.nodes[a].dev.key));
        }
        if known {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "not heard: {:?}",
            mesh.engines.lock().unwrap().heard
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Bob is rung on both his devices and answers on both; the starter's device decides
/// nothing (`group_fallback`), and both give their answer up at the same moment and get in
/// as a return — each told of the other's word on its way in. Exactly one ends up in the
/// call, and every member hears it.
#[tokio::test]
async fn two_devices_whose_answers_were_given_up_at_once_leave_one_in_the_call() {
    use super::group_fallback::{watch, Waits};
    let _device = crate::test_device::share().await;
    let (mesh, a, b) = with_second_device("bob", CADENCE).await;
    let alice = mesh.alice();
    let offers = mesh.unrung(a).await;
    mesh.ring(a, &offers).await;
    mesh.ring(b, &offers).await;
    mesh.offline(alice).await;
    let nonces = [
        mesh.nodes[a].dev.answered().await,
        mesh.nodes[b].dev.answered().await,
    ];
    const SOON: Waits = Waits {
        starter_in: Duration::from_millis(1500),
        starter_left: Duration::from_millis(1000),
    };
    // Each gets in as a return — first taking what the other said meanwhile.
    let get_in = |k: usize, other: usize| {
        let mesh = mesh.clone();
        move |_: Arc<Mutex<Session>>, _: super::group_seen::SeenCall| async move {
            mesh.flush_controls(other).await;
            drop(mesh.rejoin(k, CADENCE, quick).await);
            Ok::<(), String>(())
        }
    };
    let (da, db) = (&mesh.nodes[a].dev, &mesh.nodes[b].dev);
    let ring = mesh.g.ring.call_instance.clone();
    tokio::join!(
        watch(&da.inner, &da.client, &ring, &nonces[0], SOON, get_in(a, b)),
        watch(&db.inner, &db.client, &ring, &nonces[1], SOON, get_in(b, a)),
    );
    // What each said afterwards reaches the other; a device that handed over is gone.
    let mut gone = [false, false];
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        mesh.flush_controls(a).await;
        mesh.flush_controls(b).await;
        for (i, k) in [a, b].into_iter().enumerate() {
            if !in_call(&mesh, k).await && !gone[i] {
                gone[i] = true;
                mesh.legs_gone(k).await;
            }
        }
        let (in_a, in_b) = (in_call(&mesh, a).await, in_call(&mesh, b).await);
        assert!(in_a || in_b, "neither device is in the call");
        if in_a != in_b {
            let keeper = if in_a { a } else { b };
            let e = mesh.engines.lock().unwrap();
            if others(&mesh, a)
                .iter()
                .filter(|&&j| j != alice)
                .all(|&j| e.heard.contains(&pair(j, keeper)))
            {
                break;
            }
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "in A {in_a}, in B {in_b}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    mesh.online(alice).await;
}
