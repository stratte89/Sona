//! What devices outside a group call believe of it (`group_seen`) once one account's call
//! moved from one of its devices to another (`group_takeover`) and everybody then left: the
//! device the call moved to leaves with a leave of its own, the one it moved from never says
//! a word. In the call of four of `group_recover_mesh`, Bob's account also on a linked device
//! (the last node); a member who left the call before it moved is outside it.

use std::sync::Arc;
use std::time::Duration;

use client_core::callstate::CALL_RING_TIMEOUT_SECS;

use super::group_recover::CADENCE;
use super::group_recover_mesh::*;
use super::group_test_mesh::*;
use crate::*;

/// The index of `name`'s device (its first one).
fn at(mesh: &Mesh, name: &str) -> usize {
    mesh.nodes.iter().position(|n| n.name == name).unwrap()
}

/// B was rung and saw the call answered on A: it believes the call runs with `with` in it,
/// its account in it ("Join call" on B).
async fn answered_on_a(mesh: &Mesh, b: usize, with: &[usize]) {
    let mut s = mesh.nodes[b].dev.inner.lock().await;
    let offers = with
        .iter()
        .map(|&j| {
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

/// B's controls delivered as they are queued, and A's legs ended at the members' ends once
/// A has handed the call over. Runs until aborted.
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

/// Until every one of `with` hears B and not A (bounded).
async fn moved(mesh: &Mesh, a: usize, b: usize, with: &[usize]) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        let done = {
            let e = mesh.engines.lock().unwrap();
            with.iter()
                .all(|&j| e.heard.contains(&pair(j, b)) && !e.heard.contains(&pair(j, a)))
        };
        if done && mesh.nodes[a].dev.inner.lock().await.group_call.is_none() {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the call never moved: {:?}",
            mesh.engines.lock().unwrap().heard
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Alice, who started the call, leaves it; Bob's call moves from A to B; then B, Carol and
/// Dave hang up. Nobody is in the call, and nobody ended it for everyone (the starter had
/// left): no device of anyone's — Alice outside it, A that handed it over, B that took it —
/// still offers to join it. (Alice kept "Join call" for good: she had heard A in it, and A's
/// account left through B; A was never told; B carried "answered on another device" out.)
#[tokio::test]
async fn a_call_that_moved_and_then_ended_is_not_offered_to_join() {
    let mesh = mesh_of_with(4, CADENCE, false, CALL_RING_TIMEOUT_SECS, Some("bob")).await;
    let (alice, carol, dave) = (at(&mesh, "alice"), at(&mesh, "carol"), at(&mesh, "dave"));
    let a = at(&mesh, "bob");
    let b = mesh.nodes.len() - 1;
    mesh.leave(alice, false).await;
    let seen = mesh
        .seen(alice)
        .await
        .expect("Alice does not see the call run");
    assert!(seen.present.contains_key(&mesh.nodes[a].dev.key));

    answered_on_a(&mesh, b, &[carol, dave]).await;
    let feed = deliveries(&mesh, a, b);
    let watch = mesh
        .rejoin(b, CADENCE, |seen, r| {
            r.probe = Duration::from_secs(6);
            r.give_up = Duration::from_secs(12);
            seen.elsewhere = true;
        })
        .await;
    moved(&mesh, a, b, &[carol, dave]).await;
    assert!(!watch.await.unwrap(), "B's way in was given up on");
    feed.abort();
    assert!(
        mesh.seen(a).await.is_some_and(|s| s.elsewhere),
        "A does not offer to take the call back"
    );

    mesh.leave(b, true).await;
    assert!(
        mesh.seen(alice).await.is_some(),
        "Carol and Dave are still in it"
    );
    mesh.leave(carol, true).await;
    mesh.leave(dave, true).await;
    let mut stale = Vec::new();
    for (k, who) in [
        (alice, "Alice"),
        (a, "A"),
        (b, "B"),
        (carol, "Carol"),
        (dave, "Dave"),
    ] {
        if mesh.seen(k).await.is_some() {
            stale.push(who);
        }
    }
    assert!(
        stale.is_empty(),
        "still offering to join a call nobody is in: {stale:?}"
    );
}

/// Bob's laptop is busy in another call when the group rings; his phone answers. Dave, outside
/// the call, hears the laptop's refusal: Bob is still in it.
#[tokio::test]
async fn a_refusal_as_busy_from_another_device_does_not_take_the_member_out() {
    let mesh = mesh_of_with(4, CADENCE, false, CALL_RING_TIMEOUT_SECS, Some("bob")).await;
    let (dave, a, b) = (at(&mesh, "dave"), at(&mesh, "bob"), mesh.nodes.len() - 1);
    mesh.leave(dave, false).await;
    let mut s = mesh.nodes[dave].dev.inner.lock().await;
    let g = &mesh.g;
    super::group_seen::terminal_seen(
        &mut s,
        &g.group_id,
        &g.ring.call_instance,
        &mesh.nodes[b].dev.key,
        "bob",
        true,
    );
    let seen = super::group_seen::running(&s, &g.group_id).expect("the call is forgotten");
    assert!(seen.present.contains_key(&mesh.nodes[a].dev.key));
    // A leave of the laptop's is his.
    super::group_seen::terminal_seen(
        &mut s,
        &g.group_id,
        &g.ring.call_instance,
        &mesh.nodes[b].dev.key,
        "bob",
        false,
    );
    let seen = super::group_seen::running(&s, &g.group_id).expect("the call is forgotten");
    assert!(!seen.present.contains_key(&mesh.nodes[a].dev.key));
    assert!(seen.left.contains("bob"));
}
