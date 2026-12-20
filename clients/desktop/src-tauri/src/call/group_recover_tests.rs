//! A dropped pair coming back (`group_recover`), in a call of three (`group_recover_mesh`).

use std::time::Duration;

use super::group_recover::{Cadence, CADENCE};
use super::group_recover_mesh::*;
use super::group_test_mesh::*;
use crate::*;

/// **A1.** The owner of two pairs (the smallest key) loses its network for `outage`: both
/// its pairs drop, and it is the one to bring them back — and every offer it makes
/// meanwhile fails. It used to post once, fail, and stop: neither pair ever came back. It
/// keeps at it now, spending none of its budget on offers that never got out, and both
/// pairs are back soon after its network is — each once, both ends in the same room.
/// `alone`: the members never ask, so it is the owner's persistence alone that does it.
async fn owner_offline(outage: Duration, alone: bool) {
    let mesh = mesh(CADENCE).await;
    if alone {
        mesh.never_asks(1).await;
        mesh.never_asks(2).await;
    }
    mesh.offline(0).await;
    tokio::time::sleep(outage).await;
    mesh.online(0).await;
    mesh.back(Duration::from_secs(15)).await;
    mesh.settled(&[(0, 1), (0, 2)]).await;
}

#[tokio::test]
async fn an_owner_offline_for_15_s_gets_its_pairs_back() {
    owner_offline(Duration::from_secs(15), true).await;
}

/// Longer than the members go on asking (their budget is spent while the owner is away).
#[tokio::test]
#[ignore = "45 s of real time: run with `--ignored group_recover`"]
async fn an_owner_offline_for_45_s_gets_its_pairs_back() {
    owner_offline(Duration::from_secs(45), false).await;
}

/// Longer than an offer lives (what the members sent meanwhile has expired), and close to
/// the relay's reap of a one-member room.
#[tokio::test]
#[ignore = "100 s of real time: run with `--ignored group_recover`"]
async fn an_owner_offline_for_100_s_gets_its_pairs_back() {
    owner_offline(Duration::from_secs(100), false).await;
}

/// The member of two pairs (the largest key) loses its network for 100 s. Its owners'
/// rooms reach the relay and go unanswered: they stop after their budget, sitting in their
/// last room, and what they sent has expired by the time the member is back. The member
/// asks — it spent nothing while its asks could not get out — and the owners offer again:
/// both pairs come back.
#[tokio::test]
#[ignore = "100 s of real time: run with `--ignored group_recover`"]
async fn a_member_offline_for_100_s_gets_its_pairs_back() {
    let mesh = mesh(CADENCE).await;
    mesh.offline(2).await;
    tokio::time::sleep(Duration::from_secs(100)).await;
    mesh.online(2).await;
    mesh.back(Duration::from_secs(15)).await;
    mesh.settled(&[(0, 2), (1, 2)]).await;
}

/// The member's mirror: the owner's own join of the room it offers fails (here: its relay
/// refuses joins for a while; posts still get out), while the member takes the room and
/// waits in it alone. That join used to be given up on — nothing tried it again, and the
/// member waited in a room the owner never came to. The owner tries again (a fresh room,
/// since the member may have used the old one), the member follows to the newer room, and
/// the pair is back once the owner's joins go through.
///
/// Either end sees to it: the owner, whose own join failed (`member_asks` false: the member
/// never asks), or the member, which asks again after waiting alone — and the owner, whose
/// room went out long enough ago for the member to have used it, gives it a fresh one.
async fn owner_join_fails(member_asks: bool) {
    let mesh = mesh(Cadence {
        again: Duration::from_millis(500),
        retry: [Duration::from_millis(200); 3],
        ..CADENCE
    })
    .await;
    if !member_asks {
        mesh.never_asks(2).await;
    }
    let owner = &mesh.nodes[0];
    owner.dev.asked.refuse_joins();
    mesh.drop_pairs(|i, j| (i, j) == (0, 2)).await;
    // The member is in a room of the owner's; the owner has tried to join it, and failed.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        let waiting_alone = mesh
            .engines
            .lock()
            .unwrap()
            .legs
            .contains_key(&(2, owner.dev.key.clone()));
        if waiting_alone && !owner.dev.asked.rooms.lock().unwrap().is_empty() {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "no room was taken");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    owner.dev.asked.admit_joins();
    mesh.back(Duration::from_secs(15)).await;
    mesh.settled(&[(0, 2)]).await;
}

#[tokio::test]
async fn an_owner_whose_join_fails_tries_again_and_the_member_follows() {
    owner_join_fails(false).await;
}

#[tokio::test]
async fn a_member_waiting_alone_asks_and_gets_a_fresh_room() {
    owner_join_fails(true).await;
}

/// An offer in flight when the pair is heard: the owner's round checks the pair — not
/// heard — and posts, and that post is held on its way into the relay until the pair is
/// heard and both shells know. (Found on a Windows runner, where it read as an offer sent
/// after the pair was back.) Let in then, it changes nothing: the member refuses a room it
/// is in and holds a newer one, the owner joins nothing more, and its recovery ends.
///
/// `fresh`: the owner's own join had failed, so the round in flight offers a fresh room —
/// and the pair comes back meanwhile in the old one, the owner rejoining it when the member
/// asks. Otherwise the owner sits in its room, its leg on its way to a slow engine, and the
/// round in flight offers that room again.
async fn offer_in_flight(fresh: bool) {
    let mesh = mesh(Cadence {
        again: Duration::from_millis(500),
        retry: [Duration::from_millis(200); 3],
        ..CADENCE
    })
    .await;
    mesh.never_asks(2).await;
    let (owner, member) = (&mesh.nodes[0], &mesh.nodes[2]);
    if fresh {
        owner.dev.asked.refuse_joins();
    } else {
        mesh.slow(0);
    }
    mesh.drop_pairs(|i, j| (i, j) == (0, 2)).await;
    let until = |what: &'static str| {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
        move || assert!(tokio::time::Instant::now() < deadline, "{what}")
    };
    // The member is in the owner's room; the owner has tried to join it (and failed, or its
    // leg is on its way).
    let check = until("no room was taken");
    loop {
        let taken = mesh
            .engines
            .lock()
            .unwrap()
            .legs
            .contains_key(&(2, owner.dev.key.clone()));
        if taken && !owner.dev.asked.rooms.lock().unwrap().is_empty() {
            break;
        }
        check();
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    // The owner's next round: its offer held on the way in.
    owner.dev.asked.hold_posts();
    let check = until("no round was posted");
    while owner
        .dev
        .asked
        .holding
        .load(std::sync::atomic::Ordering::SeqCst)
        == 0
    {
        check();
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    if fresh {
        // The member asks: the owner rejoins the room it never got into.
        owner.dev.asked.admit_joins();
        let g = &mesh.g;
        let ask = offer_at(
            &g.group_id,
            &g.ring,
            &member.name,
            &member.dev.key,
            &ticket(),
            now_secs(),
            true,
        );
        owner.dev.deliver(ask).await;
    } else {
        mesh.release(0);
    }
    mesh.back(Duration::from_secs(15)).await;
    let rooms = (
        owner.dev.asked.rooms.lock().unwrap().len(),
        member.dev.asked.rooms.lock().unwrap().len(),
    );
    let arrived = mesh.arrived();
    owner.dev.asked.let_posts_in();
    mesh.settled(&[(0, 2)]).await;
    // The offer in flight — and, with group sharing on, the caps offer the member owes
    // the owner once the pair is heard (`group_offer::tell_caps`), when it had not reached
    // the relay before the count was taken.
    let late = mesh.arrived() - arrived;
    let caps = usize::from(client_core::groupshare::supports_group_share(
        &client_core::groupshare::local_group_caps(),
    ));
    assert!(
        (1..=1 + caps).contains(&late),
        "the offer in flight: {late} arrived"
    );
    assert_eq!(
        (
            owner.dev.asked.rooms.lock().unwrap().len(),
            member.dev.asked.rooms.lock().unwrap().len(),
        ),
        rooms,
        "a room was joined after the pair was back"
    );
}

#[tokio::test]
async fn an_offer_in_flight_when_the_pair_is_heard_changes_nothing() {
    offer_in_flight(false).await;
}

#[tokio::test]
async fn a_fresh_room_in_flight_when_the_pair_is_heard_is_not_joined() {
    offer_in_flight(true).await;
}

/// Whatever may still reach the other end once a pair is back is inert there: the owner's
/// room the pair is in (refused — a key is used once), a newer room of the owner's (held
/// behind the heard leg, not joined), the member's ask (the owner, hearing the member, does
/// nothing). No room joined, nothing posted, no recovery begun, the pair where it was.
#[tokio::test]
async fn a_late_offer_once_the_pair_is_back_changes_nothing() {
    let mesh = mesh(Cadence {
        again: Duration::from_millis(500),
        retry: [Duration::from_millis(200); 3],
        ..CADENCE
    })
    .await;
    mesh.drop_pairs(|i, j| (i, j) == (0, 2)).await;
    mesh.back(Duration::from_secs(15)).await;
    mesh.settled(&[(0, 2)]).await;
    let (owner, member) = (&mesh.nodes[0], &mesh.nodes[2]);
    let shared = {
        let s = owner.dev.inner.lock().await;
        s.group_call.as_ref().unwrap().my_tickets[&member.name].clone()
    };
    let rooms = || {
        (
            owner.dev.asked.rooms.lock().unwrap().len(),
            member.dev.asked.rooms.lock().unwrap().len(),
        )
    };
    let (before, arrived) = (rooms(), mesh.arrived());
    let legs = mesh.engines.lock().unwrap().legs.clone();
    let now = now_secs();
    for (room, at) in [(shared, now), (ticket(), now + 1)] {
        let g = &mesh.g;
        let from_owner = offer_at(
            &g.group_id,
            &g.ring,
            &owner.name,
            &owner.dev.key,
            &room,
            at,
            true,
        );
        member.dev.deliver(from_owner).await;
    }
    let ask = ticket();
    let g = &mesh.g;
    let from_member = offer_at(
        &g.group_id,
        &g.ring,
        &member.name,
        &member.dev.key,
        &ask,
        now,
        true,
    );
    owner.dev.deliver(from_member).await;
    // The leg setup the owner's handler spawns for it, awaited here.
    establish_group_leg(
        owner.dev.inner.clone(),
        owner.dev.client.clone(),
        g.ring.call_instance.clone(),
        member.dev.key.clone(),
        member.name.clone(),
        Some(ask),
    )
    .await;
    assert_eq!(rooms(), before, "a room was joined");
    assert_eq!(mesh.arrived(), arrived, "something was posted");
    assert_eq!(mesh.running().await, 0, "a recovery began");
    assert_eq!(mesh.engines.lock().unwrap().legs, legs);
    assert_eq!(mesh.engines.lock().unwrap().connects.get(&(0, 2)), Some(&1));
}

/// The member took the owner's room and waited in it alone, and its leg there ended before
/// the owner got there (here: the owner's engine is slow to take its leg): the member has
/// used that room's key once and will not use it again, while the owner now sits in it.
/// Reposting that room would never bring the pair back. The member asks; the owner, whose
/// room went out long enough ago for the member to have had it, offers a fresh one.
#[tokio::test]
async fn a_member_that_used_the_room_alone_gets_a_fresh_one() {
    let mesh = mesh(Cadence {
        again: Duration::from_millis(500),
        retry: [Duration::from_millis(200); 3],
        ..CADENCE
    })
    .await;
    mesh.slow(0);
    mesh.drop_pairs(|i, j| (i, j) == (0, 2)).await;
    let owner_key = mesh.nodes[0].dev.key.clone();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        let taken = {
            let e = mesh.engines.lock().unwrap();
            e.legs.contains_key(&(2, owner_key.clone())) && e.held.iter().any(|(k, _)| *k == 0)
        };
        if taken {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "no room was taken");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    mesh.leg_ends(2, 0).await;
    mesh.release(0);
    mesh.back(Duration::from_secs(15)).await;
    mesh.settled(&[(0, 2)]).await;
}

/// Both ends online, their voice never meeting in any room (the media path is broken): the
/// member asks its budget's worth, each ask giving the owner its budget again — and then
/// both stop, rather than waking each other for as long as the call lasts.
#[tokio::test]
async fn two_ends_whose_voice_never_meets_stop() {
    let mesh = mesh(Cadence {
        again: Duration::from_millis(200),
        retry: [Duration::from_millis(100); 3],
        ..CADENCE
    })
    .await;
    mesh.engines.lock().unwrap().deaf.insert((0, 2));
    mesh.drop_pairs(|i, j| (i, j) == (0, 2)).await;
    let (owner, member) = (&mesh.nodes[0], &mesh.nodes[2]);
    let state = || async {
        let (s0, s2) = (owner.dev.inner.lock().await, member.dev.inner.lock().await);
        let (c0, c2) = (
            s0.group_call.as_ref().unwrap(),
            s2.group_call.as_ref().unwrap(),
        );
        (
            c0.reoffer_attempts.get(&member.name).copied(),
            c2.reoffer_attempts.get(&owner.name).copied(),
            c0.recovering.len(),
            c2.recovering.len(),
            mesh.sent(),
        )
    };
    // Quiet: no recovery running and nothing sent for many rounds' time.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    let mut quiet_since = (state().await, tokio::time::Instant::now());
    loop {
        let now = state().await;
        if now != quiet_since.0 || now.2 + now.3 > 0 {
            quiet_since = (now, tokio::time::Instant::now());
        } else if quiet_since.1.elapsed() >= Duration::from_secs(2) {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "they never stopped: (owner's, member's budget spent, recoveries, sent) {now:?}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let e = mesh.engines.lock().unwrap();
    let max = MAX_LEG_REOFFERS as usize;
    assert_eq!(e.sent.get(&(2, 0)).copied(), Some(max), "the member's asks");
    assert!(e.sent[&(0, 2)] <= max * (max + 1), "the owner's rooms");
}

/// The owner's network comes back while it waits out a long retry: the next round goes at
/// once, not at the end of the wait (the members never ask, which would also wake it).
#[tokio::test]
async fn a_round_goes_as_soon_as_the_network_is_back() {
    let mesh = mesh(Cadence {
        retry: [Duration::from_secs(600); 3],
        ..CADENCE
    })
    .await;
    mesh.never_asks(1).await;
    mesh.never_asks(2).await;
    mesh.offline(0).await;
    // Its first rounds (after the grace) did not get out: it is waiting out its retry.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let waiting = {
            let s = mesh.nodes[0].dev.inner.lock().await;
            let call = s.group_call.as_ref().unwrap();
            mesh.nodes[1..].iter().all(|n| {
                call.recovering
                    .get(&n.dev.key)
                    .is_some_and(|r| r.is_offline())
            })
        };
        if waiting {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "no round was tried");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    mesh.online(0).await;
    eng().nudge_network();
    mesh.back(Duration::from_secs(15)).await;
}

/// What bounds it: a member that never answers is offered [`MAX_LEG_REOFFERS`] rooms that
/// reached the relay by each owner, and no more; its own asks, which cannot get out, are
/// not counted against it.
#[tokio::test]
async fn offers_that_reach_the_relay_run_out() {
    let mesh = mesh(Cadence {
        again: Duration::from_millis(300),
        retry: [Duration::from_millis(100); 3],
        ..CADENCE
    })
    .await;
    // Carol's network is gone for the whole test.
    mesh.offline(2).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        let stopped = {
            let mut stopped = true;
            for owner in &mesh.nodes[..2] {
                let s = owner.dev.inner.lock().await;
                let call = s.group_call.as_ref().unwrap();
                stopped &= call.reoffer_attempts.get(&mesh.nodes[2].name)
                    == Some(&MAX_LEG_REOFFERS)
                    && !call.recovering.contains_key(&mesh.nodes[2].dev.key);
            }
            stopped
        };
        if stopped {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "it never stopped");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let e = mesh.engines.lock().unwrap();
    for owner in 0..2 {
        assert_eq!(
            e.sent.get(&(owner, 2)).copied(),
            Some(MAX_LEG_REOFFERS as usize),
            "rooms from {owner}"
        );
    }
    assert_eq!(e.sent.get(&(2, 0)), None, "Carol's asks cannot get out");
    // Still asking, offline, with nothing spent.
    drop(e);
    let s = mesh.nodes[2].dev.inner.lock().await;
    let call = s.group_call.as_ref().unwrap();
    assert_eq!(call.recovering.len(), 2);
    assert!(call.reoffer_attempts.values().all(|&n| n == 0));
}

/// The two members of the call who are not each other's contacts.
fn strangers(mesh: &Mesh) -> (usize, usize) {
    let mut them = (0..3).filter(|&k| mesh.nodes[k].name != "alice");
    (them.next().unwrap(), them.next().unwrap())
}

/// Found on the rig (maya's group "trio": theo and carol, not each other's contacts, never
/// linked a device; their pair never connected). Two such members' pair drops and comes
/// back here. The owner's rooms reach the member through the delivery loop's attribution
/// quarantine — an unseen key claiming a member's name — and its re-resolve from key
/// transparency, after which they used to be dropped as a spoof: no roster, nothing
/// pinned, the same rule again. And the owner names the member by the group that lists
/// them: by contacts alone the member was nameless, and no room could be sealed for them.
#[tokio::test]
async fn two_members_who_are_not_contacts_get_their_pair_back() {
    let mesh = mesh_with(
        Cadence {
            again: Duration::from_millis(500),
            retry: [Duration::from_millis(200); 3],
            ..CADENCE
        },
        true,
    )
    .await;
    let pair = strangers(&mesh);
    mesh.drop_pairs(|i, j| (i, j) == pair).await;
    mesh.back(Duration::from_secs(15)).await;
    mesh.settled(&[pair]).await;
}

/// A member who is not a contact leaves the call: the leave counts (they are not offered a
/// room after). By contacts alone they were nameless and the leave was ignored.
#[tokio::test]
async fn a_member_who_is_not_a_contact_can_leave() {
    let mesh = mesh_with(CADENCE, true).await;
    let (i, j) = strangers(&mesh);
    let (leaver, stayer) = (&mesh.nodes[i], &mesh.nodes[j]);
    let leave = terminal(
        &mesh.g,
        &leaver.dev.key,
        client_core::callstate::CallTerminalReason::DeclinedHere,
    );
    super::group_signal::handle_group_answer_signal(&stayer.dev.inner, &stayer.dev.client, leave)
        .await;
    let s = stayer.dev.inner.lock().await;
    assert!(
        s.group_call
            .as_ref()
            .unwrap()
            .departed
            .contains(&leaver.name),
        "the leave of a member who is not a contact was ignored"
    );
}

/// The owner's own joins keep failing while its posts get out — for far longer than three
/// rounds — and the member never asks. A round whose join failed offered a room nobody
/// could meet it in, and spends nothing: the same room keeps going out on the cadence and
/// being joined, and the pair is back as soon as a join goes through. (Counted, three such
/// rounds spent the owner's budget; with the member's asks spent as well, the pair stayed
/// apart until one of them left the call — internal/NOTES.md, "A dropped pair that never
/// came back".)
#[tokio::test]
async fn an_owner_whose_joins_keep_failing_does_not_spend_its_budget() {
    let mesh = mesh(Cadence {
        again: Duration::from_millis(200),
        retry: [Duration::from_millis(100); 3],
        ..CADENCE
    })
    .await;
    mesh.never_asks(2).await;
    let owner = &mesh.nodes[0];
    owner.dev.asked.refuse_joins();
    mesh.drop_pairs(|i, j| (i, j) == (0, 2)).await;
    let past_the_budget = MAX_LEG_REOFFERS as usize + 3;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        let rounds = mesh
            .engines
            .lock()
            .unwrap()
            .sent
            .get(&(0, 2))
            .copied()
            .unwrap_or(0);
        if rounds >= past_the_budget {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the owner went quiet after {rounds} rounds"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    {
        let s = owner.dev.inner.lock().await;
        let call = s.group_call.as_ref().unwrap();
        assert_eq!(
            call.reoffer_attempts
                .get(&mesh.nodes[2].name)
                .copied()
                .unwrap_or(0),
            0,
            "spent on rounds it was not in the room for"
        );
    }
    owner.dev.asked.admit_joins();
    mesh.back(Duration::from_secs(15)).await;
    mesh.settled(&[(0, 2)]).await;
}
