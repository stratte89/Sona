use super::tests::a_call;
use super::*;
use std::sync::atomic::Ordering::Relaxed;

/// A muted user whose call drops off the network comes back muted.
///
/// Every media session used to be built with new switches, all off, and the page does not
/// send its buttons again after "reconnecting…": the resumed session sent the live
/// microphone of a user whose screen still said muted. Walked through the seams both resume
/// paths use — the in-call button, the media pump's `PendingReconnect::of`, a cellular call
/// taking and giving back the audio while it reconnects, `begin_resume` (whose toggles are
/// what `spawn_call` runs the session with) and `finish_resume` (what it installs). A
/// resume path that handed `spawn_call` no toggles would not get a silent unmute either: a
/// new call's switches are refused installation while a resume holds the slot.
#[tokio::test]
async fn a_muted_call_is_resumed_muted() {
    let inner: Arc<Mutex<Session>> = Arc::default();
    let ring = client_core::callstate::random_call_id();
    inner.lock().await.call = Some(a_call(&ring, "old-room"));
    {
        let s = inner.lock().await;
        let media = live_media(&s).expect("a call");
        media.mute.set_user(true); // `call_set_muted`
        media.toggles.screen_on.store(true, Relaxed); // `call_set_screen`
    }
    // The media leg drops.
    {
        let mut s = inner.lock().await;
        let call = s.call.take().expect("a call");
        s.reconnect = Some(PendingReconnect::of(&call));
    }
    // A cellular call takes the audio and gives it back while this one reconnects.
    set_muted(&inner, &ring, true).await;
    set_muted(&inner, &ring, false).await;
    // A button pressed during "reconnecting…" lands too.
    {
        let s = inner.lock().await;
        let media = live_media(&s).expect("still the call's");
        media.toggles.camera_on.store(true, Relaxed);
    }
    // The resume: the toggles the new session is started with, before it runs.
    let session = {
        let mut s = inner.lock().await;
        let rc = s.reconnect.take().expect("reconnecting");
        begin_resume(&mut s, rc, "new-room")
    };
    assert!(
        session.muted.load(Relaxed),
        "resumed with a live microphone"
    );
    assert!(session.screen_on.load(Relaxed), "the share was dropped");
    assert!(session.camera_on.load(Relaxed));
    let installed = finish_resume(&mut *inner.lock().await, "new-room")
        .map(|r| r.rc.media.with_toggles(session))
        .unwrap();
    assert!(installed.mute.user());
}

/// A cellular call taking the audio while the resume joins holds the session that comes up
/// (it used to be lost: a live microphone during the cellular call), and giving it back
/// releases it (it used to be lost the other way: stuck muted).
#[tokio::test]
async fn a_hold_while_the_resume_joins_reaches_the_resumed_session() {
    let inner: Arc<Mutex<Session>> = Arc::default();
    let ring = client_core::callstate::random_call_id();
    let session = {
        let mut s = inner.lock().await;
        let call = a_call(&ring, "old-room");
        let rc = PendingReconnect::of(&call);
        drop(call);
        begin_resume(&mut s, rc, "new-room")
    };
    set_muted(&inner, &ring, true).await;
    assert!(session.muted.load(Relaxed), "held, and the microphone live");
    set_muted(&inner, &ring, false).await;
    assert!(!session.muted.load(Relaxed), "stuck muted after the hold");
}

/// A cellular call ending gives the audio back; it does not unmute a user who muted
/// themselves — in a 1:1 call or a group call, both through Telecom's own event.
#[tokio::test]
async fn the_end_of_a_hold_does_not_unmute_the_user() {
    let inner: Arc<Mutex<Session>> = Arc::default();
    let ring = client_core::callstate::random_call_id();
    let call = a_call(&ring, "room");
    call.media.mute.set_user(true);
    let engine = call.media.toggles.muted.clone();
    inner.lock().await.call = Some(call);
    set_muted(&inner, &ring, true).await;
    set_muted(&inner, &ring, false).await;
    assert!(engine.load(Relaxed), "unmuted by the hold ending");
    // Not muted by the user: the hold alone silences, and its end restores.
    inner
        .lock()
        .await
        .call
        .as_ref()
        .unwrap()
        .media
        .mute
        .set_user(false);
    set_muted(&inner, &ring, true).await;
    assert!(engine.load(Relaxed));
    set_muted(&inner, &ring, false).await;
    assert!(!engine.load(Relaxed));
    // A group call, the same way: the flag its engine reads.
    inner.lock().await.call = None;
    let group_ring = client_core::callstate::random_call_id();
    let media = crate::call::switches::CallMedia::inert();
    let engine = media.toggles.muted.clone();
    inner.lock().await.group_call = Some(a_group_call(&group_ring, media));
    set_muted(&inner, &group_ring, true).await;
    assert!(
        engine.load(Relaxed),
        "a hold did not silence the group call"
    );
    set_muted(&inner, &group_ring, false).await;
    assert!(!engine.load(Relaxed));
    // `group_call_set_muted`'s own step, then a hold that comes and goes.
    inner
        .lock()
        .await
        .group_call
        .as_ref()
        .unwrap()
        .media
        .mute
        .set_user(true);
    set_muted(&inner, &group_ring, true).await;
    set_muted(&inner, &group_ring, false).await;
    assert!(
        engine.load(Relaxed),
        "the group call was unmuted by the hold ending"
    );
}

/// **R1.** Ending the call from the system's own UI — a headset button, a watch, the car —
/// while it reconnects ends it. It used to be ignored: the ring forgotten by the platform,
/// and the resume landing seconds later sending the camera and microphone again with
/// nothing on the device tracking the call.
#[tokio::test]
async fn a_telecom_hang_up_while_reconnecting_ends_the_call() {
    for joining in [false, true] {
        let inner: Arc<Mutex<Session>> = Arc::default();
        let ring = client_core::callstate::random_call_id();
        eng().start_system_call(&ring, "bob", false, false);
        let call = a_call(&ring, "old-room");
        call.media.toggles.camera_on.store(true, Relaxed);
        let switches = call.media.toggles.clone();
        {
            let mut s = inner.lock().await;
            let rc = PendingReconnect::of(&call);
            if joining {
                let _ = begin_resume(&mut s, rc, "new-room");
            } else {
                s.reconnect = Some(rc);
            }
        }
        drop(call);
        disconnected(&inner, &ring).await;
        let s = inner.lock().await;
        assert!(
            s.reconnect.is_none() && s.resuming.is_none(),
            "joining: {joining}"
        );
        assert!(!eng().system_calls().contains(&ring), "joining: {joining}");
        // The call's capture went with it.
        assert!(!switches.camera_on.load(Relaxed) && switches.muted.load(Relaxed));
    }
}

/// **R3.** Hanging up while the resume joins its new room wins: the call ends now (system
/// call, switches, capture), and the session coming up finds it gone and is never
/// installed. It used to do nothing at all — neither state existed to end — and the
/// resumed session came up and sent.
#[tokio::test]
async fn a_hang_up_while_the_resume_joins_wins() {
    let inner: Arc<Mutex<Session>> = Arc::default();
    let ring = client_core::callstate::random_call_id();
    eng().start_system_call(&ring, "bob", false, false);
    let session = {
        let mut s = inner.lock().await;
        s.client = Some(Arc::new(Client::new(
            "http://127.0.0.1:1",
            "ws://127.0.0.1:1",
            "",
        )));
        let call = a_call(&ring, "old-room");
        call.media.toggles.screen_on.store(true, Relaxed);
        let rc = PendingReconnect::of(&call);
        drop(call);
        begin_resume(&mut s, rc, "new-room")
    };
    let _ = call_hangup_inner(&inner).await; // the in-call button
    assert!(inner.lock().await.resuming.is_none());
    assert!(!eng().system_calls().contains(&ring));
    assert!(!session.screen_on.load(Relaxed) && session.muted.load(Relaxed));
    assert!(finish_resume(&mut *inner.lock().await, "new-room").is_none());
}

/// **R3/I3.** No other call can start, or ring, while a dropped call joins its resume: the
/// account is busy throughout, so the resumed session can never come up over another call
/// (or another call's guard be the one its end stops).
#[tokio::test]
async fn no_call_starts_while_a_resume_joins() {
    let inner: Arc<Mutex<Session>> = Arc::default();
    {
        let mut s = inner.lock().await;
        let call = a_call("ring", "old-room");
        let rc = PendingReconnect::of(&call);
        drop(call);
        let _ = begin_resume(&mut s, rc, "new-room");
        assert!(
            !call_slot_free(&s),
            "an incoming ring would not be busy-declined"
        );
    }
    assert!(
        CallSlot::reserve(&inner).await.is_err(),
        "a new call started"
    );
    // The window runs out with the join unfinished: the call ends, and the slot is free.
    assert!(give_up_reconnect(&mut *inner.lock().await, "old-room", 0));
    assert!(finish_resume(&mut *inner.lock().await, "new-room").is_none());
    assert!(CallSlot::reserve(&inner).await.is_ok());
}

/// A group call, as Telecom's events see it, with these switches.
pub(crate) fn a_group_call(
    ring_handle: &str,
    media: crate::call::switches::CallMedia,
) -> GroupCallCtl {
    GroupCallCtl {
        call_instance: client_core::callstate::random_call_id(),
        install: crate::call::group_media::next_install(),
        ring_id: client_core::callstate::random_call_id(),
        ring_handle: ring_handle.to_string(),
        group_id: "g".into(),
        group_name: "G".into(),
        coordinator: GroupCoordinator {
            username: "bob".into(),
            identity_key: "bob-key".into(),
            device_id: "bob-device".into(),
            reply_to_mailbox: "b".repeat(64),
        },
        deadline: GroupRingDeadline {
            created_at: 0,
            ring_expires_at: 0,
            expires_at: 0,
        },
        my_key: "me".into(),
        media,
        stage: Default::default(),
        gains: Default::default(),
        legs_added: Default::default(),
        my_tickets: Default::default(),
        used_call_ids: Default::default(),
        departed: Default::default(),
        reoffer_attempts: Default::default(),
        held_reoffers: Default::default(),
        recovering: Default::default(),
        leg_rooms: Default::default(),
        // Nothing comes back by itself in a test that does not ask for it.
        recover_cadence: crate::call::group_recover::Cadence::STILL,
        answer_arbiters: Default::default(),
        peer_caps: Default::default(),
        caps_seen: Default::default(),
        caps_owed: Default::default(),
        connected: Default::default(),
        clock: Default::default(),
        leg_tx: tokio::sync::mpsc::unbounded_channel().0,
        stop: tokio::sync::watch::channel(false).0,
        rejoin: None,
        takeover: Default::default(),
    }
}

/// A group call being joined — its claim won, the call not installed yet (`group_join`) —
/// is the call Telecom's events act on, as an answered 1:1 call joining its room is. A
/// cellular call's hold silences it from its first frame, and the hold ending does not
/// unmute a user who muted meanwhile; the system's End ends it there and then. Both used to
/// find no group state at all in that window: the hold was lost (a live microphone during
/// the cellular call) and the End ignored (the call came up anyway).
#[tokio::test]
async fn telecom_reaches_a_group_call_being_joined() {
    let inner: Arc<Mutex<Session>> = Arc::default();
    let ring = client_core::callstate::random_call_id();
    eng().start_system_call(&ring, "G", false, true);
    let mute =
        crate::call::switches::Mute::new(Arc::new(std::sync::atomic::AtomicBool::new(false)));
    let engine = mute.engine_flag();
    inner.lock().await.group_claiming = Some(a_won_group_claim(&ring, mute));
    set_muted(&inner, &ring, true).await;
    assert!(
        engine.load(Relaxed),
        "a hold did not reach the call being joined"
    );
    set_muted(&inner, &ring, false).await;
    assert!(!engine.load(Relaxed));
    // `group_call_set_muted`'s own step while it joins, then a hold that comes and goes.
    inner
        .lock()
        .await
        .group_claiming
        .as_ref()
        .and_then(|claim| claim.won.as_ref())
        .unwrap()
        .set_user(true);
    set_muted(&inner, &ring, true).await;
    set_muted(&inner, &ring, false).await;
    assert!(engine.load(Relaxed), "unmuted by the hold ending");
    disconnected(&inner, &ring).await;
    assert!(inner.lock().await.group_claiming.is_none(), "End ignored");
    assert!(!eng().system_calls().contains(&ring));
    assert!(call_slot_free(&*inner.lock().await));
}

/// The system's End while this device is still starting a group call (offers out, the
/// call not installed): it ends the start there — the system call down, the start gone, so
/// the call is never installed after it. It used to find no group call, and be ignored.
#[tokio::test]
async fn telecom_ends_a_group_call_being_started() {
    let inner: Arc<Mutex<Session>> = Arc::default();
    let ring = client_core::callstate::random_call_id();
    eng().start_system_call(&ring, "G", false, false);
    crate::call::group_start::begin_start(
        &mut *inner.lock().await,
        "g",
        &client_core::callstate::random_call_id(),
        &client_core::callstate::random_call_id(),
        &ring,
        &GroupCoordinator {
            username: "me".into(),
            identity_key: "me-key".into(),
            device_id: "0".into(),
            reply_to_mailbox: "a".repeat(64),
        },
    );
    disconnected(&inner, &ring).await;
    assert!(inner.lock().await.group_starting.is_none(), "End ignored");
    assert!(!eng().system_calls().contains(&ring));
}

/// A cellular call's hold taken while this device is still starting a group call (on
/// Android: while the microphone prompt is up) is in force when the call comes up, and its
/// end does not unmute a user who muted meanwhile — exactly as for a call being joined. It
/// used to be lost: the start had no mute to hold, and the call came up with a fresh one,
/// the microphone live during the cellular call.
#[tokio::test]
async fn a_hold_while_a_group_call_is_started_reaches_the_call() {
    use crate::call::group_join::{starting_mute, GroupSetup};
    let inner: Arc<Mutex<Session>> = Arc::default();
    let ring = client_core::callstate::random_call_id();
    let call_instance = client_core::callstate::random_call_id();
    crate::call::group_start::begin_start(
        &mut *inner.lock().await,
        "g",
        &call_instance,
        &client_core::callstate::random_call_id(),
        &ring,
        &GroupCoordinator {
            username: "me".into(),
            identity_key: "me-key".into(),
            device_id: "0".into(),
            reply_to_mailbox: "a".repeat(64),
        },
    );
    set_muted(&inner, &ring, true).await;
    let engine = starting_mute(&*inner.lock().await, &call_instance, &GroupSetup::Start)
        .unwrap()
        .engine_flag();
    assert!(engine.load(Relaxed), "the hold was lost: a live microphone");
    set_muted(&inner, &ring, false).await;
    assert!(!engine.load(Relaxed), "stuck muted after the hold");
}

/// A group claim that won, as the winner branch leaves it while the call is joined.
fn a_won_group_claim(ring_handle: &str, mute: crate::call::switches::Mute) -> PendingGroupClaim {
    PendingGroupClaim {
        offer: PendingGroupOffer {
            call_instance: client_core::callstate::random_call_id(),
            ring_id: client_core::callstate::random_call_id(),
            ring_handle: ring_handle.to_string(),
            group_id: "g".into(),
            group_name: "G".into(),
            rang_by_username: "bob".into(),
            coordinator: GroupCoordinator {
                username: "bob".into(),
                identity_key: "bob-key".into(),
                device_id: "0".into(),
                reply_to_mailbox: "b".repeat(64),
            },
            deadline: GroupRingDeadline {
                created_at: 0,
                ring_expires_at: 0,
                expires_at: 0,
            },
            offers: Default::default(),
            peer_caps: Default::default(),
        },
        claim_nonce: client_core::callstate::random_call_id(),
        answering_device_id: "0".into(),
        won: Some(mute),
        offers_out: false,
    }
}

thread_local! {
    static GROUP_STOPPED: std::cell::RefCell<Vec<crate::call::switches::Capturing>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

fn record_group_stop(was: crate::call::switches::Capturing) {
    GROUP_STOPPED.with(|s| s.borrow_mut().push(was));
}

fn group_stopped() -> Vec<crate::call::switches::Capturing> {
    GROUP_STOPPED.with(|s| s.borrow_mut().drain(..).collect())
}

/// A group call's capture ends with the call, however the call ends — the 1:1 round's
/// guarantee ("Android projection outliving calls"), carried over now that a group call
/// holds the same switches. On Android what is stopped is the MediaProjection, its virtual
/// display and its "sharing your screen" service, and the playback capture.
///
/// The paths: the in-call button, the system's End (a headset, a watch, the car), and the
/// rest — the vault locking, the account wiped, the coordinator ending the call, the engine
/// ending, nobody answering — every one of which takes the call out of the session and
/// drops it, which is the third case.
#[tokio::test]
async fn a_group_call_s_capture_ends_with_the_call_however_it_ends() {
    use crate::call::switches::{CallMedia, Capturing};
    for how in [
        "the hang-up button",
        "the system's End",
        "taken and dropped",
    ] {
        let inner: Arc<Mutex<Session>> = Arc::default();
        let ring = client_core::callstate::random_call_id();
        eng().start_system_call(&ring, "G", false, false);
        let media = CallMedia::stopping_with(record_group_stop);
        crate::call::capture::switch_screen(&media, true); // `call_set_screen`
        media.toggles.screen_audio_on.store(true, Relaxed);
        let switches = media.toggles.clone();
        inner.lock().await.group_call = Some(a_group_call(&ring, media));
        set_muted(&inner, &ring, true).await; // a hold on the way changes nothing here
        assert!(
            group_stopped().is_empty(),
            "{how}: stopped while the call was up"
        );
        match how {
            "the hang-up button" => {
                let _ = group_call_hangup_inner(&inner).await;
            }
            "the system's End" => disconnected(&inner, &ring).await,
            _ => drop(inner.lock().await.group_call.take()),
        }
        assert!(inner.lock().await.group_call.is_none(), "{how}");
        assert_eq!(
            group_stopped(),
            vec![Capturing {
                camera: false,
                screen: true,
                screen_audio: true
            }],
            "{how}: stopped once, everything that was on"
        );
        assert!(
            !switches.screen_on.load(Relaxed) && !switches.screen_audio_on.load(Relaxed),
            "{how}"
        );
        assert!(
            switches.muted.load(Relaxed),
            "{how}: whatever winds down sends silence"
        );
        if how != "taken and dropped" {
            assert!(!eng().system_calls().contains(&ring), "{how}");
        }
    }
}

thread_local! {
    /// The ring handle of the call under test, and, per stop, whether the platform still
    /// held that call when the capture was stopped.
    static RING_UNDER_TEST: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
    static STOPPED_WHILE_HELD: std::cell::RefCell<Vec<bool>> = const { std::cell::RefCell::new(Vec::new()) };
}

fn record_stop_order(was: crate::call::switches::Capturing) {
    if was.screen || was.screen_audio || was.camera {
        let held = RING_UNDER_TEST.with(|r| eng().system_calls().contains(&*r.borrow()));
        STOPPED_WHILE_HELD.with(|s| s.borrow_mut().push(held));
    }
}

/// Hanging up a group call while sharing stops the share *before* the platform is told the
/// call is over. Android 16 reacts to a call ending while its MediaProjection still runs
/// (`STOP_REASON_CALL_END`); on the emulator the hang-up, which seals and posts a terminal
/// to every member before the call is dropped, stopped the projection 0.5 s after Telecom
/// heard, and SystemUI left "Stop sharing screen?" on the screen over a share already gone
/// (0.1.70: both hang-ups while sharing; a 1:1 hang-up, 0.27 s, did not). Once, still: the
/// call's drop after it stops nothing again.
#[tokio::test]
async fn a_group_hang_up_stops_the_share_before_the_platform_hears_the_call_is_over() {
    use crate::call::switches::CallMedia;
    let inner: Arc<Mutex<Session>> = Arc::default();
    let ring = client_core::callstate::random_call_id();
    RING_UNDER_TEST.with(|r| *r.borrow_mut() = ring.clone());
    eng().start_system_call(&ring, "G", false, false);
    let media = CallMedia::stopping_with(record_stop_order);
    crate::call::capture::switch_screen(&media, true); // `call_set_screen`
    media.toggles.screen_audio_on.store(true, Relaxed);
    inner.lock().await.group_call = Some(a_group_call(&ring, media));
    let _ = group_call_hangup_inner(&inner).await; // no client here: nothing to send
    assert!(
        !eng().system_calls().contains(&ring),
        "the system call ended"
    );
    let order: Vec<bool> = STOPPED_WHILE_HELD.with(|s| s.borrow_mut().drain(..).collect());
    assert_eq!(
        order,
        vec![true],
        "stopped once, while the platform still held the call"
    );
}

/// **F1.** An answer this device won, joining the call's room, is the account's call: a
/// new call cannot start or ring over it, and a hang-up — the in-call button or the system's
/// End — ends it there and then. Before, the claim was already gone and the call not yet
/// installed: the hang-up found nothing, and the call came up regardless.
#[tokio::test]
async fn an_answer_joining_its_room_can_be_hung_up_and_holds_the_slot() {
    for telecom in [false, true] {
        let inner: Arc<Mutex<Session>> = Arc::default();
        let ring = client_core::callstate::random_call_id();
        eng().start_system_call(&ring, "bob", false, true);
        inner.lock().await.answering = Some(a_won_claim(&ring));
        assert!(!call_slot_free(&*inner.lock().await));
        assert!(
            CallSlot::reserve(&inner).await.is_err(),
            "a new call started"
        );
        if telecom {
            disconnected(&inner, &ring).await;
        } else {
            let _ = call_hangup_inner(&inner).await; // no client here: nothing to send
        }
        let s = inner.lock().await;
        assert!(s.answering.is_none(), "telecom: {telecom}");
        assert!(!eng().system_calls().contains(&ring), "telecom: {telecom}");
        assert!(call_slot_free(&s));
    }
}

/// A won claim, as the winner path leaves it while the room is joined.
fn a_won_claim(ring_handle: &str) -> PendingClaim {
    PendingClaim {
        offer: PendingOffer {
            call_instance_id: client_core::callstate::random_call_id(),
            offer_id: client_core::callstate::random_call_id(),
            ring_handle: ring_handle.to_string(),
            call_id: "room".into(),
            key_b64: String::new(),
            username: "bob".into(),
            peer_key: "bob-key".into(),
            caller_device_id: "0".into(),
            caller_reply_to_mailbox: "b".repeat(64),
            expires_at: now_secs() + 60,
            caps: Vec::new(),
        },
        claim_nonce: client_core::callstate::random_call_id(),
        answering_device_id: "0".into(),
    }
}
