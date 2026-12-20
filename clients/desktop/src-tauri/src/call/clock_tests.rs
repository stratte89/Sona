//! The call-history chip's duration, through the paths that end a call: what it counts
//! (`call::clock`), and that one call's clock never reaches another call.

use std::time::Duration;

use client_core::callstate::CallTerminalReason;
use client_core::groupshare::api::GroupMediaEvent;

use super::clock::{back, Stamp};
use super::group_media_tests::{rig, Rig};
use super::group_test_mesh::{real_pair, CAROL, DAVE};
use crate::call::system::tests::a_call;
use crate::*;

fn chips(s: &Session, key: &str) -> Vec<String> {
    s.history
        .messages(key)
        .iter()
        .filter(|m| m.system && m.body.starts_with("📞"))
        .map(|m| m.body.clone())
        .collect()
}

fn last_chip(s: &Session, key: &str) -> String {
    chips(s, key).pop().unwrap_or_default()
}

/// A clock heard `heard` seconds of awake time ago that the wall clock puts `wall` seconds
/// ago — what a machine that slept `wall - heard` seconds since leaves behind.
fn heard_ago(heard: u64, wall: u64) -> CallClock {
    let clock = CallClock::new();
    clock.shift(|s| {
        let first = back(Stamp::now(), heard, wall);
        s.began = back(first, 5, 5);
        s.first = Some(first);
    });
    clock
}

/// `secs` as the chip says it, allowing the second the test itself may take.
fn reads(chip: &str, kind: &str, secs: u64) -> bool {
    [secs, secs + 1]
        .iter()
        .any(|s| chip == format!("📞 {kind} · {}", super::clock::length_text(*s)))
}

/// The report: a call that had been up a minute when the laptop slept, its end read when it
/// woke eleven and a half hours later. That chip said "Call · 687:15".
#[tokio::test]
async fn an_end_read_after_a_sleep_is_not_the_sleep() {
    let mut s = Session::default();
    let mut call = a_call("ring", "room");
    call.peer_key = "p".into();
    call.connected
        .store(true, std::sync::atomic::Ordering::Relaxed);
    call.clock = heard_ago(60, 41_235);
    let id = call.call_instance_id.clone();
    s.call = Some(call);
    end_local_call_state(&mut s, &id, CallTerminalReason::CallerCancelled);
    let chip = last_chip(&s, "p");
    assert!(reads(&chip, "Call", 60), "{chip:?}");
}

/// A call heard for 5 s whose leg then dropped: the two minutes spent "reconnecting…" before
/// the window closed are not call time.
#[tokio::test]
async fn a_resume_that_never_came_stops_at_the_drop() {
    let mut s = Session::default();
    let mut call = a_call("ring", "room");
    call.peer_key = "p".into();
    call.clock = heard_ago(125, 125);
    call.clock
        .shift(|s| s.lost = Some(back(Stamp::now(), 120, 120)));
    s.reconnect = Some(PendingReconnect::of(&call));
    assert!(give_up_reconnect(&mut s, "room", 0));
    let chip = last_chip(&s, "p");
    assert!(reads(&chip, "Call", 5), "{chip:?}");
}

/// The peer's ending read while waiting for the resume: the same, and a callee that dropped
/// before its first frame opened did answer — "Call", not "Unanswered call".
#[tokio::test]
async fn an_end_while_reconnecting_stops_at_the_drop() {
    for caller in [true, false] {
        let mut s = Session::default();
        let mut call = a_call("ring", "room");
        call.peer_key = "p".into();
        call.caller = caller;
        call.clock = heard_ago(130, 130);
        call.clock
            .shift(|s| s.lost = Some(back(Stamp::now(), 100, 100)));
        let id = call.call_instance_id.clone();
        s.reconnect = Some(PendingReconnect::of(&call));
        end_local_call_state(&mut s, &id, CallTerminalReason::TransportError);
        let chip = last_chip(&s, "p");
        assert!(reads(&chip, "Call", 30), "caller {caller}: {chip:?}");

        let mut call = a_call("ring", "room");
        call.peer_key = "p".into();
        call.caller = caller;
        let id = call.call_instance_id.clone();
        s.reconnect = Some(PendingReconnect::of(&call));
        end_local_call_state(&mut s, &id, CallTerminalReason::TransportError);
        let want = if caller {
            "📞 Unanswered call"
        } else {
            "📞 Call"
        };
        assert_eq!(last_chip(&s, "p"), want, "caller {caller}");
    }
}

/// Hanging up while "reconnecting…": up to the drop, the peer told as before.
#[tokio::test]
async fn a_hang_up_while_reconnecting_stops_at_the_drop() {
    let pair = real_pair();
    let (at, peer) = (&pair.owner, &pair.peer);
    let mut call = a_call("ring", "room");
    call.peer_username = pair.peer_name.into();
    call.peer_key = peer.key.clone();
    call.peer_device_key = peer.key.clone();
    call.peer_reply_to_mailbox = at
        .client
        .device_mailbox(pair.peer_name, client_core::PRIMARY_DEVICE_ID)
        .unwrap();
    call.clock = heard_ago(130, 130);
    call.clock
        .shift(|s| s.lost = Some(back(Stamp::now(), 90, 90)));
    at.inner.lock().await.reconnect = Some(PendingReconnect::of(&call));
    call_hangup_inner(&at.inner).await.unwrap();
    let s = at.inner.lock().await;
    assert!(s.reconnect.is_none());
    let chip = last_chip(&s, &peer.key);
    assert!(reads(&chip, "Call", 40), "{chip:?}");
}

/// A gap the call came back from counts: the resumed session runs on the dropped call's
/// clock — which is the only clock a resume can get, and which a new call never gets.
#[tokio::test]
async fn a_resumed_call_runs_on_its_own_clock_and_a_new_call_on_a_new_one() {
    let mut s = Session::default();
    let mut call = a_call("ring", "old-room");
    call.peer_key = "p".into();
    call.clock = heard_ago(300, 300);
    call.clock
        .shift(|s| s.lost = Some(back(Stamp::now(), 60, 60)));
    let rc = PendingReconnect::of(&call);
    drop(call);
    let toggles = begin_resume(&mut s, rc, "new-room");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    let resume = Setup::Resume(toggles, deadline);

    // A fresh call — placed or answered — while the old one's state is still about: never
    // the old clock.
    for setup in [
        Setup::Start {
            ring_expires_at: now_secs() + 60,
        },
        Setup::Answer { peer_resumes: true },
    ] {
        assert!(!clock_for(&s, &setup, "new-room").ever_heard());
    }
    // A resume into some other room: not this call's clock either.
    assert!(!clock_for(&s, &resume, "other-room").ever_heard());

    // The resume into its own room: the call's clock, gap and all once it is heard again.
    let clock = clock_for(&s, &resume, "new-room");
    assert!(clock.ever_heard());
    clock.heard();
    match clock.settle() {
        Some(super::clock::Connected::For(secs)) => assert!((300..=301).contains(&secs), "{secs}"),
        other => panic!("{other:?}"),
    }
    // It was the call's: the state waiting for the resume says the chip is written.
    assert_eq!(s.resuming.as_ref().unwrap().rc.clock.settle(), None);
}

/// One call, one chip: an ending that comes after another finds it written.
#[tokio::test]
async fn a_call_has_one_chip() {
    let mut s = Session::default();
    let mut call = a_call("ring", "room");
    call.peer_key = "p".into();
    call.clock = heard_ago(42, 42);
    let clock = call.clock.clone();
    let (caller, key) = (call.caller, call.peer_key.clone());
    let id = call.call_instance_id.clone();
    s.call = Some(call);
    end_local_call_state(&mut s, &id, CallTerminalReason::CallerCancelled);
    log_call_end(&mut s, &key, caller, &clock);
    assert_eq!(chips(&s, "p").len(), 1, "{:?}", chips(&s, "p"));
}

async fn group_clock(rig: &Rig) -> CallClock {
    rig.call(|gc| gc.clock.clone()).await.expect("in the call")
}

/// A group call is connected while anyone is heard: a member coming back counts the gap,
/// and after the last one has gone, time alone in the call does not count.
#[tokio::test]
async fn a_group_call_counts_while_someone_is_heard() {
    let rig = rig().await;
    rig.connected(CAROL).await;
    rig.connected(DAVE).await;
    let clock = group_clock(&rig).await;
    clock.shift(|s| {
        let first = back(Stamp::now(), 600, 600);
        s.began = back(first, 5, 5);
        s.first = Some(first);
    });
    rig.event(GroupMediaEvent::PeerLeft {
        peer_key: CAROL.into(),
    })
    .await;
    clock.shift(|s| assert!(s.lost.is_none(), "Dave is still heard"));
    rig.event(GroupMediaEvent::PeerLeft {
        peer_key: DAVE.into(),
    })
    .await;
    clock.shift(|s| assert!(s.lost.is_some(), "nobody is heard"));
    // Carol is brought back: the gap was part of the call.
    rig.connected(CAROL).await;
    clock.shift(|s| assert!(s.lost.is_none(), "Carol is heard again"));
    rig.event(GroupMediaEvent::PeerLeft {
        peer_key: CAROL.into(),
    })
    .await;
    // Nobody since five minutes ago; we hang up now.
    clock.shift(|s| s.lost = Some(back(Stamp::now(), 300, 300)));
    group_call_hangup_inner(&rig.dev.inner).await.unwrap();
    let s = rig.dev.inner.lock().await;
    let chip = s
        .history
        .group(&rig.g.group_id)
        .expect("the group")
        .messages
        .iter()
        .rev()
        .find(|m| m.body.starts_with("📞"))
        .map(|m| m.body.clone())
        .unwrap_or_default();
    assert!(reads(&chip, "Group call", 300), "{chip:?}");
}
