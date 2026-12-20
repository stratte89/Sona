//! The shell wired to the group media engine, with a scripted engine in its place: the
//! same signature as `client_core::groupshare::run::run_group_media`, playing what each
//! test tells it — events, frames and share sound into the sink — and reading back what the
//! real engine reads (the page's focus, the call's switches). Everything else is real: the
//! assembly and launch of the call (`group_media`), its pump, its stage, the sink and the
//! frame path, the page's commands, the terminal handler, the hang-up.
//!
//! One call at a time ([`RIGS`]): the live stage, the frame path's members' ids and the
//! share-level hook are process-wide.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
use std::sync::Mutex as StdMutex;
use std::time::Duration;

use client_core::callstate::{CallPhase, CallTerminalReason, CALL_RING_TIMEOUT_SECS};
use client_core::groupcall::GroupLeg;
use client_core::groupshare::api::{
    GroupMediaEvent, GroupMediaIo, GroupMediaShared, GroupMediaSink, Layer,
};
use client_core::groupshare::{caps_for, PeerCaps};
use client_core::media::{
    video, NoScreenAudio, NoVideo, ScreenAudioSource, Track, VideoSource, SCREEN_AUDIO_SAMPLES,
};
use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot, watch};

use super::group_media::{launch, media, Platform, Setup};
use super::group_pump_tests::past_drop_grace;
use super::group_test_mesh::{device, group, ring_by, Device, Group, Ring, BOB, CAROL, DAVE};
use crate::call::switches::{CallMedia, Capturing};
use crate::engine::observed;
use crate::*;

/// One rig at a time.
pub(crate) static RIGS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// A microphone that hears nothing and a speaker that plays nowhere.
pub(crate) struct Quiet;

impl client_core::call::AudioIo for Quiet {
    fn read_frame(&mut self, _: &mut [i16; client_core::call::SAMPLES_PER_FRAME]) -> bool {
        false
    }
    fn write_frame(&mut self, _: &[i16; client_core::call::SAMPLES_PER_FRAME]) {}
}

/// What the test has the scripted engine do.
pub(crate) enum Step {
    /// Report this.
    Event(GroupMediaEvent),
    /// A decoded frame of (owner, track), this wide and tall, into the sink.
    Video(&'static str, Track, (usize, usize)),
    VideoOff(&'static str, Track),
    /// 20 ms of (owner)'s share sound, every sample this value.
    Sound(&'static str, i16),
    /// What the page's focus on (owner) reads now.
    Focus(&'static str, oneshot::Sender<Layer>),
    /// Whether our share is switched on, as the engine reads it.
    ScreenOn(oneshot::Sender<bool>),
    /// Return, cleanly or not.
    End,
    Fail,
}

type Steps = mpsc::UnboundedReceiver<(Step, oneshot::Sender<()>)>;

/// The scripted engine. `stopped`: set when the call's stop reached it.
async fn scripted<A, S, SA, K>(
    mut legs: mpsc::UnboundedReceiver<GroupLeg>,
    mut io: GroupMediaIo<A, S, SA, K>,
    shared: GroupMediaShared,
    mut stop: watch::Receiver<bool>,
    events: mpsc::UnboundedSender<GroupMediaEvent>,
    mut steps: Steps,
    stopped: Arc<AtomicBool>,
) -> client_core::Result<()>
where
    A: client_core::call::AudioIo,
    S: VideoSource,
    SA: ScreenAudioSource,
    K: GroupMediaSink,
{
    let mut legs_open = true;
    loop {
        tokio::select! {
            changed = stop.changed() => {
                if changed.is_err() || *stop.borrow() {
                    stopped.store(true, SeqCst);
                    return Ok(());
                }
            }
            leg = legs.recv(), if legs_open => legs_open = leg.is_some(),
            step = steps.recv() => {
                let Some((step, done)) = step else { return Ok(()) };
                match step {
                    Step::Event(event) => {
                        let _ = events.send(event);
                    }
                    Step::Video(owner, track, (width, height)) => io.sink.video(
                        owner,
                        track,
                        video::Frame { width, height, i420: vec![9; width * height * 3 / 2] },
                    ),
                    Step::VideoOff(owner, track) => io.sink.video_off(owner, track),
                    Step::Sound(owner, v) => io.sink.screen_audio(owner, &[v; SCREEN_AUDIO_SAMPLES]),
                    Step::Focus(owner, answer) => {
                        let _ = answer.send(shared.focus.get(owner));
                    }
                    Step::ScreenOn(answer) => {
                        let _ = answer.send(shared.toggles.screen_on.load(SeqCst));
                    }
                    Step::End => {
                        let _ = done.send(());
                        return Ok(());
                    }
                    Step::Fail => {
                        let _ = done.send(());
                        return Err(client_core::ClientError::Crypto("scripted failure".into()));
                    }
                }
                let _ = done.send(());
            }
        }
    }
}

/// The level the sink last gave the mixer (`u64::MAX`: none).
static LEVEL: AtomicU64 = AtomicU64::new(u64::MAX);

fn level(gain: Option<u32>) {
    LEVEL.store(gain.map_or(u64::MAX, u64::from), SeqCst);
}

/// The toggles the platform was begun with (the call's own screen-audio switch?).
static BEGUN: StdMutex<Option<Arc<AtomicBool>>> = StdMutex::new(None);

fn begun(toggles: &client_core::media::MediaToggles) {
    media_shell::frames::new_group_call();
    *BEGUN.lock().unwrap() = Some(toggles.screen_audio_on.clone());
}

thread_local! {
    static CAPTURE_STOPPED: std::cell::RefCell<Vec<Capturing>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

fn capture_stopped(was: Capturing) {
    CAPTURE_STOPPED.with(|s| s.borrow_mut().push(was));
}

/// A call of four on the media engine, joined by Bob — Carol and Dave are the members the
/// tests use (Bob owns his pair with Carol; Dave owns his with Bob).
pub(crate) struct Rig {
    pub(crate) g: Arc<Group>,
    pub(crate) ring: Ring,
    pub(crate) dev: Device,
    steps: mpsc::UnboundedSender<(Step, oneshot::Sender<()>)>,
    /// Every message on the page's frame channel.
    pub(crate) channel: Arc<StdMutex<Vec<Vec<u8>>>>,
    pub(crate) aux: crate::audio::AuxSink,
    /// The engine saw the call's stop.
    pub(crate) stopped: Arc<AtomicBool>,
    _one: tokio::sync::MutexGuard<'static, ()>,
}

impl Drop for Rig {
    /// The call ends with the rig (before the next rig may start): its engine stops, and
    /// the live stage is let go.
    fn drop(&mut self) {
        // (Another thread's task may hold the session for a moment.)
        for _ in 0..200 {
            if let Ok(mut s) = self.dev.inner.try_lock() {
                drop(s.group_call.take());
                return;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}

/// The page's frame channel, writing down what is sent on it.
pub(crate) fn channel() -> (media_shell::UiChannel, Arc<StdMutex<Vec<Vec<u8>>>>) {
    let seen = Arc::new(StdMutex::new(Vec::new()));
    let into = seen.clone();
    let channel = tauri::ipc::Channel::new(move |body| {
        if let tauri::ipc::InvokeResponseBody::Raw(bytes) = body {
            into.lock().unwrap().push(bytes);
        }
        Ok(())
    });
    (Arc::new(StdMutex::new(Some(channel))), seen)
}

/// The rig, its members' devices having advertised `caps` (device key → gshare1).
pub(crate) async fn rig_with(caps: &[(&str, bool)]) -> Rig {
    rig_in(Arc::new(group(CALL_RING_TIMEOUT_SECS)), caps).await
}

/// [`rig_with`], in Alice's group `g` (made once for several rigs: an account is slow to
/// make in a debug build).
pub(crate) async fn rig_in(g: Arc<Group>, caps: &[(&str, bool)]) -> Rig {
    let one = RIGS.lock().await;
    observed::take();
    CAPTURE_STOPPED.with(|s| s.borrow_mut().clear());
    // A ring of its own, from now: a group made for several rigs outlives a ring.
    let ring = ring_by("alice", &g.alice_key, CALL_RING_TIMEOUT_SECS);
    let dev = device(&g, "bob", BOB);
    {
        let mut s = dev.inner.lock().await;
        // The ring at its winner, as a call being started is when its media starts.
        let retention = call_retention_secs(&s);
        let now = now_secs();
        let (ci, id) = (&ring.call_instance, &ring.ring_id);
        let _ = s.calls().registry.receive_offer(
            ci,
            id,
            ring.deadline.created_at,
            ring.deadline.ring_expires_at,
            now,
            retention,
        );
        let _ = s
            .calls()
            .registry
            .transition(ci, id, CallPhase::Winner, now);
        s.group_starting = Some(crate::state::GroupStarting {
            group_id: g.group_id.clone(),
            call_instance: ci.clone(),
            ring_id: id.clone(),
            ring_handle: "ring".into(),
            coordinator: ring.coordinator.clone(),
            mute: crate::call::switches::Mute::new(Arc::default()),
            claims: Vec::new(),
        });
    }
    let peer_caps = PeerCaps::default();
    for (key, can) in caps {
        peer_caps.learn(key, &caps_for(*can));
    }
    let setup = Setup {
        group_id: g.group_id.clone(),
        group_name: "G".into(),
        call_instance: ring.call_instance.clone(),
        ring_id: ring.ring_id.clone(),
        ring_handle: "ring".into(),
        coordinator: ring.coordinator.clone(),
        deadline: ring.deadline,
        my_key: BOB.into(),
        my_tickets: HashMap::new(),
        media: CallMedia::stopping_with(capture_stopped),
        peer_caps,
    };
    let (ui, seen) = channel();
    let aux = crate::audio::test_aux();
    let platform = Platform {
        screen: NoVideo,
        screen_audio: NoScreenAudio,
        encoders: None,
        ui,
        begin: begun,
        share_level: level,
    };
    let (steps, script) = mpsc::unbounded_channel();
    let stopped = Arc::new(AtomicBool::new(false));
    let probe = stopped.clone();
    let assembled = media(
        &dev.inner,
        &dev.client,
        setup,
        Quiet,
        aux.clone(),
        platform,
        move |legs, io, shared, stop, events| {
            scripted(legs, io, shared, stop, events, script, probe)
        },
    );
    let installed = launch(
        &mut *dev.inner.lock().await,
        &dev.client,
        assembled,
        &super::group_join::GroupSetup::Start,
        |task| {
            tokio::spawn(task);
        },
    );
    assert!(installed.is_ok(), "{:?}", installed.err());
    let rig = Rig {
        g,
        ring,
        dev,
        steps,
        channel: seen,
        aux,
        stopped,
        _one: one,
    };
    settle().await;
    rig
}

/// Carol's device can see shares, Dave's is an older version.
pub(crate) async fn rig() -> Rig {
    rig_with(&[(CAROL, true), (DAVE, false)]).await
}

/// Long enough for the pump to have handled whatever was sent to it.
pub(crate) async fn settle() {
    tokio::time::sleep(Duration::from_millis(40)).await;
}

impl Rig {
    /// A member's group terminal for this rig's ring, as the delivery loop hands it over.
    pub(crate) fn terminal(&self, from_key: &str, reason: CallTerminalReason) -> InboundEvent {
        InboundEvent::GroupCallTerminalV2 {
            sender_identity_key: from_key.into(),
            group_id: self.g.group_id.clone(),
            call_instance_id: self.ring.call_instance.clone(),
            ring_id: self.ring.ring_id.clone(),
            reason,
            actor_device_id: "0".into(),
            coordinator_username: "alice".into(),
            coordinator_identity_key: self.g.alice_key.clone(),
            coordinator_device_id: "0".into(),
            expires_at: self.ring.deadline.expires_at,
        }
    }

    pub(crate) async fn step(&self, step: Step) {
        let (done, taken) = oneshot::channel();
        self.steps.send((step, done)).expect("the engine runs");
        taken.await.expect("the engine took the step");
        settle().await;
    }

    pub(crate) async fn event(&self, event: GroupMediaEvent) {
        self.step(Step::Event(event)).await;
    }

    pub(crate) async fn connected(&self, key: &str) {
        self.event(GroupMediaEvent::PeerConnected {
            peer_key: key.into(),
        })
        .await;
    }

    pub(crate) async fn track(&self, key: &str, on: bool) {
        self.event(GroupMediaEvent::PeerTrack {
            peer_key: key.into(),
            track: Track::Screen,
            on,
        })
        .await;
    }

    pub(crate) async fn focus(&self, owner: &'static str) -> Layer {
        let (answer, read) = oneshot::channel();
        self.step(Step::Focus(owner, answer)).await;
        read.await.unwrap()
    }

    pub(crate) async fn screen_on(&self) -> bool {
        let (answer, read) = oneshot::channel();
        self.step(Step::ScreenOn(answer)).await;
        read.await.unwrap()
    }

    /// The frame-channel messages since the last call: (id, width, height, bytes).
    pub(crate) fn sent(&self) -> Vec<(u8, u16, u16, usize)> {
        std::mem::take(&mut *self.channel.lock().unwrap())
            .into_iter()
            .map(|m| {
                let w = u16::from_be_bytes([m[1], m[2]]);
                let h = u16::from_be_bytes([m[3], m[4]]);
                (m[0], w, h, m.len())
            })
            .collect()
    }

    pub(crate) async fn call<T>(&self, f: impl FnOnce(&GroupCallCtl) -> T) -> Option<T> {
        self.dev.inner.lock().await.group_call.as_ref().map(f)
    }
}

/// The page's `group_call` events since the last call, on this thread.
pub(crate) fn page() -> Vec<Value> {
    observed::take()
        .into_iter()
        .filter_map(|line| {
            line.strip_prefix("emit group_call ")
                .map(|json| serde_json::from_str(json).unwrap())
        })
        .collect()
}

fn kinds(events: &[Value]) -> Vec<&str> {
    events.iter().filter_map(|e| e["kind"].as_str()).collect()
}

fn stream(events: &[Value]) -> Vec<Value> {
    events
        .iter()
        .filter(|e| e["kind"] == "member_stream")
        .map(|e| {
            let mut e = e.clone();
            // `since` is the shell's clock: checked on its own where it matters.
            e.as_object_mut().unwrap().remove("since");
            e
        })
        .collect()
}

/// Once the call is installed the page hears that it carries shares — once; a call the
/// install refuses (it ended while its audio started) says nothing, and its engine stops.
#[tokio::test]
async fn video_ready_once_the_call_is_installed() {
    let rig = rig().await;
    let events = page();
    assert_eq!(
        events,
        vec![json!({ "kind": "video_ready", "ready": true })],
        "{events:?}"
    );
    assert!(
        super::group_stage::live().is_some(),
        "the page's commands reach it"
    );
    assert_eq!(rig.call(|c| c.stage.media()).await, Some(true));
    // The engine is handed what the call has: the toggles the call's switches are, the
    // platform begun on that call's own share-audio switch (desktop: `appaudio::bind`).
    let audio_switch = rig.call(|c| c.media.toggles.screen_audio_on.clone()).await;
    let begun = BEGUN.lock().unwrap().clone();
    assert!(Arc::ptr_eq(&audio_switch.unwrap(), &begun.unwrap()));
    let g = rig.g.clone();
    drop(rig);

    // Refused: the ring is gone (no `group_starting` to take).
    let one = RIGS.lock().await;
    let ring = ring_by("alice", &g.alice_key, CALL_RING_TIMEOUT_SECS);
    let dev = device(&g, "bob", BOB);
    let (ui, _) = channel();
    let stopped = Arc::new(AtomicBool::new(false));
    let probe = stopped.clone();
    let (_steps, script) = mpsc::unbounded_channel();
    let setup = Setup {
        group_id: g.group_id.clone(),
        group_name: "G".into(),
        call_instance: ring.call_instance.clone(),
        ring_id: ring.ring_id.clone(),
        ring_handle: "ring".into(),
        coordinator: ring.coordinator.clone(),
        deadline: ring.deadline,
        my_key: BOB.into(),
        my_tickets: HashMap::new(),
        media: CallMedia::inert(),
        peer_caps: PeerCaps::default(),
    };
    let platform = Platform {
        screen: NoVideo,
        screen_audio: NoScreenAudio,
        encoders: None,
        ui,
        begin: |_| {},
        share_level: level,
    };
    let assembled = media(
        &dev.inner,
        &dev.client,
        setup,
        Quiet,
        crate::audio::test_aux(),
        platform,
        move |legs, io, shared, stop, events| {
            scripted(legs, io, shared, stop, events, script, probe)
        },
    );
    observed::take();
    let refused = launch(
        &mut *dev.inner.lock().await,
        &dev.client,
        assembled,
        &super::group_join::GroupSetup::Start,
        |task| {
            tokio::spawn(task);
        },
    );
    assert!(refused.is_err());
    settle().await;
    assert!(
        page().is_empty(),
        "video_ready for a call that is not there"
    );
    assert!(stopped.load(SeqCst), "its engine runs on");
    assert!(super::group_stage::live().is_none());
    drop(one);
}

/// Each member's share goes to the page on its own id, header and all, through the 1:1
/// frame path; the page is told what is on which id, what the sharer serves, and when it
/// ends. A frame ahead of its announcement binds the same id; a camera goes nowhere.
#[tokio::test]
async fn members_shares_reach_the_page_on_their_own_ids() {
    let rig = rig().await;
    page();
    rig.connected(CAROL).await;
    rig.connected(DAVE).await;
    let events = page();
    assert_eq!(
        events,
        vec![
            json!({ "kind": "peer_connected", "username": "carol", "gshare": true }),
            json!({ "kind": "peer_connected", "username": "dave", "gshare": false }),
        ]
    );
    let before = crate::now_secs() * 1000;
    rig.track(CAROL, true).await;
    let events = page();
    assert_eq!(
        stream(&events),
        vec![
            json!({ "kind": "member_stream", "username": "carol", "stream": "screen",
                     "id": 3, "on": true })
        ]
    );
    let since = events[0]["since"].as_u64().unwrap();
    assert!(since >= before && since <= crate::now_secs() * 1000 + 1000);
    rig.step(Step::Video(CAROL, Track::Screen, (64, 36))).await;
    assert_eq!(rig.sent(), vec![(3, 64, 36, 5 + 64 * 36 * 3 / 2)]);
    crate::call::frame_cmd::frame_ack(3, Some(320.0), Some(180.0), Some(false));
    // Dave's frame first, then his announcement: the same id.
    rig.step(Step::Video(DAVE, Track::Screen, (32, 18))).await;
    assert_eq!(rig.sent(), vec![(4, 32, 18, 5 + 32 * 18 * 3 / 2)]);
    crate::call::frame_cmd::frame_ack(4, None, None, Some(true));
    rig.track(DAVE, true).await;
    assert_eq!(stream(&page())[0]["id"], 4);
    // A camera (out of scope) and an unknown member's off: nothing.
    rig.step(Step::Video(CAROL, Track::Camera, (32, 18))).await;
    rig.step(Step::VideoOff("nobody", Track::Screen)).await;
    assert!(rig.sent().is_empty());
    // What Carol serves us, labelled; the same again is not news.
    for (layer, reduced) in [
        (Layer::Thumb, false),
        (Layer::Thumb, false),
        (Layer::Thumb, true),
    ] {
        rig.event(GroupMediaEvent::Serving {
            peer_key: CAROL.into(),
            track: Track::Screen,
            layer,
            reduced,
        })
        .await;
    }
    let served: Vec<Value> = stream(&page())
        .iter()
        .map(|e| e["served"].clone())
        .collect();
    assert_eq!(served, vec![json!("thumb"), json!("reduced")]);
    // She stops: the page is told, and her tile comes down on the channel.
    rig.track(CAROL, false).await;
    assert_eq!(
        stream(&page()),
        vec![
            json!({ "kind": "member_stream", "username": "carol", "stream": "screen",
                     "id": 3, "on": false, "reason": "stopped" })
        ]
    );
    assert_eq!(rig.sent(), vec![(3, 0, 0, 5)]);
    // The engine's own off for it: the marker again (the page takes the first).
    rig.step(Step::VideoOff(CAROL, Track::Screen)).await;
    assert_eq!(rig.sent(), vec![(3, 0, 0, 5)]);
    // `call_status` for a page reloaded now: Dave's share, the switches, the stage.
    let status = {
        let s = rig.dev.inner.lock().await;
        let g = s.group_call.as_ref().unwrap();
        crate::call::group_share::stage_status(&s.history, g).unwrap()
    };
    assert_eq!(status["video_ready"], true);
    assert_eq!(status["screen_on"], false);
    assert_eq!(status["streams"][0]["username"], "dave");
    assert_eq!(status["streams"][0]["id"], 4);
    assert_eq!(status["streams"].as_array().unwrap().len(), 1);
    assert_eq!(status["reconnecting"], json!([]));
}

/// The page's `thumb` for a member's stream is what the engine reads as the focus behind its
/// `Want`, from either command, the newest counting; only the share on the stage is heard,
/// at its sharer's own level, which the share-volume commands set by name.
#[tokio::test]
async fn the_pages_word_is_the_focus_and_the_stage_is_what_is_heard() {
    let rig = rig().await;
    rig.connected(CAROL).await;
    rig.connected(DAVE).await;
    rig.track(CAROL, true).await; // 3
    rig.track(DAVE, true).await; // 4
    assert_eq!(rig.focus(CAROL).await, Layer::Full, "nothing said: full");
    use crate::call::frame_cmd::{frame_ack as call_frame_ack, tile_room as call_tile_room};
    use crate::call::volume::{call_set_share_gain, call_set_share_muted, call_share_volume};
    call_tile_room(3, 300.0, 170.0, Some(true));
    call_frame_ack(4, Some(1600.0), Some(900.0), Some(false));
    assert_eq!(rig.focus(CAROL).await, Layer::Thumb);
    assert_eq!(rig.focus(DAVE).await, Layer::Full);
    // Another id (our own preview) says nothing about anyone's share.
    call_tile_room(102, 300.0, 170.0, Some(true));
    assert_eq!(rig.focus(DAVE).await, Layer::Full);
    // Only Dave's sound — the stage's — and at his level.
    rig.step(Step::Sound(CAROL, 7)).await;
    assert!(rig.aux.drain().is_empty(), "a thumbnail's sound was played");
    rig.step(Step::Sound(DAVE, 5)).await;
    assert_eq!(rig.aux.drain().len(), 1);
    assert_eq!(LEVEL.load(SeqCst), 50, "the default share level");
    call_set_share_gain(80, Some("dave".into()));
    call_set_share_muted(true, Some("carol".into()));
    assert_eq!(call_share_volume(Some("dave".into())).gain, 80);
    let carol = call_share_volume(Some("carol".into()));
    assert!(carol.muted && carol.gain == 50);
    rig.step(Step::Sound(DAVE, 5)).await;
    assert_eq!(LEVEL.load(SeqCst), 80);
    assert_eq!(rig.aux.drain().len(), 1);
    // The viewer puts Carol on the stage: her sound (muted for this call), not his.
    call_tile_room(3, 1600.0, 900.0, Some(false));
    call_tile_room(4, 300.0, 170.0, Some(true));
    rig.step(Step::Sound(DAVE, 5)).await;
    assert!(rig.aux.drain().is_empty());
    rig.step(Step::Sound(CAROL, 7)).await;
    assert_eq!(rig.aux.drain().len(), 1);
    assert_eq!(LEVEL.load(SeqCst), 0, "muted");
    // The call over, the commands reach no stage.
    drop(rig.dev.inner.lock().await.group_call.take());
    assert!(super::group_stage::live().is_none());
}

/// Our share in a group call is the call's own switches: the share command reaches them,
/// the engine reads them, and a capture that stops by itself turns them off.
#[tokio::test]
async fn the_share_switches_are_the_calls() {
    let rig = rig().await;
    {
        let s = rig.dev.inner.lock().await;
        let media = crate::call::group_share::share_switches(&s).expect("the group call's");
        crate::call::capture::switch_screen(media, true);
    }
    assert!(rig.screen_on().await);
    {
        let s = rig.dev.inner.lock().await;
        let media = crate::call::group_share::capture_switches(&s).expect("the group call's");
        crate::call::capture::switch_screen(media, false);
    }
    assert!(!rig.screen_on().await, "a lost share is off for the engine");
    let s = rig.dev.inner.lock().await;
    assert_eq!(
        crate::call::group_share::camera_switches(&s)
            .err()
            .as_deref(),
        Some(crate::call::group_share::GROUP_CAMERA)
    );
}

/// Who sees our share: by name, those that cannot (older versions) by the caps their
/// devices sent or proved on the leg, and again when the call's membership changes while we
/// share.
#[tokio::test]
async fn share_reach_follows_the_audience_and_the_members() {
    let rig = rig().await;
    rig.connected(CAROL).await;
    rig.connected(DAVE).await;
    {
        let s = rig.dev.inner.lock().await;
        let media = crate::call::group_share::share_switches(&s).unwrap();
        crate::call::capture::switch_screen(media, true);
    }
    page();
    rig.event(GroupMediaEvent::Viewers {
        full: vec![CAROL.into()],
        thumb: Vec::new(),
        limited: Vec::new(),
    })
    .await;
    assert_eq!(
        page(),
        vec![
            json!({ "kind": "share_reach", "seen": ["carol"], "cant": ["dave"],
                     "limited": [] })
        ]
    );
    // Dave's device proves it can on the leg: known from now on, and the page told.
    rig.event(GroupMediaEvent::Capable {
        peer_key: DAVE.into(),
    })
    .await;
    assert_eq!(
        page(),
        vec![
            json!({ "kind": "peer_connected", "username": "dave", "gshare": true }),
            json!({ "kind": "share_reach", "seen": ["carol"], "cant": [], "limited": [] }),
        ]
    );
    assert_eq!(
        rig.call(|c| c.peer_caps.group_share(DAVE)).await,
        Some(true)
    );
    // Carol's leg drops while we share: the reach again, without her.
    rig.event(GroupMediaEvent::Viewers {
        full: Vec::new(),
        thumb: vec![DAVE.into()],
        limited: vec![DAVE.into()],
    })
    .await;
    page();
    rig.event(GroupMediaEvent::PeerLeft {
        peer_key: CAROL.into(),
    })
    .await;
    past_drop_grace().await;
    let events = page();
    assert_eq!(
        events.last().unwrap(),
        &json!({ "kind": "share_reach", "seen": ["dave"], "cant": [], "limited": ["dave"] })
    );
}

/// A member's leg dropping is not their leaving: the page hears "dropped", their share ends
/// "dropped", they are reconnecting; back, their share returns on the same id, in the same
/// place in the order, with the page's pick of it kept. Their terminal — before or after
/// the leg goes — is a leave, and gives the id back.
#[tokio::test]
async fn a_drop_comes_back_and_a_leave_does_not() {
    let rig = rig().await;
    rig.connected(CAROL).await;
    rig.connected(DAVE).await;
    rig.track(CAROL, true).await;
    let since = page().last().unwrap()["since"].clone();
    crate::call::frame_cmd::tile_room(3, 1600.0, 900.0, Some(false));
    rig.sent();
    rig.event(GroupMediaEvent::PeerLeft {
        peer_key: CAROL.into(),
    })
    .await;
    assert_eq!(
        page(),
        Vec::<serde_json::Value>::new(),
        "a drop said before its grace"
    );
    past_drop_grace().await;
    assert_eq!(
        page(),
        vec![
            json!({ "kind": "member_stream", "username": "carol", "stream": "screen", "id": 3,
                    "on": false, "reason": "dropped" }),
            json!({ "kind": "peer_left", "username": "carol", "reason": "dropped" }),
        ]
    );
    assert_eq!(rig.sent(), vec![(3, 0, 0, 5)]);
    let reconnecting = |rig: &Rig| {
        let inner = rig.dev.inner.clone();
        async move {
            let s = inner.lock().await;
            let g = s.group_call.as_ref().unwrap();
            crate::call::group_share::stage_status(&s.history, g).unwrap()["reconnecting"].clone()
        }
    };
    assert_eq!(reconnecting(&rig).await, json!(["carol"]));
    // The pair is brought back (`group_recover`): her leg is up, her share re-announced.
    rig.connected(CAROL).await;
    assert_eq!(reconnecting(&rig).await, json!([]));
    rig.track(CAROL, true).await;
    let events = page();
    let back = events.last().unwrap();
    assert_eq!(
        (back["id"].clone(), back["since"].clone()),
        (json!(3), since)
    );
    assert_eq!(rig.focus(CAROL).await, Layer::Full, "the pick kept");
    // Dave hangs up: his terminal, then his leg ends.
    rig.track(DAVE, true).await;
    page();
    let leave = rig.terminal(DAVE, CallTerminalReason::DeclinedHere);
    super::group_signal::handle_group_answer_signal(&rig.dev.inner, &rig.dev.client, leave).await;
    assert_eq!(
        stream(&page()),
        vec![
            json!({ "kind": "member_stream", "username": "dave", "stream": "screen",
                     "id": 4, "on": false, "reason": "left" })
        ]
    );
    assert_eq!(
        rig.call(|c| c.stage.get(DAVE, Track::Screen)).await,
        Some(None)
    );
    rig.event(GroupMediaEvent::PeerLeft {
        peer_key: DAVE.into(),
    })
    .await;
    assert_eq!(
        page(),
        vec![json!({ "kind": "peer_left", "username": "dave", "reason": "left" })]
    );
    // Carol's leg drops, and then her terminal comes (within the grace, as a hang-up's
    // does): it was a leave after all, and the page never heard of a drop.
    rig.event(GroupMediaEvent::PeerLeft {
        peer_key: CAROL.into(),
    })
    .await;
    let leave = rig.terminal(CAROL, CallTerminalReason::DeclinedHere);
    super::group_signal::handle_group_answer_signal(&rig.dev.inner, &rig.dev.client, leave).await;
    past_drop_grace().await;
    let events = page();
    assert!(
        events.contains(&json!({ "kind": "peer_left", "username": "carol", "reason": "left" })),
        "{events:?}"
    );
    assert!(
        !events.iter().any(|e| e["reason"] == "dropped"),
        "a leave shown as a drop first: {events:?}"
    );
    assert!(
        events.contains(
            &json!({ "kind": "member_stream", "username": "carol", "stream": "screen",
                                  "id": 3, "on": false, "reason": "left" })
        ),
        "her share not ended: {events:?}"
    );
    assert_eq!(reconnecting(&rig).await, json!([]));
}

/// However the call ends, the engine is stopped, the page's commands reach nothing of it,
/// and what it captured stops — hang-up, the coordinator's end, the engine's own end or
/// failure, and the session dropping it (vault lock, account wipe, no answer: all take it).
#[tokio::test]
async fn every_end_takes_the_media_down() {
    let g = Arc::new(group(CALL_RING_TIMEOUT_SECS));
    for how in [
        "hang-up",
        "coordinator",
        "engine end",
        "engine failure",
        "taken",
    ] {
        let rig = rig_in(g.clone(), &[]).await;
        {
            let s = rig.dev.inner.lock().await;
            let media = crate::call::group_share::share_switches(&s).unwrap();
            crate::call::capture::switch_screen(media, true);
        }
        page();
        match how {
            "hang-up" => {
                crate::call::group_end::group_call_hangup_inner(&rig.dev.inner)
                    .await
                    .unwrap();
            }
            "coordinator" => {
                let end = rig.terminal(&rig.g.alice_key, CallTerminalReason::CallerCancelled);
                super::group_signal::handle_group_answer_signal(
                    &rig.dev.inner,
                    &rig.dev.client,
                    end,
                )
                .await;
            }
            "engine end" => rig.step(Step::End).await,
            "engine failure" => rig.step(Step::Fail).await,
            _ => drop(rig.dev.inner.lock().await.group_call.take()),
        }
        settle().await;
        assert!(rig.dev.inner.lock().await.group_call.is_none(), "{how}");
        if how.starts_with("engine") {
            assert!(kinds(&page()).contains(&"ended"), "{how}");
        } else {
            assert!(rig.stopped.load(SeqCst), "{how}: the engine runs on");
        }
        assert!(super::group_stage::live().is_none(), "{how}");
        let stopped: Vec<Capturing> = CAPTURE_STOPPED.with(|s| s.borrow_mut().drain(..).collect());
        assert_eq!(
            stopped,
            vec![Capturing {
                camera: false,
                screen: true,
                screen_audio: false
            }],
            "{how}"
        );
    }
}

/// The group media engine runs only with the feature on in a build that carries it; every
/// other combination is v0.1.69's voice-only engine. (`ENGINE_BUILT` is a parameter here,
/// so every combination is checked whatever this build's value.)
#[test]
fn the_media_engine_needs_the_flag_and_the_build() {
    use super::group_media::{engine_for, Engine};
    assert_eq!(engine_for(false, false), Engine::Voice);
    assert_eq!(
        engine_for(false, true),
        Engine::Voice,
        "flag off: as v0.1.69"
    );
    assert_eq!(engine_for(true, false), Engine::Voice, "no engine yet");
    assert_eq!(engine_for(true, true), Engine::Media);
}
