//! Getting back into a running group call (`group_rejoin`), in the call of three of
//! `group_recover_mesh` (real accounts, real sealing, the real offer and terminal
//! handlers, recovery and joins; the engines and the relay's mailboxes played).
//!
//! The mesh's members sort by key: 0 owns both its pairs, 2 neither — so each scenario is
//! run from every side of glare.

use std::time::Duration;

use super::group_recover::{Cadence, CADENCE};
use super::group_recover_mesh::*;
use super::group_test_mesh::*;
use crate::engine::observed;
use crate::*;

/// A 0.1.69 member in the call: everything it does with a member coming back is what
/// 0.1.69's handlers already did (`group_offer`), save the ask back (`Cadence::rejoin_ask`).
const OLD: Cadence = Cadence {
    rejoin_ask: None,
    ..CADENCE
};

/// The members other than `k` run `cadence` (`OLD`: they are 0.1.69 members).
async fn members_run(mesh: &Mesh, k: usize, cadence: Cadence) {
    for (j, node) in mesh.nodes.iter().enumerate() {
        if j != k {
            if let Some(call) = node.dev.inner.lock().await.group_call.as_mut() {
                call.recover_cadence = cadence;
            }
        }
    }
}

/// A call of three in which the member at `k` (by key: 0 owns both its pairs, 2 neither) is
/// not Alice, who rang it (her leaving and coming back: `group_leave_tests`). Keys are
/// random: the accounts are made again until the order fits.
async fn mesh_for(
    k: usize,
    cadence: Cadence,
    strangers: bool,
    ring_left: u64,
) -> std::sync::Arc<Mesh> {
    for _ in 0..30 {
        let mesh = mesh_full(cadence, strangers, ring_left).await;
        if mesh.alice() != k {
            return mesh;
        }
    }
    panic!("no key order with Alice away from {k}");
}

/// Short watch timings for a return that is expected to get in (it never fires then).
fn quick(_: &mut super::group_seen::SeenCall, r: &mut super::group_rejoin::Rejoin) {
    r.probe = Duration::from_secs(6);
    r.give_up = Duration::from_secs(12);
}

async fn departed(mesh: &Mesh, j: usize, name: &str) -> bool {
    let s = mesh.nodes[j].dev.inner.lock().await;
    s.group_call
        .as_ref()
        .is_some_and(|c| c.departed.contains(name))
}

/// Member `k` hangs up, and later presses the group's call button: it is back in the call
/// — every pair of its back once, in one room — without anybody being rung.
async fn leave_and_return(k: usize, terminal_first: bool, cadence: Cadence) {
    let mesh = mesh_for(
        k,
        CADENCE,
        false,
        client_core::callstate::CALL_RING_TIMEOUT_SECS,
    )
    .await;
    observed::take();
    mesh.leave(k, terminal_first).await;
    let name = mesh.nodes[k].name.clone();
    for j in (0..3).filter(|&j| j != k) {
        assert!(
            departed(&mesh, j, &name).await,
            "{j} did not see {name} leave"
        );
    }
    let seen = mesh.seen(k).await.expect("the call goes on without us");
    assert_eq!(seen.present.len(), 2, "who was in it when we left");
    members_run(&mesh, k, cadence).await;
    // Our leave settles before we come back (a pair's owner gave up offering us rooms).
    tokio::time::sleep(Duration::from_millis(500)).await;
    let watch = mesh.rejoin(k, cadence, quick).await;
    mesh.rejoined(k).await;
    assert!(!watch.await.unwrap(), "the return was given up on");
    assert!(
        mesh.seen(k).await.is_none(),
        "still offered as a call to join"
    );
    for j in (0..3).filter(|&j| j != k) {
        assert!(
            !departed(&mesh, j, &name).await,
            "{j} still holds {name} as gone"
        );
    }
    nothing_rang();
}

#[tokio::test]
async fn a_member_who_left_gets_back_in_owning_both_its_pairs() {
    leave_and_return(0, false, CADENCE).await;
}

#[tokio::test]
async fn a_member_who_left_gets_back_in_owning_one_pair() {
    leave_and_return(1, true, CADENCE).await;
}

#[tokio::test]
async fn a_member_who_left_gets_back_in_owning_neither_pair() {
    leave_and_return(2, false, CADENCE).await;
}

/// The members still in the call are on 0.1.69: they take the returning member in with
/// what they already do for a member whose leg dropped.
#[tokio::test]
async fn members_on_0169_take_a_returning_member_in() {
    for k in 0..3 {
        leave_and_return(k, k == 1, OLD).await;
    }
}

/// Member `k` is rung and declines (or the ring runs out: `missed`); later it presses the
/// call button and is in the call. `expired`: the offers its ring held had expired by then
/// (their owners' rooms are not kept), so an owner still holding the unused room it offered
/// with the ring joins it at our first word and offers it at our second.
async fn rung_then_join(k: usize, missed: bool, expired: bool, cadence: Cadence) {
    let _device = crate::test_device::share().await;
    let ring_left = if missed {
        2
    } else {
        client_core::callstate::CALL_RING_TIMEOUT_SECS
    };
    let mesh = mesh_for(k, CADENCE, false, ring_left).await;
    members_run(&mesh, k, cadence).await;
    let offers = mesh.unrung(k).await;
    mesh.ring(k, &offers).await;
    let dev = &mesh.nodes[k].dev;
    if missed {
        // The notification off the device's one ring slot now, from the test's own thread:
        // the ring's own timer runs on the engine's runtime, where this test's hold on the
        // device is not seen. What is tested is that timer's end of the ring.
        let handle = dev
            .inner
            .lock()
            .await
            .group_incoming
            .as_ref()
            .unwrap()
            .ring_handle
            .clone();
        eng().cancel_ring(&handle, "");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while dev.inner.lock().await.group_incoming.is_some() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the ring never ran out"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    } else {
        crate::call::group_end::group_call_decline_inner(&dev.inner)
            .await
            .expect("declined");
        mesh.flush_controls(k).await;
        let name = mesh.nodes[k].name.clone();
        for j in (0..3).filter(|&j| j != k) {
            assert!(
                departed(&mesh, j, &name).await,
                "{j} did not hear the decline"
            );
        }
    }
    let seen = mesh.seen(k).await.expect("rung and not in it: joinable");
    assert_eq!(
        seen.present.len(),
        2,
        "every member who offered a leg is in it"
    );
    let owners = (0..3)
        .filter(|&j| j != k && mesh.nodes[j].dev.key < mesh.nodes[k].dev.key)
        .count();
    assert_eq!(seen.rooms.len(), owners, "the owners' rooms are kept");
    observed::take();
    let watch = mesh
        .rejoin(k, CADENCE, |seen, r| {
            if expired {
                seen.rooms.clear();
            }
            quick(seen, r);
        })
        .await;
    mesh.rejoined(k).await;
    assert!(!watch.await.unwrap(), "the join was given up on");
    nothing_rang();
}

#[tokio::test]
async fn a_member_who_declined_joins_later() {
    for k in 0..3 {
        rung_then_join(k, false, false, CADENCE).await;
    }
}

#[tokio::test]
async fn a_member_who_declined_joins_after_the_ring_s_offers_expired() {
    for k in 0..3 {
        rung_then_join(k, false, true, CADENCE).await;
    }
}

#[tokio::test]
async fn a_member_who_missed_the_ring_joins_later() {
    for k in 0..3 {
        rung_then_join(k, true, false, CADENCE).await;
    }
}

/// The owners in the call are on 0.1.69 and hold the unused room they offered with the
/// ring: our first word has them sit in it, our second has them offer it again.
#[tokio::test]
async fn a_late_join_reaches_0169_owners_holding_an_unused_room() {
    rung_then_join(2, false, true, OLD).await;
    rung_then_join(1, true, true, OLD).await;
}

/// The call ended while this device heard nothing of it (the last leaves never reached
/// it). Pressing the button finds nobody within the watch's first look: our side is ended,
/// every member told we are not coming, the call remembered as over — and a fresh call is
/// what the button starts now. Nobody is left believing it runs.
#[tokio::test]
async fn a_return_to_a_call_that_ended_unseen_gives_up_fast() {
    let k = 1;
    let mesh = mesh_for(
        k,
        CADENCE,
        false,
        client_core::callstate::CALL_RING_TIMEOUT_SECS,
    )
    .await;
    mesh.leave(k, false).await;
    // Everybody else hangs up, unheard here.
    for j in (0..3).filter(|&j| j != k) {
        let gc = mesh.nodes[j].dev.inner.lock().await.group_call.take();
        drop(gc);
    }
    observed::take();
    let began = tokio::time::Instant::now();
    let watch = mesh
        .rejoin(k, CADENCE, |seen, r| {
            seen.heard_at = 0; // nobody has said anything about it for a while
            r.probe = Duration::from_secs(2);
            r.give_up = Duration::from_secs(10);
        })
        .await;
    assert!(
        watch.await.unwrap(),
        "a call nobody is in was not given up on"
    );
    let took = began.elapsed();
    assert!(took < Duration::from_secs(4), "gave up after {took:?}");
    let dev = &mesh.nodes[k].dev;
    assert!(dev.inner.lock().await.group_call.is_none(), "still in it");
    assert!(
        mesh.seen(k).await.is_none(),
        "still offered as a call to join"
    );
    let said = observed::take();
    assert!(
        said.iter().any(|e| e.contains(r#""kind":"rejoin_over""#)),
        "the page was not told: {said:?}"
    );
    // A fresh start now starts: the call is over here, and `group_call_start_inner`
    // finds nothing to join.
    assert!(dev
        .inner
        .lock()
        .await
        .group_seen
        .is_over(&mesh.g.ring.call_instance));
    // Our offers reached the others, outside the call: they believed it ran, with us in
    // it — until our word that we are not coming.
    let terminals = dev.controls().await;
    assert!(!terminals.is_empty(), "nobody was told we are not coming");
    mesh.flush_controls(k).await;
    for j in (0..3).filter(|&j| j != k) {
        assert!(mesh.seen(j).await.is_none(), "{j} still believes it runs");
    }
    nothing_rang();
}

/// Two members who left press the button at the same moment. Each knows the other left;
/// neither knows which of them sits in their pair's room — the pair comes back anyway, by
/// the owner's word and the other's ask back.
#[tokio::test]
async fn two_members_who_left_come_back_at_once() {
    let mesh = mesh(CADENCE).await;
    let a = mesh.alice();
    let (i, j) = match a {
        0 => (1, 2),
        1 => (0, 2),
        _ => (0, 1),
    };
    mesh.leave(i, false).await;
    mesh.leave(j, true).await;
    observed::take();
    let (wi, wj) = tokio::join!(
        mesh.rejoin(i, CADENCE, quick),
        mesh.rejoin(j, CADENCE, quick)
    );
    mesh.back(Duration::from_secs(25)).await;
    mesh.recoveries_over(Duration::from_secs(15)).await;
    assert!(!wi.await.unwrap() && !wj.await.unwrap());
    {
        let e = mesh.engines.lock().unwrap();
        for p in [(0, 1), (0, 2), (1, 2)] {
            assert_eq!(e.connects.get(&p).copied().unwrap_or(0), 1, "{p:?}");
        }
    }
    mesh.caps_both_ways(Duration::from_secs(5)).await;
    nothing_rang();
}

/// Our app restarted mid-call: the others bring our pairs back as for a drop, and what they
/// send meanwhile tells this device the call runs (and holds the owners' rooms). The
/// button gets us back, with those recoveries still running.
#[tokio::test]
async fn a_member_back_from_a_restart_gets_in_while_its_pairs_are_recovered() {
    for k in 0..3 {
        let mesh = mesh(CADENCE).await;
        mesh.offline(k).await;
        // The app goes: our side of the call with it, without a word.
        let gc = mesh.nodes[k].dev.inner.lock().await.group_call.take();
        drop(gc);
        // The owners' first rooms, and their offers, wait for us in the mailbox.
        tokio::time::sleep(Duration::from_secs(3)).await;
        mesh.online(k).await;
        let seen = mesh.seen(k).await;
        // A member owning no pair of ours (k == 0) says nothing before it asks, 10 s on.
        if k == 0 {
            assert!(seen.is_none());
            tokio::time::sleep(Duration::from_secs(9)).await;
        }
        assert!(
            mesh.seen(k).await.is_some(),
            "the recoveries did not tell us"
        );
        observed::take();
        let watch = mesh.rejoin(k, CADENCE, quick).await;
        mesh.rejoined(k).await;
        assert!(!watch.await.unwrap());
        nothing_rang();
    }
}

/// A member who is not a contact of the one coming back (they know each other only from
/// the group) takes it back in, and is taken back in.
#[tokio::test]
async fn members_who_are_not_contacts_get_back_in() {
    let mesh = mesh_with(CADENCE, true).await;
    let k = (0..3).find(|&k| k != mesh.alice()).unwrap();
    mesh.leave(k, false).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    let watch = mesh.rejoin(k, CADENCE, quick).await;
    mesh.rejoined(k).await;
    assert!(!watch.await.unwrap());
}

/// The starter's hang-up ends the call for everyone when she is the last one in it — and
/// the members who had left it no longer offer it as a call to join. (Through 0.1.69 any
/// hang-up of hers did, with the third member still in the call; since 0.1.70 that is a
/// leave: `group_leave_tests`.)
#[tokio::test]
async fn the_starter_hanging_up_last_ends_it_for_everyone() {
    let mesh = mesh(CADENCE).await;
    let a = mesh.alice();
    let k = (0..3).find(|&k| k != a).unwrap();
    let third = (0..3).find(|&j| j != a && j != k).unwrap();
    mesh.leave(k, false).await;
    assert!(mesh.seen(k).await.is_some());
    mesh.leave(third, true).await;
    assert!(
        mesh.seen(third).await.is_some(),
        "the starter is still in it"
    );
    crate::call::group_end::group_call_hangup_inner(&mesh.nodes[a].dev.inner)
        .await
        .unwrap();
    mesh.flush_controls(a).await;
    for j in 0..3 {
        let s = mesh.nodes[j].dev.inner.lock().await;
        assert!(
            s.group_seen.is_over(&mesh.g.ring.call_instance),
            "{j}: the starter's last hang-up did not end the call"
        );
    }
    for j in 0..3 {
        assert!(mesh.seen(j).await.is_none(), "{j} offers an ended call");
    }
    // A member's offer for it, late (a recovery's round in flight): it stays over.
    let from = &mesh.nodes[third];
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
    assert!(
        mesh.seen(k).await.is_none(),
        "a late offer brought an ended call back"
    );
}

/// A first message from `from` to `to`, opened: a session both ways.
async fn hello(from: &Device, to: &Device, to_name: &str) {
    let envelope = {
        let mut s = from.inner.lock().await;
        let account = s.account.as_mut().unwrap();
        from.client
            .prepare_message(account, &contact_for(to_name, &to.key), "hello")
            .unwrap()
            .envelope
    };
    assert!(to.open(&envelope).await.is_some(), "the hello");
}

/// A live leg feed for a device's call (what the engine would read), kept by the test.
fn feed(
    call: &mut GroupCallCtl,
) -> tokio::sync::mpsc::UnboundedReceiver<client_core::groupcall::GroupLeg> {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    call.leg_tx = tx;
    rx
}

/// Member X was in the call on its linked device A, and left; X comes back on its device
/// B, which was rung for the call and saw it answered on A (`elsewhere`). The member in
/// the call (M) takes B in — its leave cleared, a pair with B's key, one room for both —
/// whichever of M and B owns the pair. The rooms of B's ring were A's (it answered): B does
/// not keep them.
async fn another_device(b_owns: bool) {
    use super::group_test_mesh::Pair as RealPair;
    let RealPair {
        g,
        owner,
        owner_name,
        peer,
        peer_name,
    } = real_pair();
    hello(&owner, &peer, peer_name).await;
    let ((m, m_name), (b, x)) = if b_owns {
        ((&peer, peer_name), (&owner, owner_name))
    } else {
        ((&owner, owner_name), (&peer, peer_name))
    };
    m.asked.admit_joins();
    b.asked.admit_joins();
    const A: &str = "q-key-of-device-a";
    // A linked device's id: random lowercase hex, as a call's ids are.
    let a_id = client_core::callstate::random_call_id();
    let device = |id: &str, key: &str| client_core::history::RosterDevice {
        device_id: id.into(),
        identity_key: key.into(),
        signing_key: String::new(),
    };
    m.inner
        .lock()
        .await
        .history
        .pin_roster(x, 1, 1, &b.key, vec![device("0", &b.key), device(&a_id, A)])
        .unwrap();
    // M in the call with X's device A, their pair in a room M offered.
    m.in_call(&g, &g.ring).await;
    let t_a = ticket();
    let _m_legs = {
        let mut s = m.inner.lock().await;
        let call = s.group_call.as_mut().unwrap();
        call.my_tickets.insert(x.to_string(), t_a.clone());
        call.used_call_ids.insert(t_a.0.clone());
        call.legs_added.insert(A.to_string());
        call.connected
            .lock()
            .unwrap()
            .insert(A.to_string(), x.to_string());
        feed(call)
    };
    // A leaves: its terminal, then its leg is seen to go.
    super::group_signal::handle_group_answer_signal(
        &m.inner,
        &m.client,
        InboundEvent::GroupCallTerminalV2 {
            sender_identity_key: A.into(),
            group_id: g.group_id.clone(),
            call_instance_id: g.ring.call_instance.clone(),
            ring_id: g.ring.ring_id.clone(),
            reason: client_core::callstate::CallTerminalReason::DeclinedHere,
            actor_device_id: a_id.clone(),
            coordinator_username: g.ring.coordinator.username.clone(),
            coordinator_identity_key: g.ring.coordinator.identity_key.clone(),
            coordinator_device_id: g.ring.coordinator.device_id.clone(),
            expires_at: g.ring.deadline.expires_at,
        },
    )
    .await;
    {
        let s = m.inner.lock().await;
        let call = s.group_call.as_ref().unwrap();
        assert!(call.departed.contains(x), "A's leave did not count");
        call.connected.lock().unwrap().remove(A);
    }
    super::group_recover::peer_left(
        &m.inner,
        &m.client,
        &g.ring.call_instance,
        A,
        Some(x.to_string()),
    )
    .await;
    // B was rung, and saw the call answered on A.
    {
        let mut s = b.inner.lock().await;
        let offer = PendingGroupOffer {
            call_instance: g.ring.call_instance.clone(),
            ring_id: g.ring.ring_id.clone(),
            ring_handle: "ring".into(),
            group_id: g.group_id.clone(),
            group_name: "G".into(),
            rang_by_username: "alice".into(),
            coordinator: g.ring.coordinator.clone(),
            deadline: g.ring.deadline,
            offers: std::collections::HashMap::from([(
                m.key.clone(),
                (m_name.to_string(), t_a.0.clone(), t_a.1.clone()),
            )]),
            peer_caps: Default::default(),
        };
        super::group_seen::ring_over(&mut s, &offer, true);
    }
    let seen =
        super::group_seen::running(&*b.inner.lock().await, &g.group_id).expect("joinable from B");
    assert!(
        seen.elsewhere && seen.rooms.is_empty(),
        "A's rooms kept on B"
    );
    // B presses the button.
    let mut call = crate::call::system::switches_tests::a_group_call(
        "rejoin",
        crate::call::switches::CallMedia::inert(),
    );
    call.call_instance = g.ring.call_instance.clone();
    call.ring_id = g.ring.ring_id.clone();
    call.group_id = g.group_id.clone();
    call.coordinator = g.ring.coordinator.clone();
    call.deadline = g.ring.deadline;
    call.my_key = b.key.clone();
    let _b_legs = feed(&mut call);
    {
        let mut s = b.inner.lock().await;
        super::group_join::install_group_call(
            &mut s,
            &b.client,
            call,
            &super::group_join::GroupSetup::Rejoin,
        )
        .unwrap();
    }
    observed::take();
    super::group_rejoin::begin(&b.inner, &b.client, &g.ring.call_instance, seen).await;
    // What each posts reaches the other; until both have asked for one fresh room.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let common = loop {
        for envelope in b.take_posted() {
            m.receive(envelope).await;
        }
        for envelope in m.take_posted() {
            b.receive(envelope).await;
        }
        let (mr, br) = (
            m.asked.rooms.lock().unwrap().clone(),
            b.asked.rooms.lock().unwrap().clone(),
        );
        if let Some(room) = br.iter().find(|r| mr.contains(r)) {
            break room.clone();
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "never in one room: M {mr:?}, B {br:?}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert_ne!(common, t_a.0, "the room A used was used again");
    let s = m.inner.lock().await;
    let call = s.group_call.as_ref().unwrap();
    assert!(
        !call.departed.contains(x),
        "B's return did not clear X's leave"
    );
    assert!(call.legs_added.contains(&b.key), "no leg for B");
    drop(s);
    // The pair heard at both ends, as the media pumps have it; whatever each says then
    // reaches the other. Both know the other can see shares, whoever owns it.
    for (me, them) in [(m, b), (b, m)] {
        super::group_recover::mark_heard(
            &mut *me.inner.lock().await,
            &g.ring.call_instance,
            &them.key,
        );
    }
    use client_core::groupshare::{local_group_caps, supports_group_share};
    let knows = |d: &Device, of: &str| {
        let d = d.inner.clone();
        let of = of.to_string();
        async move {
            d.lock()
                .await
                .group_call
                .as_ref()
                .is_some_and(|c| c.peer_caps.group_share(&of))
        }
    };
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while supports_group_share(&local_group_caps())
        && !(knows(m, &b.key).await && knows(b, &m.key).await)
    {
        for envelope in b.take_posted() {
            m.receive(envelope).await;
        }
        for envelope in m.take_posted() {
            b.receive(envelope).await;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "caps not known both ways: M of B {}, B of M {}",
            knows(m, &b.key).await,
            knows(b, &m.key).await
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    nothing_rang();
}

#[tokio::test]
async fn a_member_back_on_another_device_gets_in() {
    another_device(false).await;
    another_device(true).await;
}
