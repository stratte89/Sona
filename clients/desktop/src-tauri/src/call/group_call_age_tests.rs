//! A group call's no-answer timeout (`group_control::spawn_group_no_answer_timeout`) and a
//! network cut early in the call. Found on the rig: a member whose network died ~20 s into
//! a call she had joined and heard everyone in was ended 28–38 s into the outage — at the
//! ring's signal expiry, when the timeout found no leg up — silently, recorded as an
//! "Unanswered group call", and never came back.
//!
//! The ring's deadlines are brought close here (`mesh_full`): its ring runs out in 3 s and
//! its signal 15 s after, so a cut now lasts past both, as one 20 s into a real call does.

use std::time::Duration;

use super::group_control::spawn_group_no_answer_timeout;
use super::group_end::group_call_hangup_inner;
use super::group_recover::CADENCE;
use super::group_recover_mesh::*;
use super::group_test_mesh::*;
use crate::*;

/// The group thread's call events on device `k`.
async fn call_events(mesh: &Mesh, k: usize) -> Vec<String> {
    let s = mesh.nodes[k].dev.inner.lock().await;
    s.history
        .group(&mesh.g.group_id)
        .map(|g| g.messages.iter().map(|m| m.body.clone()).collect())
        .unwrap_or_default()
}

/// The devices `pick` names lose their network while the ring is still running and get it
/// back after its signal ran out. Every device runs the no-answer timeout its install arms.
async fn cut_early(pick: impl Fn(&Mesh) -> Vec<usize>) {
    let mesh = mesh_full(CADENCE, false, 3).await;
    let cut = &pick(&mesh)[..];
    for node in &mesh.nodes {
        spawn_group_no_answer_timeout(
            node.dev.inner.clone(),
            node.dev.client.clone(),
            mesh.g.ring.call_instance.clone(),
        );
    }
    for &k in cut {
        mesh.offline(k).await;
    }
    // Past the signal's expiry (and the 1 s the timeout's sleep may round down).
    let past = mesh.g.ring.deadline.expires_at + 2;
    while now_secs() < past {
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    for (k, node) in mesh.nodes.iter().enumerate() {
        let s = node.dev.inner.lock().await;
        assert!(
            s.group_call.is_some(),
            "{} ended its call {}",
            node.name,
            if cut.contains(&k) {
                "while cut off"
            } else {
                "while the others were"
            }
        );
    }
    for &k in cut {
        mesh.online(k).await;
    }
    mesh.back(Duration::from_secs(20)).await;
    let dropped: Vec<(usize, usize)> = [(0, 1), (0, 2), (1, 2)]
        .into_iter()
        .filter(|(i, j)| cut.contains(i) || cut.contains(j))
        .collect();
    mesh.settled(&dropped).await;
    // A call they were connected in, all along: its end says so.
    for &k in cut {
        assert!(
            !call_events(&mesh, k)
                .await
                .iter()
                .any(|e| e.contains("Unanswered")),
            "recorded as unanswered"
        );
        group_call_hangup_inner(&mesh.nodes[k].dev.inner)
            .await
            .unwrap();
        let events = call_events(&mesh, k).await;
        let last = events.last().cloned().unwrap_or_default();
        assert!(last.starts_with("📞 Group call · "), "{last:?}");
    }
}

/// Who is Alice, the coordinator (devices are ordered by key).
fn alice(mesh: &Mesh) -> usize {
    (0..3).find(|&k| mesh.nodes[k].name == "alice").unwrap()
}

/// The rig's case: a member cut early.
#[tokio::test]
async fn a_member_cut_off_early_in_a_call_stays_in_it() {
    cut_early(|mesh| vec![(alice(mesh) + 1) % 3]).await;
}

/// The coordinator cut early: its own timeout would end the call — and, as its coordinator,
/// end it for everyone once its terminal got out.
#[tokio::test]
async fn the_coordinator_cut_off_early_in_a_call_stays_in_it() {
    cut_early(|mesh| vec![alice(mesh)]).await;
}

/// The two members who are not the coordinator, both cut early.
#[tokio::test]
async fn two_members_cut_off_early_stay_in_the_call() {
    cut_early(|mesh| (0..3).filter(|&k| k != alice(mesh)).collect()).await;
}

/// Unchanged: a member who never had a pair connected still gives up when the ring's
/// signal runs out — "Unanswered", and the log says why.
#[tokio::test]
async fn a_member_never_connected_still_gives_up() {
    let g = group(1);
    let bob = device(&g, "bob", BOB);
    bob.in_call(&g, &g.ring).await;
    spawn_group_no_answer_timeout(
        bob.inner.clone(),
        bob.client.clone(),
        g.ring.call_instance.clone(),
    );
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    while bob.inner.lock().await.group_call.is_some() {
        assert!(tokio::time::Instant::now() < deadline, "never gave up");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let s = bob.inner.lock().await;
    let events: Vec<String> = s
        .history
        .group(&g.group_id)
        .map(|g| g.messages.iter().map(|m| m.body.clone()).collect())
        .unwrap_or_default();
    assert_eq!(
        events.last().map(String::as_str),
        Some("📞 Unanswered group call")
    );
}
