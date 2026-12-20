//! The pump behind the voice-only engine: with group sharing off the page hears exactly
//! what v0.1.69 told it; on, a dropped member is reconnecting and, if they do not come back
//! within the window, gone.

use std::time::Duration;

use client_core::callstate::{CallPhase, CALL_RING_TIMEOUT_SECS};
use client_core::groupcall::GroupCallEvent;
use client_core::groupshare::caps_for;
use serde_json::json;
use tokio::sync::mpsc;

use super::group_media_tests::{channel, page, rig, settle};
use super::group_pump::Pump;
use super::group_stage::GroupStage;
use super::group_test_mesh::{device, group, Device, BOB, CAROL, DAVE};
use crate::call::system::switches_tests::a_group_call;
use crate::*;

/// Past the pump's grace on a dropped leg (`group_pump::DROP_GRACE`).
pub(crate) async fn past_drop_grace() {
    tokio::time::sleep(super::group_pump::DROP_GRACE + Duration::from_millis(150)).await;
}

/// The pump's grace before a drop is announced (`DROP_GRACE`), short for these tests.
const DROP_GRACE_TEST: Duration = Duration::from_millis(80);

/// Bob in a call on the voice engine, its pump `on` (group sharing) or not, reading `events`.
pub(crate) async fn voice_call(
    on: bool,
    window: Duration,
) -> (Device, mpsc::UnboundedSender<GroupCallEvent>) {
    voice_call_with(on, window, DROP_GRACE_TEST).await
}

/// [`voice_call`] with the pump's grace on a dropped leg `drop_grace`.
pub(crate) async fn voice_call_with(
    on: bool,
    window: Duration,
    drop_grace: Duration,
) -> (Device, mpsc::UnboundedSender<GroupCallEvent>) {
    crate::engine::observed::take();
    let g = group(CALL_RING_TIMEOUT_SECS);
    let dev = device(&g, "bob", BOB);
    let mut call = a_group_call("ring", crate::call::switches::CallMedia::inert());
    call.call_instance = g.ring.call_instance.clone();
    call.ring_id = g.ring.ring_id.clone();
    call.group_id = g.group_id.clone();
    call.coordinator = g.ring.coordinator.clone();
    call.deadline = g.ring.deadline;
    call.my_key = BOB.into();
    // Carol's device advertised group sharing: with the feature on, the page hears it.
    call.peer_caps.learn(CAROL, &caps_for(true));
    let (events, rx) = mpsc::unbounded_channel();
    let pump = Pump {
        inner: dev.inner.clone(),
        client: dev.client.clone(),
        call_instance: call.call_instance.clone(),
        install: call.install,
        ring_id: call.ring_id.clone(),
        connected: call.connected.clone(),
        gains: call.gains.clone(),
        caps: call.peer_caps.clone(),
        stage: GroupStage::new(false),
        toggles: call.media.toggles.clone(),
        ui: channel().0,
        on,
        window,
        drop_grace,
    };
    {
        let mut s = dev.inner.lock().await;
        let retention = call_retention_secs(&s);
        let now = now_secs();
        let _ = s.calls().registry.receive_offer(
            &call.call_instance,
            &call.ring_id,
            g.ring.deadline.created_at,
            g.ring.deadline.ring_expires_at,
            now,
            retention,
        );
        let _ = s.calls().registry.transition(
            &call.call_instance,
            &call.ring_id,
            CallPhase::Winner,
            now,
        );
        s.group_call = Some(call);
    }
    tokio::spawn(pump.run(rx));
    (dev, events)
}

fn send(events: &mpsc::UnboundedSender<GroupCallEvent>, event: GroupCallEvent) {
    events.send(event).unwrap();
}

/// Off: `peer_connected` and `peer_left` carry exactly what v0.1.69's did — no `gshare`
/// though Carol's device said it, no `reason`, nothing new after a drop however long it
/// lasts — and the engine's end ends the call as it did.
#[tokio::test]
async fn with_the_flag_off_the_page_hears_exactly_v0_1_69() {
    let (dev, events) = voice_call(false, Duration::from_millis(30)).await;
    send(
        &events,
        GroupCallEvent::PeerConnected {
            peer_key: CAROL.into(),
        },
    );
    settle().await;
    send(
        &events,
        GroupCallEvent::PeerLeft {
            peer_key: CAROL.into(),
        },
    );
    // A leg that died before it was ever heard: nameless, as before.
    send(
        &events,
        GroupCallEvent::PeerLeft {
            peer_key: "never-heard".into(),
        },
    );
    settle().await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    send(&events, GroupCallEvent::Ended);
    settle().await;
    assert_eq!(
        page(),
        vec![
            json!({ "kind": "peer_connected", "username": "carol" }),
            json!({ "kind": "peer_left", "username": "carol" }),
            json!({ "kind": "peer_left", "username": "" }),
            json!({ "kind": "ended" }),
        ]
    );
    assert!(dev.inner.lock().await.group_call.is_none());
}

/// On (the voice engine still: no `video_ready`, so the page shows none of it as a share):
/// `gshare` on `peer_connected`; a drop is "dropped", and a member who is not back within
/// the window is "lost". One back in time is not; one who left is "left".
#[tokio::test]
async fn with_the_flag_on_a_drop_is_reconnecting_until_back_or_lost() {
    let (dev, events) = voice_call(true, Duration::from_millis(400)).await;
    for key in [CAROL, DAVE] {
        send(
            &events,
            GroupCallEvent::PeerConnected {
                peer_key: key.into(),
            },
        );
    }
    settle().await;
    assert_eq!(
        page(),
        vec![
            json!({ "kind": "peer_connected", "username": "carol", "gshare": true }),
            json!({ "kind": "peer_connected", "username": "dave" }),
        ]
    );
    for key in [CAROL, DAVE] {
        send(
            &events,
            GroupCallEvent::PeerLeft {
                peer_key: key.into(),
            },
        );
    }
    settle().await;
    assert_eq!(
        page(),
        Vec::<serde_json::Value>::new(),
        "said before its grace"
    );
    tokio::time::sleep(DROP_GRACE_TEST * 2).await;
    assert_eq!(
        page(),
        vec![
            json!({ "kind": "peer_left", "username": "carol", "reason": "dropped" }),
            json!({ "kind": "peer_left", "username": "dave", "reason": "dropped" }),
        ]
    );
    // Dave is back in time; Carol is not.
    send(
        &events,
        GroupCallEvent::PeerConnected {
            peer_key: DAVE.into(),
        },
    );
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!(
        page(),
        vec![
            json!({ "kind": "peer_connected", "username": "dave" }),
            json!({ "kind": "peer_left", "username": "carol", "reason": "lost" }),
        ]
    );
    // Dave hangs up: his terminal is in before his leg ends.
    dev.inner
        .lock()
        .await
        .group_call
        .as_mut()
        .unwrap()
        .departed
        .insert("dave".into());
    send(
        &events,
        GroupCallEvent::PeerLeft {
            peer_key: DAVE.into(),
        },
    );
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        page(),
        vec![json!({ "kind": "peer_left", "username": "dave", "reason": "left" })],
        "a leaver is not reconnecting"
    );
}

/// The engine stops by itself (its audio failed, it returned an error): our side of the
/// call is over, but nobody was told we left — the others go on, and bring our pairs back
/// for a while. The group's call button offers the call to join ("Join call"), as after a
/// hang-up that was not the coordinator's.
#[tokio::test]
async fn an_engine_that_stops_leaves_the_call_joinable() {
    let (dev, events) = voice_call(false, Duration::from_millis(30)).await;
    let (group_id, call_instance) = {
        let s = dev.inner.lock().await;
        let gc = s.group_call.as_ref().unwrap();
        (gc.group_id.clone(), gc.call_instance.clone())
    };
    send(
        &events,
        GroupCallEvent::PeerConnected {
            peer_key: CAROL.into(),
        },
    );
    settle().await;
    page();
    send(&events, GroupCallEvent::Ended);
    settle().await;
    let s = dev.inner.lock().await;
    assert!(s.group_call.is_none());
    let seen = super::group_seen::running(&s, &group_id).expect("not offered to join");
    assert_eq!(seen.call_instance, call_instance);
    assert_eq!(seen.present.get(CAROL).map(String::as_str), Some("carol"));
    drop(s);
    assert_eq!(
        page(),
        vec![
            json!({ "kind": "ended" }),
            json!({ "kind": "running", "group_id": group_id, "running": true }),
        ]
    );
}

/// The starter hangs up: their leg goes a moment before their terminal, which ends the
/// call. The page hears the end — not, first, that they dropped and are reconnecting.
#[tokio::test]
async fn the_starter_s_hang_up_is_the_end_not_a_drop() {
    let rig = rig().await;
    let alice = rig.g.alice_key.clone();
    rig.connected(CAROL).await;
    rig.connected(&alice).await;
    rig.track(&alice, true).await;
    page();
    rig.event(client_core::groupshare::api::GroupMediaEvent::PeerLeft {
        peer_key: alice.clone(),
    })
    .await;
    let end = rig.terminal(
        &alice,
        client_core::callstate::CallTerminalReason::CallerCancelled,
    );
    super::group_signal::handle_group_answer_signal(&rig.dev.inner, &rig.dev.client, end).await;
    past_drop_grace().await;
    let events = page();
    assert!(
        events.contains(&json!({ "kind": "ended" })),
        "the call did not end: {events:?}"
    );
    assert!(
        !events.iter().any(|e| e["reason"] == "dropped"),
        "the end shown as a drop first: {events:?}"
    );
}
