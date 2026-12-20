//! Which engine runs a group call's media, and everything it is started with.
//!
//! Two engines: `client_core::groupcall::run_group_call`, voice only — what every group
//! call has run until now and still runs with group sharing off, exactly as before — and
//! the group media engine (`client_core::groupshare::run::run_group_media`), voice plus
//! screen shares both ways. The second runs only with group sharing on
//! (`client_core::groupshare::enabled`: `SONA_GROUP_SHARE`, else its default) *and* a build
//! that carries it (`run::ENGINE_BUILT`): a build without the engine keeps the voice-only
//! one.
//!
//! Both are assembled here into the call's [`GroupCallCtl`] and the tasks that run it (the
//! engine, and the event pump in `group_pump`), for `group::spawn_group_call` to spawn and
//! install. The media engine is handed what the 1:1 engine is (`call::engine`): the
//! microphone and speaker, our screen and its sound, the encoders — and a sink that names
//! the member every frame came from (`media_shell::GroupShellSink`).

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Mutex as StdMutex;

use client_core::call::AudioIo;
use client_core::groupcall::GroupLeg;
use client_core::groupshare::api::{GroupMediaEvent, GroupMediaIo, GroupMediaShared};
use client_core::groupshare::PeerCaps;
use client_core::media::{EncoderFactory, MediaToggles, ScreenAudioSource, VideoSource};
use tokio::sync::{mpsc, watch};

use super::group_pump::{Pump, RECONNECTING_WINDOW};
use super::group_stage::{CallStage, GroupStage};
use super::switches::CallMedia;
use crate::media_shell::GroupShellSink;
use crate::*;

/// The engine a group call runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Engine {
    /// `run_group_call`: voice only, as v0.1.69.
    Voice,
    /// `run_group_media`: voice and screen shares.
    Media,
}

/// The engine for group sharing switched `on` in a build whose group media engine is
/// `built`: the media engine only with both.
pub(crate) fn engine_for(on: bool, built: bool) -> Engine {
    if on && built {
        Engine::Media
    } else {
        Engine::Voice
    }
}

/// The engine this process runs group calls with.
pub(crate) fn engine() -> Engine {
    engine_for(
        client_core::groupshare::enabled(),
        client_core::groupshare::run::ENGINE_BUILT,
    )
}

/// What a group call is, before it has an engine: who, which ring, and its switches.
pub(crate) struct Setup {
    pub(crate) group_id: String,
    pub(crate) group_name: String,
    pub(crate) call_instance: String,
    pub(crate) ring_id: String,
    pub(crate) ring_handle: String,
    pub(crate) coordinator: GroupCoordinator,
    pub(crate) deadline: GroupRingDeadline,
    pub(crate) my_key: String,
    pub(crate) my_tickets: HashMap<String, (String, String)>,
    /// The call's switches (over the mute it has held since before it was installed).
    pub(crate) media: CallMedia,
    /// What its members' devices advertised, collected while it rang or was joined.
    pub(crate) peer_caps: PeerCaps,
}

/// A task of the call, for the caller to spawn.
pub(crate) type Task = Pin<Box<dyn Future<Output = ()> + Send + 'static>>;

/// A group call put together: the state to install, and its engine and pump to spawn.
pub(crate) struct Assembled {
    pub(crate) call: GroupCallCtl,
    pub(crate) tasks: Vec<Task>,
    /// It runs the media engine: once installed the page is told `video_ready`.
    pub(crate) media: bool,
}

/// A fresh install number (`GroupCallCtl::install`): never 0, never the same twice.
pub(crate) fn next_install() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

impl GroupCallCtl {
    /// This is install `install` of the call `call_instance` — not merely that call, which a
    /// return installs again (see [`GroupCallCtl::install`]).
    pub(crate) fn is(&self, call_instance: &str, install: u64) -> bool {
        self.install == install && self.call_instance == call_instance
    }
}

/// The parts of a call both engines' assembly share.
struct Parts {
    /// The install the call and its pump are (`GroupCallCtl::install`).
    install: u64,
    inner: Arc<Mutex<Session>>,
    client: Arc<Client>,
    gains: client_core::groupcall::PeerGains,
    connected: Arc<StdMutex<HashMap<String, String>>>,
    leg_tx: mpsc::UnboundedSender<GroupLeg>,
    stop: watch::Sender<bool>,
}

fn parts(
    inner: &Arc<Mutex<Session>>,
    client: &Arc<Client>,
) -> (
    Parts,
    mpsc::UnboundedReceiver<GroupLeg>,
    watch::Receiver<bool>,
) {
    let (stop, stop_rx) = watch::channel(false);
    let (leg_tx, leg_rx) = mpsc::unbounded_channel();
    (
        Parts {
            install: next_install(),
            inner: inner.clone(),
            client: client.clone(),
            // Per-listener volumes, shared with the mixing engine. Seeded per member as
            // their leg connects (the pump) — the first moment the peer key can be resolved
            // to a username, and it lands with the first frames.
            gains: client_core::groupcall::PeerGains::default(),
            connected: Arc::default(),
            leg_tx,
            stop,
        },
        leg_rx,
        stop_rx,
    )
}

impl Parts {
    /// `on`: group sharing is on (always, for a call on the media engine).
    fn pump(
        &self,
        setup: &Setup,
        stage: &GroupStage,
        ui: media_shell::UiChannel,
        on: bool,
    ) -> Pump {
        Pump {
            inner: self.inner.clone(),
            client: self.client.clone(),
            call_instance: setup.call_instance.clone(),
            install: self.install,
            ring_id: setup.ring_id.clone(),
            connected: self.connected.clone(),
            gains: self.gains.clone(),
            caps: setup.peer_caps.clone(),
            stage: stage.clone(),
            toggles: setup.media.toggles.clone(),
            ui,
            on,
            window: RECONNECTING_WINDOW,
            drop_grace: super::group_pump::DROP_GRACE,
        }
    }

    fn call(self, setup: Setup, stage: CallStage) -> GroupCallCtl {
        GroupCallCtl {
            call_instance: setup.call_instance,
            install: self.install,
            ring_id: setup.ring_id,
            ring_handle: setup.ring_handle,
            group_id: setup.group_id,
            group_name: setup.group_name,
            coordinator: setup.coordinator,
            deadline: setup.deadline,
            my_key: setup.my_key,
            media: setup.media,
            stage,
            gains: self.gains,
            legs_added: Default::default(),
            my_tickets: setup.my_tickets,
            used_call_ids: Default::default(),
            departed: Default::default(),
            reoffer_attempts: Default::default(),
            held_reoffers: Default::default(),
            recovering: Default::default(),
            leg_rooms: Default::default(),
            recover_cadence: super::group_recover::CADENCE,
            answer_arbiters: Default::default(),
            peer_caps: setup.peer_caps,
            connected: self.connected,
            clock: Default::default(),
            caps_seen: Default::default(),
            caps_owed: Default::default(),
            leg_tx: self.leg_tx,
            stop: self.stop,
            rejoin: None,
            takeover: Default::default(),
        }
    }
}

/// A call on the voice-only engine — group sharing off, or not built: what v0.1.69 ran.
pub(crate) fn voice<A: AudioIo>(
    inner: &Arc<Mutex<Session>>,
    client: &Arc<Client>,
    setup: Setup,
    audio: A,
) -> Assembled {
    let (parts, leg_rx, stop_rx) = parts(inner, client);
    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    let engine = {
        let muted = setup.media.toggles.muted.clone();
        let gains = parts.gains.clone();
        async move {
            let _ =
                client_core::groupcall::run_group_call(leg_rx, audio, stop_rx, muted, gains, ev_tx)
                    .await;
        }
    };
    let stage = GroupStage::new(false);
    let on = client_core::groupshare::enabled();
    let pump = parts
        .pump(&setup, &stage, eng().media_ui.clone(), on)
        .run(ev_rx);
    Assembled {
        call: parts.call(setup, CallStage::voice(stage)),
        tasks: vec![Box::pin(engine), Box::pin(pump)],
        media: false,
    }
}

/// What the platform plugs into the media engine besides the microphone and speaker.
pub(crate) struct Platform<S, SA> {
    /// Our screen, as the 1:1 path captures it (its preview is channel id 102).
    pub(crate) screen: S,
    /// Our share's sound.
    pub(crate) screen_audio: SA,
    pub(crate) encoders: Option<EncoderFactory>,
    /// The page's frame channel.
    pub(crate) ui: media_shell::UiChannel,
    /// Process-wide steps a call's media takes as it starts — the frame path's member ids
    /// made fresh, the share's choice of audio tied to this call's switch (as
    /// `call::engine` does for a 1:1 call).
    pub(crate) begin: fn(&MediaToggles),
    /// Where the level of the share sound playing goes (the mixer's).
    pub(crate) share_level: fn(Option<u32>),
}

/// This machine's platform, for a call with these switches.
pub(crate) fn platform(
    toggles: &MediaToggles,
) -> Platform<media_shell::SlotSource, media_shell::SystemAudioSource> {
    let ui = eng().media_ui.clone();
    Platform {
        screen: media_shell::SlotSource::screen(ui.clone(), toggles.screen_width.clone()),
        screen_audio: media_shell::SystemAudioSource::new(),
        // Hardware H.264 where this machine has proved it works, as a 1:1 call has it;
        // Android's frames are encoded in the engine (OpenH264), as in a 1:1 call.
        #[cfg(not(target_os = "android"))]
        encoders: Some(hwenc::factory()),
        #[cfg(target_os = "android")]
        encoders: None,
        ui,
        begin: begin_platform,
        share_level: crate::audio::set_group_share_gain,
    }
}

fn begin_platform(toggles: &MediaToggles) {
    media_shell::frames::new_group_call();
    // Which audio a share carries is chosen per call, and the choice drives this call's
    // audio-track switch: the track is on exactly while something is selected to send on
    // it. (Android's share sound is the switch itself: `share_audio::switch_screen_audio`.)
    #[cfg(not(target_os = "android"))]
    media_shell::appaudio::bind(toggles.screen_audio_on.clone());
    #[cfg(target_os = "android")]
    let _ = toggles;
}

/// A call on the group media engine, run by `run` (`run_group_media`; a test's own).
pub(crate) fn media<A, S, SA, R, F>(
    inner: &Arc<Mutex<Session>>,
    client: &Arc<Client>,
    setup: Setup,
    audio: A,
    aux: crate::audio::AuxSink,
    platform: Platform<S, SA>,
    run: R,
) -> Assembled
where
    A: AudioIo,
    S: VideoSource,
    SA: ScreenAudioSource,
    R: FnOnce(
            mpsc::UnboundedReceiver<GroupLeg>,
            GroupMediaIo<A, S, SA, GroupShellSink>,
            GroupMediaShared,
            watch::Receiver<bool>,
            mpsc::UnboundedSender<GroupMediaEvent>,
        ) -> F
        + Send
        + 'static,
    F: Future<Output = client_core::Result<()>> + Send + 'static,
{
    let (parts, leg_rx, stop_rx) = parts(inner, client);
    let toggles = setup.media.toggles.clone();
    (platform.begin)(&toggles);
    let stage = GroupStage::new(true);
    let io = GroupMediaIo {
        audio,
        screen: platform.screen,
        screen_audio: platform.screen_audio,
        sink: GroupShellSink::new(
            platform.ui.clone(),
            aux,
            stage.clone(),
            parts.connected.clone(),
            platform.share_level,
        ),
        encoders: platform.encoders,
    };
    // The engine reads the call's switches and volumes live, never holds the call's
    // `CallMedia` (its capture guard is the call's: `call::switches`).
    let shared = GroupMediaShared {
        toggles,
        gains: parts.gains.clone(),
        caps: setup.peer_caps.clone(),
        focus: stage.focus(),
    };
    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    let engine = {
        let ended = ev_tx.clone();
        async move {
            crate::diag!("[group] media engine starting");
            if let Err(error) = run(leg_rx, io, shared, stop_rx, ev_tx).await {
                crate::diag!("[group] media engine ended with error: {error}");
            }
            // However it ended, the call ends with it (the pump stops at the first).
            let _ = ended.send(GroupMediaEvent::Ended);
        }
    };
    let pump = parts.pump(&setup, &stage, platform.ui, true).run(ev_rx);
    Assembled {
        call: parts.call(setup, CallStage::live(stage)),
        tasks: vec![Box::pin(engine), Box::pin(pump)],
        media: true,
    }
}

/// Start an assembled call: its engine and pump (`spawn`: on the engine's runtime), then
/// the call installed — refused if it ended while its audio started — and, for a call on
/// the media engine, the page told it carries shares (`video_ready`).
pub(crate) fn launch(
    s: &mut Session,
    client: &Arc<Client>,
    assembled: Assembled,
    setup: &super::group_join::GroupSetup,
    spawn: impl Fn(Task),
) -> Result<super::group_join::Installed, String> {
    for task in assembled.tasks {
        spawn(task);
    }
    let installed = super::group_join::install_group_call(s, client, assembled.call, setup);
    if assembled.media && installed.is_ok() {
        eng().emit(
            "group_call",
            serde_json::json!({ "kind": "video_ready", "ready": true }),
        );
    }
    installed
}
