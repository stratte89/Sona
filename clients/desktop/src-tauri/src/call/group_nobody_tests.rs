//! A group ring with nobody left in the call (`group_nobody`), and what a device believes of
//! that call afterwards (`group_seen::ring_over`) — in the call of three of
//! `group_recover_mesh`: real accounts, real sealing, the real hang-up, offer and terminal
//! handlers; the engines and the relay's mailboxes played.
//!
//! Alice started the call; Bob (`t`) is in it with her; Carol (`k`) is still ringing, holding
//! both their offers.

use std::time::Duration;

use super::group_nobody::GRACE;
use super::group_recover::{Cadence, CADENCE};
use super::group_recover_mesh::*;
use super::group_test_mesh::*;
use crate::engine::observed;
use crate::*;

/// Recoveries that wait less (a member's wait for a departed owner's room ends sooner).
const QUICK: Cadence = Cadence {
    again: Duration::from_secs(1),
    ..CADENCE
};

/// Generous bounds for what includes real sealing in a debug build on a slow machine.
const SLACK: Duration = Duration::from_secs(20);

/// (Alice, Bob in the call with her, Carol ringing with both their offers).
async fn carol_rung(mesh: &Mesh) -> (usize, usize, usize) {
    let a = mesh.alice();
    let k = (0..3).find(|&j| j != a).unwrap();
    let t = (0..3).find(|&j| j != a && j != k).unwrap();
    let offers = mesh.unrung(k).await;
    mesh.ring(k, &offers).await;
    (a, t, k)
}

async fn ringing(mesh: &Mesh, k: usize) -> bool {
    mesh.nodes[k]
        .dev
        .inner
        .lock()
        .await
        .group_incoming
        .is_some()
}

/// Whose offers device `k`'s ring (or answer) holds, by index.
async fn held(mesh: &Mesh, k: usize) -> Vec<usize> {
    let s = mesh.nodes[k].dev.inner.lock().await;
    let offers = s
        .group_incoming
        .as_ref()
        .or(s.group_claiming.as_ref().map(|c| &c.offer))
        .map(|o| o.offers.keys().cloned().collect::<Vec<_>>())
        .unwrap_or_default();
    let mut held: Vec<usize> = offers.iter().map(|key| mesh.index(key)).collect();
    held.sort();
    held
}

async fn last_line(mesh: &Mesh, k: usize) -> String {
    let s = mesh.nodes[k].dev.inner.lock().await;
    s.history
        .group(&mesh.g.group_id)
        .and_then(|g| g.messages.last().map(|m| m.body.clone()))
        .unwrap_or_default()
}

/// Device `k`'s chat says it missed the call (from whoever's offer rang it first).
async fn missed(mesh: &Mesh, k: usize) {
    let line = last_line(mesh, k).await;
    assert!(
        line.starts_with("📞 Missed group call from "),
        "{k}'s last line: {line:?}"
    );
}

async fn until(within: Duration, what: &str, mut done: impl AsyncFnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + within;
    while !done().await {
        assert!(tokio::time::Instant::now() < deadline, "never: {what}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Alice leaves (Bob is in the call: a leave, her offer withdrawn from Carol's ring) — Carol
/// rings on. Then Bob leaves, the last one in it: Carol's ring stops once the grace for an
/// offer on its way has passed, as a missed call, and nobody's button offers the call.
/// (It rang on to its end; an answer then joined an empty call.)
#[tokio::test]
async fn the_ring_stops_when_the_last_member_in_the_call_leaves() {
    let _device = crate::test_device::share().await;
    let mesh = mesh(QUICK).await;
    let (a, t, k) = carol_rung(&mesh).await;
    mesh.leave(a, false).await;
    assert_eq!(held(&mesh, k).await, vec![t], "Alice's offer withdrawn");
    tokio::time::sleep(GRACE + Duration::from_secs(1)).await;
    assert!(
        ringing(&mesh, k).await,
        "stopped with Bob still in the call"
    );
    observed::take();
    // From before the leave that arms it: the ring cannot stop sooner than the grace after.
    let left = tokio::time::Instant::now();
    mesh.leave(t, false).await;
    until(GRACE + SLACK, "Carol's ring stopped", async || {
        !ringing(&mesh, k).await
    })
    .await;
    assert!(
        left.elapsed() >= GRACE,
        "stopped before the grace for an offer on its way: {:?}",
        left.elapsed()
    );
    let said = observed::take();
    assert!(
        said.iter().any(|e| e.contains(r#""kind":"missed""#)),
        "{said:?}"
    );
    missed(&mesh, k).await;
    for j in 0..3 {
        assert!(mesh.seen(j).await.is_none(), "{j} still offers the call");
    }
}

/// The ring itself runs out moments after the last leave (before the grace): what Carol
/// believes then is what decides her button. Every member who offered her a leg left while
/// she rang — nobody to join. (On real app instances "Join call" stayed for good on
/// the member who never answered.)
#[tokio::test]
async fn a_ring_that_runs_out_after_everyone_left_leaves_nothing_to_join() {
    let _device = crate::test_device::share().await;
    let ring_left = 15;
    let mesh = mesh_full(QUICK, false, ring_left).await;
    let (a, t, k) = carol_rung(&mesh).await;
    let expires = mesh.g.ring.deadline.ring_expires_at;
    // The leaves land in the ring's last seconds.
    while now_secs() + 3 < expires {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    mesh.leave(a, false).await;
    mesh.leave(t, false).await;
    assert!(held(&mesh, k).await.is_empty());
    until(GRACE + SLACK, "the ring ran out", async || {
        !ringing(&mesh, k).await
    })
    .await;
    missed(&mesh, k).await;
    assert!(
        mesh.seen(k).await.is_none(),
        "Carol offers a call nobody is in"
    );
    // And it stays so once the grace has passed too.
    tokio::time::sleep(GRACE).await;
    assert!(mesh.seen(k).await.is_none());
}

/// Alice's leave takes the only offer Carol holds — Bob's, sent as he joined, is still on
/// its way to her. It comes within the grace: Carol rings on.
#[tokio::test]
async fn a_ring_waits_for_an_offer_still_on_its_way() {
    let _device = crate::test_device::share().await;
    let mesh = mesh(QUICK).await;
    let a = mesh.alice();
    let k = (0..3).find(|&j| j != a).unwrap();
    let t = (0..3).find(|&j| j != a && j != k).unwrap();
    let mut offers = mesh.unrung(k).await;
    let bobs = offers.remove(&t).unwrap();
    mesh.ring(k, &offers).await;
    mesh.leave(a, false).await;
    assert!(held(&mesh, k).await.is_empty());
    tokio::time::sleep(Duration::from_millis(500)).await;
    let from = &mesh.nodes[t];
    mesh.nodes[k]
        .dev
        .deliver(offer(
            &mesh.g.group_id,
            &mesh.g.ring,
            &from.name,
            &from.dev.key,
            &bobs,
        ))
        .await;
    tokio::time::sleep(GRACE + Duration::from_secs(1)).await;
    assert!(ringing(&mesh, k).await, "stopped though Bob is in the call");
    assert_eq!(held(&mesh, k).await, vec![t]);
}

/// Bob leaves; Alice, who started it, is still in the call alone and waiting: Carol rings on.
#[tokio::test]
async fn a_ring_goes_on_while_the_starter_waits_in_the_call() {
    let _device = crate::test_device::share().await;
    let mesh = mesh(QUICK).await;
    let (a, t, k) = carol_rung(&mesh).await;
    mesh.leave(t, false).await;
    assert_eq!(held(&mesh, k).await, vec![a]);
    tokio::time::sleep(GRACE + Duration::from_secs(1)).await;
    assert!(
        ringing(&mesh, k).await,
        "stopped while Alice is in the call"
    );
}

/// Carol answered, and her answer is waiting for its winner when Alice and then Bob leave:
/// it ends ("Call ended"), Alice's device — which may still name winners for her ring — is
/// told Carol is not coming, and nothing is left to join.
#[tokio::test]
async fn an_answer_waiting_for_its_winner_ends_when_everyone_left() {
    let _device = crate::test_device::share().await;
    let mesh = mesh(QUICK).await;
    let (a, t, k) = carol_rung(&mesh).await;
    mesh.nodes[k].dev.answered().await;
    mesh.leave(a, false).await;
    observed::take();
    mesh.leave(t, false).await;
    until(GRACE + SLACK, "Carol's answer ended", async || {
        mesh.nodes[k]
            .dev
            .inner
            .lock()
            .await
            .group_claiming
            .is_none()
    })
    .await;
    let said = observed::take();
    assert!(
        said.iter().any(|e| e.contains(r#""kind":"ended""#)),
        "{said:?}"
    );
    assert_eq!(last_line(&mesh, k).await, "📞 Group call ended");
    assert!(mesh.seen(k).await.is_none());
    let mut told = false;
    for envelope in mesh.nodes[k].dev.controls().await {
        if let Some(InboundEvent::GroupCallTerminalV2 { reason, .. }) =
            mesh.nodes[a].dev.open(&envelope).await
        {
            told |= reason == client_core::callstate::CallTerminalReason::DeclinedHere;
        }
    }
    assert!(told, "Alice was not told Carol is not coming");
}

/// A member's word that reached Carol outside her ring while it rang (Bob, back through
/// "Join call": a `resume` offer, which never rings) still stands when her ring ends with
/// every ring offer withdrawn: the call is offered to join.
#[tokio::test]
async fn a_return_seen_while_ringing_still_offers_the_call() {
    let _device = crate::test_device::share().await;
    let mesh = mesh(QUICK).await;
    let (a, t, k) = carol_rung(&mesh).await;
    mesh.leave(a, false).await;
    mesh.leave(t, false).await;
    let from = &mesh.nodes[t];
    mesh.nodes[k]
        .dev
        .deliver(offer_at(
            &mesh.g.group_id,
            &mesh.g.ring,
            &from.name,
            &from.dev.key,
            &ticket(),
            now_secs(),
            true,
        ))
        .await;
    until(GRACE + SLACK, "the ring stopped", async || {
        !ringing(&mesh, k).await
    })
    .await;
    let seen = mesh.seen(k).await.expect("Bob's return forgotten");
    assert!(seen.present.contains_key(&mesh.nodes[t].dev.key));
}
