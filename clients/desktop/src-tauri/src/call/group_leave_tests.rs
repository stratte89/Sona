//! The starter of a group call leaving it (`group_leave`), in the calls of three and four
//! of `group_recover_mesh`: real accounts, real sealing, the real hang-up, offer, claim and
//! terminal handlers, recovery and joins; the engines and the relay's mailboxes played.
//!
//! Through v0.1.69 the starter's hang-up ended the call for everyone. Now it does only while
//! nobody else is in it; otherwise it is a leave, and the call ends with its last member.

use std::time::Duration;

use client_core::callstate::{CallTerminalReason, CALL_RING_TIMEOUT_SECS};

use super::group_control::spawn_group_no_answer_timeout;
use super::group_end::group_call_hangup_inner;
use super::group_join::{install_group_call, join_held_offers, mark_won, GroupSetup};
use super::group_recover::{Cadence, CADENCE};
use super::group_recover_mesh::*;
use super::group_signal::handle_group_answer_signal;
use super::group_test_mesh::*;
use crate::call::system::switches_tests::a_group_call;
use crate::engine::observed;
use crate::*;

/// Recoveries that wait less (a member's wait for a departed owner's room ends sooner).
const QUICK: Cadence = Cadence {
    again: Duration::from_secs(1),
    ..CADENCE
};

/// A 0.1.69 member in the call (what it does with a member coming back: no ask back).
const OLD: Cadence = Cadence {
    rejoin_ask: None,
    ..CADENCE
};

/// Whether v0.1.69 ends its call on this terminal: its handler's rule, verbatim
/// (`git show 3154c6d:clients/desktop/src-tauri/src/call/group_signal.rs`) — the sender is
/// the coordinator's device and the reason one that ends a call. Anything else from the
/// coordinator is that member leaving.
fn ends_the_call_on_0169(event: &InboundEvent) -> bool {
    match event {
        InboundEvent::GroupCallTerminalV2 {
            sender_identity_key,
            reason,
            actor_device_id,
            coordinator_identity_key,
            coordinator_device_id,
            ..
        } => {
            sender_identity_key == coordinator_identity_key
                && actor_device_id == coordinator_device_id
                && matches!(
                    reason,
                    CallTerminalReason::CallerCancelled
                        | CallTerminalReason::Expired
                        | CallTerminalReason::TransportError
                )
        }
        _ => false,
    }
}

fn reason_of(event: &InboundEvent) -> Option<CallTerminalReason> {
    match event {
        InboundEvent::GroupCallTerminalV2 { reason, .. } => Some(*reason),
        _ => None,
    }
}

/// The call controls `k` queued, opened by each member they are for and handed to its
/// handlers (as `Mesh::flush_controls`), and taken off the outbox. Returns what each opened:
/// (index, event). `handle`: hand them on (else they are only opened).
async fn flush_opened(mesh: &Mesh, k: usize, handle: bool) -> Vec<(usize, InboundEvent)> {
    let dev = &mesh.nodes[k].dev;
    let due = dev.controls().await;
    {
        let mut s = dev.inner.lock().await;
        let settled: Vec<_> = due.iter().map(|e| (e.clone(), true)).collect();
        s.history.call_outbox_settle(&settled, now_secs());
    }
    let mut opened = Vec::new();
    for envelope in due {
        let to = serde_json::to_value(&envelope).unwrap()["to"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        for (j, other) in mesh.nodes.iter().enumerate() {
            if j == k || !other.reads(&to).await {
                continue;
            }
            let Some(event) = other.dev.open(&envelope).await else {
                continue;
            };
            opened.push((j, event.clone()));
            if !handle {
                continue;
            }
            if matches!(event, InboundEvent::GroupCallOfferedV2 { .. }) {
                other.dev.deliver(event).await;
            } else {
                handle_group_answer_signal(&other.dev.inner, &other.dev.client, event).await;
            }
        }
    }
    opened
}

async fn in_call(mesh: &Mesh, k: usize) -> bool {
    mesh.nodes[k].dev.inner.lock().await.group_call.is_some()
}

async fn departed(mesh: &Mesh, j: usize, name: &str) -> bool {
    let s = mesh.nodes[j].dev.inner.lock().await;
    s.group_call
        .as_ref()
        .is_some_and(|c| c.departed.contains(name))
}

async fn is_over(mesh: &Mesh, k: usize) -> bool {
    let s = mesh.nodes[k].dev.inner.lock().await;
    s.group_seen.is_over(&mesh.g.ring.call_instance)
}

/// The group thread's call-history lines on device `k`.
async fn call_events(mesh: &Mesh, k: usize) -> Vec<String> {
    let s = mesh.nodes[k].dev.inner.lock().await;
    s.history
        .group(&mesh.g.group_id)
        .map(|g| g.messages.iter().map(|m| m.body.clone()).collect())
        .unwrap_or_default()
}

/// Until `within` runs out or `done` holds.
async fn until(within: Duration, what: &str, mut done: impl AsyncFnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + within;
    while !done().await {
        assert!(tokio::time::Instant::now() < deadline, "never: {what}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// The starter hangs up a connected call of `n`: a leave — the others stay in the call,
/// their pairs as they were (same rooms, never dropped), nobody pursues her, and her button
/// offers the call to join. `terminal_first`: her leave lands before her legs are seen to go.
async fn starter_leaves(n: usize, terminal_first: bool) {
    let mesh = mesh_of(n, QUICK, false, CALL_RING_TIMEOUT_SECS).await;
    let a = mesh.alice();
    let others: Vec<usize> = (0..n).filter(|&j| j != a).collect();
    let between: Vec<(usize, usize)> = mesh
        .pairs()
        .into_iter()
        .filter(|&(i, j)| i != a && j != a)
        .collect();
    let rooms = |mesh: &Mesh| {
        let e = mesh.engines.lock().unwrap();
        between
            .iter()
            .map(|&(i, j)| e.legs.get(&(i, mesh.nodes[j].dev.key.clone())).cloned())
            .collect::<Vec<_>>()
    };
    let before = rooms(&mesh);
    observed::take();
    group_call_hangup_inner(&mesh.nodes[a].dev.inner)
        .await
        .expect("hung up");
    if !terminal_first {
        mesh.legs_gone(a).await;
    }
    let sent = flush_opened(&mesh, a, true).await;
    if terminal_first {
        mesh.legs_gone(a).await;
    }
    assert_eq!(sent.len(), n - 1, "one leave to each member");
    for (j, event) in &sent {
        assert_eq!(
            reason_of(event),
            Some(CallTerminalReason::DeclinedHere),
            "{j}"
        );
        assert!(!ends_the_call_on_0169(event), "a 0.1.69 member would end");
    }
    for &j in &others {
        assert!(
            in_call(&mesh, j).await,
            "{j} lost the call with the starter"
        );
        assert!(
            departed(&mesh, j, "alice").await,
            "{j} did not see her leave"
        );
    }
    // Nothing pursues her (she left), and nothing between the others moved.
    mesh.recoveries_over(Duration::from_secs(15)).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(rooms(&mesh), before, "the others' rooms changed");
    {
        let e = mesh.engines.lock().unwrap();
        for p in &between {
            assert!(e.heard.contains(p), "{p:?} no longer heard");
            assert_eq!(e.connects.get(p), None, "{p:?} dropped and came back");
        }
    }
    for &j in &others {
        let s = mesh.nodes[j].dev.inner.lock().await;
        let connected = s
            .group_call
            .as_ref()
            .unwrap()
            .connected
            .lock()
            .unwrap()
            .len();
        assert_eq!(connected, n - 2, "{j} hears the others");
    }
    let seen = mesh.seen(a).await.expect("she can join it again");
    assert_eq!(seen.present.len(), n - 1, "who she left in it");
    for &j in &others {
        assert!(
            mesh.seen(j).await.is_none(),
            "{j} is in it: nothing to join"
        );
    }
    let last = call_events(&mesh, a)
        .await
        .last()
        .cloned()
        .unwrap_or_default();
    assert!(last.starts_with("📞 Group call · "), "her chat: {last:?}");
    nothing_rang();
}

#[tokio::test]
async fn the_starter_leaving_a_call_of_three_leaves_the_others_in_it() {
    starter_leaves(3, false).await;
    starter_leaves(3, true).await;
}

#[tokio::test]
async fn the_starter_leaving_a_call_of_four_leaves_the_others_in_it() {
    starter_leaves(4, true).await;
    starter_leaves(4, false).await;
}

fn quick_watch(_: &mut super::group_seen::SeenCall, r: &mut super::group_rejoin::Rejoin) {
    r.probe = Duration::from_secs(6);
    r.give_up = Duration::from_secs(12);
}

/// The starter leaves, and presses "Join call": back in, every pair of hers once, nobody
/// rung — with members in the call on 0.1.70 and on 0.1.69 alike. Her ring's answers are
/// hers to decide again.
#[tokio::test]
async fn the_starter_who_left_gets_back_in() {
    for cadence in [CADENCE, OLD] {
        let mesh = mesh(CADENCE).await;
        let a = mesh.alice();
        mesh.leave(a, false).await;
        for j in (0..3).filter(|&j| j != a) {
            assert!(departed(&mesh, j, "alice").await);
            let mut s = mesh.nodes[j].dev.inner.lock().await;
            s.group_call.as_mut().unwrap().recover_cadence = cadence;
        }
        assert!(
            !mesh.nodes[a]
                .dev
                .inner
                .lock()
                .await
                .group_seen
                .left_rings
                .is_empty(),
            "her ring no longer answered"
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
        observed::take();
        let watch = mesh.rejoin(a, CADENCE, quick_watch).await;
        mesh.rejoined(a).await;
        assert!(!watch.await.unwrap(), "her return was given up on");
        for j in (0..3).filter(|&j| j != a) {
            assert!(
                !departed(&mesh, j, "alice").await,
                "{j} still holds her gone"
            );
        }
        let s = mesh.nodes[a].dev.inner.lock().await;
        assert!(
            s.group_seen.left_rings.is_empty(),
            "the ring's answers stayed out"
        );
        drop(s);
        nothing_rang();
    }
}

/// Nobody has answered yet: the starter's hang-up is the cancel, as it always was — every
/// ringing device stops ringing, and the call is over everywhere.
#[tokio::test]
async fn the_starter_cancelling_before_anyone_answered_stops_every_ring() {
    let _device = crate::test_device::share().await;
    for n in [3, 4] {
        let mesh = mesh_of(n, CADENCE, false, CALL_RING_TIMEOUT_SECS).await;
        let a = mesh.alice();
        let others: Vec<usize> = (0..n).filter(|&j| j != a).collect();
        // Back to the ring: nobody has answered, Alice's call holds nobody.
        {
            let mut e = mesh.engines.lock().unwrap();
            e.heard.clear();
            e.legs.clear();
        }
        for &j in &others {
            drop(mesh.nodes[j].dev.inner.lock().await.group_call.take());
        }
        {
            let mut s = mesh.nodes[a].dev.inner.lock().await;
            let call = s.group_call.as_mut().unwrap();
            call.connected.lock().unwrap().clear();
            call.clock = CallClock::new();
        }
        {
            let mut s = mesh.nodes[a].dev.inner.lock().await;
            let call = s.group_call.as_mut().unwrap();
            call.legs_added.clear();
            call.leg_rooms.clear();
        }
        for &j in &others {
            mesh.nodes[j]
                .dev
                .deliver(offer(
                    &mesh.g.group_id,
                    &mesh.g.ring,
                    "alice",
                    &mesh.g.alice_key,
                    &ticket(),
                ))
                .await;
            assert!(mesh.nodes[j]
                .dev
                .inner
                .lock()
                .await
                .group_incoming
                .is_some());
        }
        observed::take();
        group_call_hangup_inner(&mesh.nodes[a].dev.inner)
            .await
            .unwrap();
        let sent = flush_opened(&mesh, a, true).await;
        assert_eq!(sent.len(), n - 1);
        for (_, event) in &sent {
            assert_eq!(reason_of(event), Some(CallTerminalReason::CallerCancelled));
        }
        for &j in &others {
            assert!(
                mesh.nodes[j]
                    .dev
                    .inner
                    .lock()
                    .await
                    .group_incoming
                    .is_none(),
                "{j} still rings"
            );
            assert!(
                mesh.seen(j).await.is_none() && is_over(&mesh, j).await,
                "{j}"
            );
        }
        let said = observed::take();
        let missed = said
            .iter()
            .filter(|e| e.contains(r#""kind":"missed""#))
            .count();
        assert_eq!(missed, n - 1, "{said:?}");
        assert!(mesh.seen(a).await.is_none() && is_over(&mesh, a).await);
        assert!(mesh.nodes[a]
            .dev
            .inner
            .lock()
            .await
            .group_seen
            .left_rings
            .is_empty());
        let last = call_events(&mesh, a).await.last().cloned();
        assert_eq!(last.as_deref(), Some("📞 Unanswered group call"));
    }
}

/// `finish_group_call_accept` for device `k`, named winner (`nonce`), minus its warm-up and
/// its audio: its offers out to every member (sealed for real), the call installed, the
/// offers it held while it rang joined.
async fn join_won(mesh: &Mesh, k: usize, nonce: &str) {
    let node = &mesh.nodes[k];
    let g = &mesh.g;
    let others: Vec<client_core::GroupMember> = {
        let s = node.dev.inner.lock().await;
        let group = s.history.group(&g.group_id).unwrap();
        group
            .members
            .iter()
            .filter(|m| m.username != node.name)
            .cloned()
            .collect()
    };
    node.dev
        .inner
        .lock()
        .await
        .group_claiming
        .as_mut()
        .unwrap()
        .offers_out = true;
    let tickets = super::group_control::send_offers_for_group(
        &node.dev.inner,
        &node.dev.client,
        &g.group_id,
        &g.ring.call_instance,
        &g.ring.ring_id,
        &g.ring.coordinator,
        g.ring.deadline,
        &others,
    )
    .await
    .expect("offers out");
    let setup = GroupSetup::Join {
        claim_nonce: nonce.into(),
    };
    let held = {
        let mut s = node.dev.inner.lock().await;
        let mute =
            super::group_join::starting_mute(&s, &g.ring.call_instance, &setup).expect("won");
        let mut call = a_group_call(
            "join",
            crate::call::switches::CallMedia::inert_over_mute(mute),
        );
        call.peer_caps = super::group_join::starting_caps(&s, &g.ring.call_instance, &setup);
        call.call_instance = g.ring.call_instance.clone();
        call.ring_id = g.ring.ring_id.clone();
        call.group_id = g.group_id.clone();
        call.coordinator = g.ring.coordinator.clone();
        call.deadline = g.ring.deadline;
        call.my_key = node.dev.key.clone();
        call.my_tickets = tickets;
        call.recover_cadence = CADENCE;
        let (leg_tx, legs) = tokio::sync::mpsc::unbounded_channel();
        *node.legs.lock().unwrap() = legs;
        call.leg_tx = leg_tx;
        install_group_call(&mut s, &node.dev.client, call, &setup)
            .expect("installed")
            .offers
    };
    join_held_offers(
        &node.dev.inner,
        &node.dev.client,
        &g.ring.call_instance,
        held,
    );
}

/// Bob is in the call with Alice; Carol is still ringing when Alice leaves. Carol's ring goes
/// on (Alice's ticket withdrawn, Bob's kept); she answers, her claim goes to Alice — out of
/// the call — who still names the winner; Carol joins Bob. Alice stays out, and knows Carol
/// is in it now.
#[tokio::test]
async fn a_member_still_ringing_when_the_starter_leaves_answers_and_joins_the_others() {
    let _device = crate::test_device::share().await;
    let mesh = mesh(QUICK).await;
    let a = mesh.alice();
    let k = (0..3).find(|&j| j != a).unwrap();
    let t = (0..3).find(|&j| j != a && j != k).unwrap();
    let offers = mesh.unrung(k).await;
    mesh.ring(k, &offers).await;
    // Alice leaves: Bob (t) is in the call with her — a leave.
    group_call_hangup_inner(&mesh.nodes[a].dev.inner)
        .await
        .unwrap();
    mesh.legs_gone(a).await;
    let sent = flush_opened(&mesh, a, true).await;
    assert!(sent
        .iter()
        .all(|(_, e)| reason_of(e) == Some(CallTerminalReason::DeclinedHere)));
    assert!(
        sent.iter().any(|(j, _)| *j == k),
        "the ringing member heard"
    );
    assert!(in_call(&mesh, t).await && departed(&mesh, t, "alice").await);
    {
        let s = mesh.nodes[k].dev.inner.lock().await;
        let ring = s.group_incoming.as_ref().expect("her ring stopped");
        let left: Vec<&String> = ring.offers.keys().collect();
        assert_eq!(
            left,
            vec![&mesh.nodes[t].dev.key],
            "whose tickets she holds"
        );
    }
    // She answers: her claim reaches Alice, out of the call.
    crate::call::group::group_call_accept_inner(&mesh.nodes[k].dev.inner)
        .await
        .expect("answered");
    let nonce = {
        let s = mesh.nodes[k].dev.inner.lock().await;
        s.group_claiming.as_ref().unwrap().claim_nonce.clone()
    };
    let claim = flush_opened(&mesh, k, true).await;
    assert!(claim
        .iter()
        .any(|(j, e)| *j == a && matches!(e, InboundEvent::GroupCallAnswerClaimedV2 { .. })));
    // Alice names her winner (opened here, not handled: the join is played below).
    let named = flush_opened(&mesh, a, false).await;
    assert!(
        named.iter().any(|(j, e)| *j == k
            && matches!(e, InboundEvent::GroupCallWinnerV2 { claim_nonce, winner_device_id, .. }
                if *claim_nonce == nonce && winner_device_id == "0")),
        "no winner from the starter who left: {named:?}"
    );
    assert!(mark_won(
        &mut *mesh.nodes[k].dev.inner.lock().await,
        &mesh.g.group_id,
        &mesh.g.ring.call_instance,
        &mesh.g.ring.ring_id,
        &nonce,
        "0",
    )
    .is_some());
    join_won(&mesh, k, &nonce).await;
    let (kk, tk) = (mesh.nodes[k].dev.key.clone(), mesh.nodes[t].dev.key.clone());
    until(
        Duration::from_secs(10),
        "Carol and Bob hear each other",
        async || {
            let heard = mesh.engines.lock().unwrap().heard.contains(&pair(k, t));
            let knows = |j: usize, of: String| {
                let inner = mesh.nodes[j].dev.inner.clone();
                async move {
                    let s = inner.lock().await;
                    s.group_call
                        .as_ref()
                        .is_some_and(|c| c.connected.lock().unwrap().contains_key(&of))
                }
            };
            heard && knows(k, tk.clone()).await && knows(t, kk.clone()).await
        },
    )
    .await;
    assert!(!in_call(&mesh, a).await, "Alice was pulled back in");
    let seen = mesh.seen(a).await.expect("Alice can join it");
    assert!(
        seen.present.contains_key(&kk),
        "Alice did not learn Carol is in it"
    );
}

/// The starter leaves first, then the others one by one: when the last one leaves the call
/// is over everywhere — nobody's button offers it.
#[tokio::test]
async fn the_last_member_leaving_after_the_starter_ends_the_call_everywhere() {
    let mesh = mesh(QUICK).await;
    let a = mesh.alice();
    let (b, c) = {
        let rest: Vec<usize> = (0..3).filter(|&j| j != a).collect();
        (rest[0], rest[1])
    };
    mesh.leave(a, false).await;
    assert!(in_call(&mesh, b).await && in_call(&mesh, c).await);
    mesh.leave(b, true).await;
    assert!(mesh.seen(a).await.is_some() && mesh.seen(b).await.is_some());
    assert!(in_call(&mesh, c).await, "the last one in it stays");
    mesh.leave(c, false).await;
    for j in 0..3 {
        assert!(!in_call(&mesh, j).await);
        assert!(mesh.seen(j).await.is_none(), "{j} still offers the call");
    }
}

/// A member on 0.1.69 (its terminal handler's rule, and its recovery without the ask back)
/// in the call the starter leaves: what she sends is, to it, a member leaving — it stays.
#[tokio::test]
async fn members_on_0169_stay_when_the_starter_leaves() {
    let mesh = mesh(OLD).await;
    let a = mesh.alice();
    group_call_hangup_inner(&mesh.nodes[a].dev.inner)
        .await
        .unwrap();
    let sent = flush_opened(&mesh, a, true).await;
    mesh.legs_gone(a).await;
    assert_eq!(sent.len(), 2);
    for (j, event) in &sent {
        assert!(!ends_the_call_on_0169(event), "{j}: {event:?}");
        assert!(in_call(&mesh, *j).await && departed(&mesh, *j, "alice").await);
    }
}

/// A 0.1.69 starter hangs up: it sends the coordinator's terminal (`CallerCancelled`), which
/// ends the call on its 0.1.69 members — and here too (decided: a member that stayed would be
/// in a call the 0.1.69 members cannot get back into, busy to the next call they ring).
#[tokio::test]
async fn a_0169_starter_s_hang_up_still_ends_the_call_here() {
    let mesh = mesh(CADENCE).await;
    let a = mesh.alice();
    {
        let mut s = mesh.nodes[a].dev.inner.lock().await;
        let gc = s.group_call.take().unwrap();
        let client = s.client.clone().unwrap();
        super::group_control::send_group_call_terminal_everywhere(
            &client,
            &mut s,
            &gc.group_id,
            &gc.call_instance,
            &gc.ring_id,
            &gc.coordinator,
            CallTerminalReason::CallerCancelled,
        );
    }
    flush_opened(&mesh, a, true).await;
    for j in (0..3).filter(|&j| j != a) {
        assert!(
            !in_call(&mesh, j).await,
            "{j} stayed in a call its starter ended"
        );
        assert!(mesh.seen(j).await.is_none() && is_over(&mesh, j).await);
        let last = call_events(&mesh, j)
            .await
            .last()
            .cloned()
            .unwrap_or_default();
        assert!(last.starts_with("📞 Group call · "), "{last:?}");
    }
}

/// The starter's network goes for a while: her pairs are brought back as anyone's are, and
/// nobody's call ends.
#[tokio::test]
async fn the_starter_s_network_drop_is_recovered_not_ended() {
    let mesh = mesh(CADENCE).await;
    let a = mesh.alice();
    mesh.offline(a).await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    for j in 0..3 {
        assert!(
            in_call(&mesh, j).await,
            "{j} ended while the starter was cut off"
        );
    }
    mesh.online(a).await;
    mesh.back(Duration::from_secs(20)).await;
    let dropped: Vec<(usize, usize)> = mesh
        .pairs()
        .into_iter()
        .filter(|&(i, j)| i == a || j == a)
        .collect();
    mesh.settled(&dropped).await;
}

/// The starter never had a pair of her own up (her network went at once) while the others
/// are in the call with each other: at the ring's signal expiry her no-answer timeout makes
/// her leave — not end the call for them, as its `Expired` did through v0.1.69.
#[tokio::test]
async fn a_starter_never_connected_leaves_the_others_in_the_call() {
    let mesh = mesh_full(CADENCE, false, 3).await;
    let a = mesh.alice();
    mesh.offline(a).await;
    {
        let mut s = mesh.nodes[a].dev.inner.lock().await;
        s.group_call.as_mut().unwrap().clock = CallClock::new();
    }
    spawn_group_no_answer_timeout(
        mesh.nodes[a].dev.inner.clone(),
        mesh.nodes[a].dev.client.clone(),
        mesh.g.ring.call_instance.clone(),
    );
    let past = mesh.g.ring.deadline.expires_at + 2;
    until(Duration::from_secs(30), "she gave up", async || {
        !in_call(&mesh, a).await && now_secs() >= past
    })
    .await;
    let sent = flush_opened(&mesh, a, true).await;
    assert!(!sent.is_empty());
    for (j, event) in &sent {
        assert_eq!(
            reason_of(event),
            Some(CallTerminalReason::DeclinedHere),
            "{j}"
        );
        assert!(in_call(&mesh, *j).await, "{j}: the call ended with her");
    }
    let (b, c) = {
        let rest: Vec<usize> = (0..3).filter(|&j| j != a).collect();
        (rest[0], rest[1])
    };
    assert!(mesh.engines.lock().unwrap().heard.contains(&pair(b, c)));
    assert!(mesh.seen(a).await.is_some(), "she can try again");
    let last = call_events(&mesh, a).await.last().cloned();
    assert_eq!(last.as_deref(), Some("📞 Group call"));
}

/// The starter's linked second device, rung by a member's join (the starter's own devices
/// hear the members' offers), answers after she left on the first: its claim reaches her
/// first device, out of the call, which names it the winner. Her leave told her own devices
/// nothing (it is to the members).
#[tokio::test]
async fn the_starter_s_other_device_is_let_in_after_she_left() {
    let mesh = mesh(QUICK).await;
    let a = mesh.alice();
    let alice = &mesh.nodes[a].dev;
    let mut second = account("alice");
    let second_key = second.ratchet_ref().identity_key();
    let second_id = client_core::callstate::random_call_id();
    let second_mailbox = alice.client.device_mailbox("alice", &second_id).unwrap();
    {
        let mut s = alice.inner.lock().await;
        let device = |id: &str, key: &str| client_core::history::RosterDevice {
            device_id: id.into(),
            identity_key: key.into(),
            signing_key: String::new(),
        };
        s.history
            .pin_roster(
                "alice",
                1,
                1,
                &mesh.g.alice_key,
                vec![
                    device("0", &mesh.g.alice_key),
                    device(&second_id, &second_key),
                ],
            )
            .unwrap();
        let bundle = second.ratchet().create_bundle();
        s.account
            .as_mut()
            .unwrap()
            .ratchet()
            .establish_outbound(&bundle)
            .unwrap();
    }
    let second = device_with(&mesh.g, second, &second_key);
    group_call_hangup_inner(&alice.inner).await.unwrap();
    mesh.legs_gone(a).await;
    let to_own =
        alice.controls().await.iter().any(|e| {
            serde_json::to_value(e).unwrap()["to"].as_str() == Some(second_mailbox.as_str())
        });
    assert!(!to_own, "her leave went to her own device");
    mesh.flush_controls(a).await;
    let nonce = client_core::callstate::random_call_id();
    handle_group_answer_signal(
        &alice.inner,
        &alice.client,
        InboundEvent::GroupCallAnswerClaimedV2 {
            sender_identity_key: second_key.clone(),
            group_id: mesh.g.group_id.clone(),
            call_instance_id: mesh.g.ring.call_instance.clone(),
            ring_id: mesh.g.ring.ring_id.clone(),
            claim_nonce: nonce.clone(),
            answering_device_id: second_id.clone(),
            reply_to_mailbox: second_mailbox.clone(),
            expires_at: mesh.g.ring.deadline.expires_at,
        },
    )
    .await;
    let winner = alice
        .controls()
        .await
        .into_iter()
        .find(|e| serde_json::to_value(e).unwrap()["to"].as_str() == Some(second_mailbox.as_str()))
        .expect("no winner for her second device");
    let opened = second.open(&winner).await.expect("sealed to it");
    assert!(
        matches!(&opened, InboundEvent::GroupCallWinnerV2 { claim_nonce, winner_device_id, .. }
            if *claim_nonce == nonce && *winner_device_id == second_id),
        "{opened:?}"
    );
}
