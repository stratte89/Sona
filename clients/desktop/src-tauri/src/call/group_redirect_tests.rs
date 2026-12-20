//! A member who rings the group while a call of it runs that their device knows nothing of
//! (`group_redirect`), in the call of four of `group_recover_mesh`: real accounts, real
//! sealing, the real offer and terminal handlers, the real start of a ring (its offers
//! sealed and posted); the engines, the relay's mailboxes and the audio played.
//!
//! The ringer's own way in after its ring moved is the call button's path, which opens the
//! audio: it is played by `Mesh::rejoin`, as `group_rejoin_tests` play it.

use std::time::Duration;

use super::group_join::{install_group_call, GroupSetup};
use super::group_recover::{Cadence, CADENCE};
use super::group_recover_mesh::*;
use super::group_redirect::moved;
use super::group_test_mesh::*;
use crate::call::system::switches_tests::a_group_call;
use crate::engine::observed;
use crate::*;
use client_core::callstate::CALL_RING_TIMEOUT_SECS;

/// A device on 0.1.70: it neither shows a ringer in nor moves a ring of its own.
const OLD: Cadence = Cadence {
    redirect: false,
    ..CADENCE
};

/// Pursuit that runs out within a second or two (a ringer that never comes).
const BRIEF: Cadence = Cadence {
    retry: [Duration::from_millis(100); 3],
    again: Duration::from_millis(300),
    ..CADENCE
};

/// Short watch timings for a return that is expected to get in.
fn quick(_: &mut super::group_seen::SeenCall, r: &mut super::group_rejoin::Rejoin) {
    r.probe = Duration::from_secs(6);
    r.give_up = Duration::from_secs(12);
}

/// A call of four in which the member at `k` (by key) is not Alice, who rang it.
async fn mesh_for(k: usize, cadence: Cadence) -> std::sync::Arc<Mesh> {
    for _ in 0..30 {
        let mesh = mesh_of(4, cadence, false, CALL_RING_TIMEOUT_SECS).await;
        if mesh.alice() != k {
            return mesh;
        }
    }
    panic!("no key order with Alice away from {k}");
}

/// Device `k` presses the group's call button with nothing believed: a fresh ring of the
/// group, coordinated by it — as `start_fresh_group_call` does it: the start recorded and
/// the account's call slot taken, its offers sealed to every other member and posted, its
/// call installed by taking the start, the slot given back. `cadence`: its call's (`OLD`:
/// it is on 0.1.70). `tune`: the call before it is installed.
async fn rings(
    mesh: &Mesh,
    k: usize,
    cadence: Cadence,
    tune: impl FnOnce(&mut GroupCallCtl),
) -> Ring {
    rings_with(mesh, k, cadence, tune, false).await
}

/// [`rings`]; `slow`: its call is installed only once a member's word of the running call
/// has reached it (its audio slow to open — the usual case on real devices).
async fn rings_with(
    mesh: &Mesh,
    k: usize,
    cadence: Cadence,
    tune: impl FnOnce(&mut GroupCallCtl),
    slow: bool,
) -> Ring {
    let node = &mesh.nodes[k];
    let ring = ring_by(&node.name, &node.dev.key, CALL_RING_TIMEOUT_SECS);
    let others = {
        let mut s = node.dev.inner.lock().await;
        s.call_setup = true;
        super::group_start::begin_start(
            &mut s,
            &mesh.g.group_id,
            &ring.call_instance,
            &ring.ring_id,
            "ring-y",
            &ring.coordinator,
        );
        s.history
            .group(&mesh.g.group_id)
            .unwrap()
            .members
            .iter()
            .filter(|m| m.username != node.name)
            .cloned()
            .collect::<Vec<_>>()
    };
    let tickets = super::group_control::send_offers_for_group(
        &node.dev.inner,
        &node.dev.client,
        &mesh.g.group_id,
        &ring.call_instance,
        &ring.ring_id,
        &ring.coordinator,
        ring.deadline,
        &others,
    )
    .await
    .expect("the ring's offers went out");
    if slow {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while node
            .dev
            .inner
            .lock()
            .await
            .group_seen
            .get(&mesh.g.group_id)
            .is_none()
        {
            assert!(tokio::time::Instant::now() < deadline, "no word came");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
    let (leg_tx, legs) = tokio::sync::mpsc::unbounded_channel();
    *node.legs.lock().unwrap() = legs;
    let mut call = a_group_call("ring-y", crate::call::switches::CallMedia::inert());
    call.call_instance = ring.call_instance.clone();
    call.ring_id = ring.ring_id.clone();
    call.group_id = mesh.g.group_id.clone();
    call.coordinator = ring.coordinator.clone();
    call.deadline = ring.deadline;
    call.my_key = node.dev.key.clone();
    call.my_tickets = tickets;
    call.leg_tx = leg_tx;
    call.recover_cadence = cadence;
    tune(&mut call);
    {
        let mut s = node.dev.inner.lock().await;
        let retention = call_retention_secs(&s);
        let now = now_secs();
        let _ = s.calls().registry.receive_offer(
            &ring.call_instance,
            &ring.ring_id,
            ring.deadline.created_at,
            ring.deadline.ring_expires_at,
            now,
            retention,
        );
        let _ = s.calls().registry.transition(
            &ring.call_instance,
            &ring.ring_id,
            client_core::callstate::CallPhase::Winner,
            now,
        );
        install_group_call(&mut s, &node.dev.client, call, &GroupSetup::Start)
            .unwrap_or_else(|e| panic!("not installed: {e}"));
        s.call_setup = false;
    }
    ring
}

/// Until a ring of the mesh's group moved into the running call (bounded); `false` if none.
async fn moves(mesh: &Mesh, within: Duration) -> bool {
    let deadline = tokio::time::Instant::now() + within;
    loop {
        if moved::take(&mesh.g.group_id) {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// The call controls of every device, delivered (terminals go through the durable outbox).
async fn flush_all(mesh: &Mesh) {
    for k in 0..mesh.nodes.len() {
        mesh.flush_controls(k).await;
    }
}

/// The rings this test left on its devices, ended under the test's own hold on the device
/// state: a ring's own expiry timer would otherwise end it later, on a runtime thread that
/// holds nothing (`test_device`), after the test.
async fn stop_rings(mesh: &Mesh) {
    for node in &mesh.nodes {
        let ring = node.dev.inner.lock().await.group_incoming.take();
        if let Some(ring) = ring {
            eng().cancel_ring(&ring.ring_handle, "");
        }
    }
}

/// The call `k` is in (or rings, or starts), if any.
async fn call_of(mesh: &Mesh, k: usize) -> Option<String> {
    let s = mesh.nodes[k].dev.inner.lock().await;
    s.group_call.as_ref().map(|c| c.call_instance.clone())
}

/// Member `k` (by key) knows nothing of the call the other three are in and presses the
/// group's call button: its ring reaches them, each answers it busy and shows it in, and
/// within moments its ring is cancelled and it is in the running call — every pair of its up
/// once, in one room, the others' pairs untouched, nobody rung, no recovery left running.
async fn rings_into_the_running_call(k: usize) {
    let mesh = mesh_for(k, CADENCE).await;
    mesh.unrung(k).await;
    assert!(mesh.seen(k).await.is_none(), "it knows of no call");
    observed::take();
    let y = rings(&mesh, k, CADENCE, |_| {}).await;
    assert!(
        moves(&mesh, Duration::from_secs(8)).await,
        "the ring never moved into the running call"
    );
    {
        let s = mesh.nodes[k].dev.inner.lock().await;
        assert!(s.group_call.is_none(), "its ring is still up");
        assert!(s.group_seen.is_over(&y.call_instance), "its ring not over");
        assert!(!s.call_setup, "the call slot was not given back");
    }
    // Each member in the call answered the ring (busy, as before).
    for j in (0..4).filter(|&j| j != k) {
        assert!(
            !mesh.nodes[j].dev.controls().await.is_empty(),
            "{j} answered nothing"
        );
    }
    flush_all(&mesh).await;
    // Every member it rang heard the ring is over (the coordinator's cancel).
    for j in (0..4).filter(|&j| j != k) {
        let s = mesh.nodes[j].dev.inner.lock().await;
        assert!(s.group_seen.is_over(&y.call_instance), "{j} not told");
    }
    // The call button's way in, from what it now believes.
    let watch = mesh.rejoin(k, CADENCE, quick).await;
    mesh.rejoined(k).await;
    assert!(!watch.await.unwrap(), "the way in was given up on");
    for j in (0..4).filter(|&j| j != k) {
        assert_eq!(
            call_of(&mesh, j).await,
            Some(mesh.g.ring.call_instance.clone())
        );
    }
    nothing_rang();
}

#[tokio::test]
async fn a_ringer_owning_all_its_pairs_is_shown_into_the_running_call() {
    rings_into_the_running_call(0).await;
}

#[tokio::test]
async fn a_ringer_owning_some_of_its_pairs_is_shown_into_the_running_call() {
    rings_into_the_running_call(1).await;
    rings_into_the_running_call(2).await;
}

#[tokio::test]
async fn a_ringer_owning_none_of_its_pairs_is_shown_into_the_running_call() {
    rings_into_the_running_call(3).await;
}

/// The members in the call are on 0.1.70: they answer busy and nothing else — the ring goes
/// on as it always did, and the ringer still knows of no call. Its page says they are busy.
#[tokio::test]
async fn members_on_0170_answer_busy_as_before() {
    let mesh = mesh_for(1, OLD).await;
    mesh.unrung(1).await;
    let y = rings(&mesh, 1, CADENCE, |_| {}).await;
    assert!(!moves(&mesh, Duration::from_secs(2)).await, "it moved");
    observed::take();
    flush_all(&mesh).await;
    {
        let s = mesh.nodes[1].dev.inner.lock().await;
        assert_eq!(
            s.group_call.as_ref().map(|c| c.call_instance.clone()),
            Some(y.call_instance.clone()),
            "its ring is gone"
        );
        assert!(s.group_seen.get(&mesh.g.group_id).is_none(), "a belief");
    }
    let page = observed::take();
    let busy = page
        .iter()
        .filter(|e| e.contains(r#""kind":"peer_declined""#) && e.contains(r#""busy":true"#))
        .count();
    assert_eq!(busy, 3, "{page:?}");
    for j in [0, 2, 3] {
        let s = mesh.nodes[j].dev.inner.lock().await;
        assert!(
            s.group_call
                .as_ref()
                .is_some_and(|c| c.recovering.is_empty()),
            "{j} pursues the ringer"
        );
    }
}

/// The ringer is on 0.1.70: it does not move, and its ring goes on as before — but it is told
/// where the call is, so once its ring is over the button joins the call. The members'
/// pursuit of it stops on its own, and their call is untouched throughout.
#[tokio::test]
async fn a_ringer_on_0170_is_offered_the_call_after_its_ring() {
    let mesh = mesh_for(2, BRIEF).await;
    mesh.unrung(2).await;
    let y = rings(&mesh, 2, OLD, |_| {}).await;
    assert!(!moves(&mesh, Duration::from_secs(2)).await, "it moved");
    mesh.recoveries_over(Duration::from_secs(10)).await;
    {
        let s = mesh.nodes[2].dev.inner.lock().await;
        assert_eq!(
            s.group_call.as_ref().map(|c| c.call_instance.clone()),
            Some(y.call_instance.clone()),
            "its ring is gone"
        );
        let seen = s.group_seen.get(&mesh.g.group_id).expect("told nothing");
        assert_eq!(seen.call_instance, mesh.g.ring.call_instance);
    }
    // Its ring ends (it hangs up): the button offers the running call.
    crate::call::group_end::group_call_hangup_inner(&mesh.nodes[2].dev.inner)
        .await
        .unwrap();
    flush_all(&mesh).await;
    assert_eq!(
        mesh.seen(2).await.map(|s| s.call_instance),
        Some(mesh.g.ring.call_instance.clone()),
        "no Join call"
    );
    {
        let e = mesh.engines.lock().unwrap();
        for p in [(0, 1), (0, 3), (1, 3)] {
            assert!(e.heard.contains(&p), "{p:?} dropped");
            assert_eq!(e.connects.get(&p).copied().unwrap_or(0), 0, "{p:?}");
        }
    }
    // And Join call gets it in.
    let watch = mesh.rejoin(2, BRIEF, quick).await;
    mesh.rejoined(2).await;
    assert!(!watch.await.unwrap());
}

/// Two members press call at the same moment and no call runs: each is rung by the other
/// while it rings alone, and nobody shows anybody anywhere — both rings stay as they always
/// did (a device ringing alone redirects nobody).
#[tokio::test]
async fn two_rings_at_once_with_no_call_running_stay_as_before() {
    let _device = crate::test_device::share().await;
    let mesh = mesh_for(1, CADENCE).await;
    // Nobody is in any call.
    for node in &mesh.nodes {
        node.dev.inner.lock().await.group_call = None;
    }
    let (y1, y2) = tokio::join!(
        rings(&mesh, 1, CADENCE, |_| {}),
        rings(&mesh, 2, CADENCE, |_| {})
    );
    assert!(!moves(&mesh, Duration::from_secs(2)).await, "a ring moved");
    flush_all(&mesh).await;
    for (k, y) in [(1, &y1), (2, &y2)] {
        assert_eq!(
            call_of(&mesh, k).await,
            Some(y.call_instance.clone()),
            "{k}"
        );
        let s = mesh.nodes[k].dev.inner.lock().await;
        assert!(
            s.group_call.as_ref().unwrap().recovering.is_empty(),
            "{k} pursues someone"
        );
    }
    for j in 0..4 {
        let s = mesh.nodes[j].dev.inner.lock().await;
        assert!(
            !s.group_seen.is_over(&y1.call_instance) && !s.group_seen.is_over(&y2.call_instance),
            "{j}: a ring was cancelled"
        );
    }
    stop_rings(&mesh).await;
}

/// A member who had just answered the ring (its claim on its way to the ringer) when the
/// ring moved: the ringer's cancel ends that answer cleanly, and the member is then told the
/// call the ring moved into runs ("Join call").
#[tokio::test]
async fn an_answer_in_flight_ends_cleanly_and_is_offered_the_call() {
    let _device = crate::test_device::share().await;
    let mesh = mesh_for(1, CADENCE).await;
    let alice = mesh.alice();
    let out: Vec<usize> = (0..4).filter(|&j| j != alice).take(2).collect();
    let (r, p) = (out[0], out[1]);
    // R and P know nothing of the call; Alice and the fourth are in it with each other.
    mesh.unrung(r).await;
    mesh.unrung(p).await;
    let y = rings(&mesh, r, CADENCE, |_| {}).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while mesh.nodes[p]
        .dev
        .inner
        .lock()
        .await
        .group_incoming
        .is_none()
    {
        assert!(tokio::time::Instant::now() < deadline, "P never rang");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    super::group::group_call_accept_inner(&mesh.nodes[p].dev.inner)
        .await
        .expect("P answers");
    assert!(
        moves(&mesh, Duration::from_secs(8)).await,
        "the ring never moved"
    );
    flush_all(&mesh).await;
    {
        let s = mesh.nodes[p].dev.inner.lock().await;
        assert!(s.group_claiming.is_none(), "P's answer still waits");
        assert!(s.group_call.is_none() && s.group_incoming.is_none());
        assert!(s.group_seen.is_over(&y.call_instance));
    }
    let _watch = mesh.rejoin(r, CADENCE, quick).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let seen = mesh.seen(p).await;
        if seen.is_some_and(|s| s.call_instance == mesh.g.ring.call_instance) {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "P is not offered the call"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Someone is in our ring already (their leg is held): it stays, though a member says
/// another call of the group runs.
#[tokio::test]
async fn a_ring_someone_is_in_stays() {
    let mesh = mesh_for(1, CADENCE).await;
    mesh.unrung(1).await;
    let someone = mesh.nodes[3].dev.key.clone();
    let y = rings(&mesh, 1, CADENCE, |call| {
        call.legs_added.insert(someone);
    })
    .await;
    assert!(!moves(&mesh, Duration::from_secs(2)).await, "it moved");
    assert_eq!(call_of(&mesh, 1).await, Some(y.call_instance));
}

/// A ring this device did not place does not move: rung by another member's ring, a word of
/// the running call is only noted.
#[tokio::test]
async fn a_ring_of_someone_else_does_not_move() {
    let _device = crate::test_device::share().await;
    let mesh = mesh_for(1, CADENCE).await;
    mesh.unrung(1).await;
    mesh.unrung(2).await;
    // Member 2 rings the group (its own ring of another call), and 1 rings with it.
    let other = ring_by(
        &mesh.nodes[2].name,
        &mesh.nodes[2].dev.key,
        CALL_RING_TIMEOUT_SECS,
    );
    let two = &mesh.nodes[2];
    mesh.nodes[1]
        .dev
        .deliver(offer(
            &mesh.g.group_id,
            &other,
            &two.name,
            &two.dev.key,
            &ticket(),
        ))
        .await;
    assert!(mesh.nodes[1]
        .dev
        .inner
        .lock()
        .await
        .group_incoming
        .is_some());
    let a = &mesh.nodes[mesh.alice()];
    let word = offer_at(
        &mesh.g.group_id,
        &mesh.g.ring,
        &a.name,
        &a.dev.key,
        &ticket(),
        now_secs(),
        true,
    );
    mesh.nodes[1].dev.deliver(word).await;
    assert!(!moves(&mesh, Duration::from_millis(500)).await, "it moved");
    let s = mesh.nodes[1].dev.inner.lock().await;
    assert!(s.group_incoming.is_some(), "its ring stopped");
    assert!(
        s.group_seen.get(&mesh.g.group_id).is_some(),
        "the call not noted"
    );
    drop(s);
    stop_rings(&mesh).await;
}

/// A word from someone outside the group moves nothing and is not even noted.
#[tokio::test]
async fn a_stranger_cannot_move_a_ring() {
    let mesh = mesh_for(1, OLD).await; // (the members say nothing of their call)
    mesh.unrung(1).await;
    let y = rings(&mesh, 1, CADENCE, |_| {}).await;
    let mallory = account("mallory");
    let forged = offer_at(
        &mesh.g.group_id,
        &mesh.g.ring,
        "mallory",
        &mallory.ratchet_ref().identity_key(),
        &ticket(),
        now_secs(),
        true,
    );
    mesh.nodes[1].dev.deliver(forged).await;
    assert!(!moves(&mesh, Duration::from_millis(500)).await, "it moved");
    assert_eq!(call_of(&mesh, 1).await, Some(y.call_instance));
    assert!(mesh.nodes[1]
        .dev
        .inner
        .lock()
        .await
        .group_seen
        .get(&mesh.g.group_id)
        .is_none());
}

/// A member in the call shows in only the ring's own coordinator: another member's offer of
/// that ring (one who joined it) is answered busy, and nothing more.
#[tokio::test]
async fn only_the_ringer_is_shown_in() {
    let mesh = mesh_for(1, CADENCE).await;
    mesh.unrung(1).await;
    mesh.unrung(2).await;
    let y = ring_by(
        &mesh.nodes[1].name,
        &mesh.nodes[1].dev.key,
        CALL_RING_TIMEOUT_SECS,
    );
    let joiner = &mesh.nodes[2];
    // A member in the call (neither the ringer nor the joiner).
    let member = 0;
    mesh.nodes[member]
        .dev
        .deliver(offer(
            &mesh.g.group_id,
            &y,
            &joiner.name,
            &joiner.dev.key,
            &ticket(),
        ))
        .await;
    let s = mesh.nodes[member].dev.inner.lock().await;
    assert!(
        s.group_call.as_ref().unwrap().recovering.is_empty(),
        "the joiner is pursued"
    );
}

/// The ringer was in the call and its app died: the members spent their pursuit of it (the
/// owners' rooms, the others' asks) while it was gone. Back knowing nothing — what they sent
/// it has expired — it rings: it is shown in all the same.
async fn spent_then_rings(k: usize) {
    let mesh = mesh_for(k, BRIEF).await;
    mesh.offline(k).await;
    // The members pursue it, and give up (their budget spent).
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let mut over = true;
        for j in (0..4).filter(|&j| j != k) {
            let s = mesh.nodes[j].dev.inner.lock().await;
            over &= s.group_call.as_ref().unwrap().recovering.is_empty();
        }
        if over {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "still pursued");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // Its app comes back knowing nothing; what was sent to it meanwhile has expired.
    {
        let mut s = mesh.nodes[k].dev.inner.lock().await;
        s.group_call = None;
        super::group_seen::clear(&mut s);
    }
    mesh.engines
        .lock()
        .unwrap()
        .mailbox
        .retain(|(to, _)| *to != k);
    mesh.online(k).await;
    assert!(mesh.seen(k).await.is_none(), "it knows of the call");
    let y = rings(&mesh, k, CADENCE, |_| {}).await;
    assert!(
        moves(&mesh, Duration::from_secs(8)).await,
        "the ring never moved into the running call"
    );
    assert!(mesh.nodes[k]
        .dev
        .inner
        .lock()
        .await
        .group_seen
        .is_over(&y.call_instance));
    flush_all(&mesh).await;
    let watch = mesh.rejoin(k, CADENCE, quick).await;
    mesh.rejoined(k).await;
    assert!(!watch.await.unwrap(), "the way in was given up on");
}

#[tokio::test]
async fn a_ringer_whose_pursuit_was_spent_is_shown_in() {
    spent_then_rings(0).await;
    spent_then_rings(3).await;
}

/// The members' word comes while the ring's start is still under way (its audio opening):
/// the ring moves as soon as it is up — what was said meanwhile is not lost when it installs.
#[tokio::test]
async fn a_word_that_comes_while_the_ring_starts_still_moves_it() {
    let mesh = mesh_for(1, CADENCE).await;
    mesh.unrung(1).await;
    let _y = rings_with(&mesh, 1, CADENCE, |_| {}, true).await;
    // Well inside the 10 s an owner takes to post its room again.
    assert!(
        moves(&mesh, Duration::from_secs(4)).await,
        "the word was lost at the install"
    );
    flush_all(&mesh).await;
    let watch = mesh.rejoin(1, CADENCE, quick).await;
    mesh.rejoined(1).await;
    assert!(!watch.await.unwrap());
}
