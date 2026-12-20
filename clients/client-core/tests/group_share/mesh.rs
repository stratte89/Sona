//! N members of one group call, a full mesh of blind pair rooms through an in-process
//! relay, each member behind its own shaped network ([`super::shaper`]), each running
//! whatever engine its [`MemberSpec`] names.
//!
//! The pair rooms are made the way the shell makes them (`tests/group_leg_move.rs` does the
//! same): a fresh `CallTicket` per pair, each side joins it from its own network and hands
//! the leg to its engine; the side with the smaller key is the pair's owner (`caller`).
//! The ratchet signalling that carries the tickets is not run (`tests/calls.rs` covers it):
//! what is measured here is media.
//!
//! The seam is [`Engine`]: one implementation per engine, chosen per member, so one call can
//! mix the group media engine with `run_group_call` (the 0.1.69 member). [`Voice069`] runs
//! `run_group_call`; `engine.rs`'s `GroupMedia` runs the group media engine, roughly like
//! this (`run_group_media`'s signature is in `src/groupshare/run.rs`):
//!
//! ```ignore
//! impl GroupMediaSink for FrameLog {            // video.rs: the per-viewer timelines
//!     fn video(&mut self, k: &str, t: Track, f: video::Frame) { FrameLog::video(self, k, t, f) }
//!     fn video_off(&mut self, k: &str, t: Track) { FrameLog::video_off(self, k, t) }
//!     fn screen_audio(&mut self, k: &str, _: &[i16; SCREEN_AUDIO_SAMPLES]) {
//!         FrameLog::screen_audio(self, k)
//!     }
//! }
//! struct GroupMedia { focus: ShareFocus }       // one per member, kept by the test
//! impl Engine for GroupMedia {
//!     fn label(&self) -> &'static str { "gshare" }
//!     fn caps(&self) -> Vec<String> { vec![GROUP_SHARE_CAP.into()] }
//!     fn run(&self, m: MemberRun) -> EngineFuture {
//!         let caps = PeerCaps::default();
//!         let (leg_tx, leg_rx) = unbounded_channel();
//!         // MeshLeg → GroupLeg, its caps learnt first (the shell knows them from the offer).
//!         // GroupMediaEvent → MemberEvent: PeerConnected/PeerLeft/Ended as such, the rest
//!         // as `Note(format!("{e:?}"))`.
//!         …
//!         Box::pin(run_group_media(leg_rx,
//!             GroupMediaIo { audio: m.audio, screen: m.screen, screen_audio: NoScreenAudio,
//!                            sink: m.sink, encoders: None },
//!             GroupMediaShared { toggles: m.toggles, gains: m.gains, caps,
//!                                focus: self.focus.clone() },
//!             m.stop, ev_tx))
//!     }
//! }
//! ```
//!
//! A test then names an engine per member ([`MemberSpec::new`]), shares with
//! [`Action::Share`], moves a viewer's focus with an [`Action::Call`] on its `ShareFocus`,
//! and reads the timelines from [`MemberOutcome::frames`].

// Harness surface for the group media engine's tests: not every test uses every part of it.
#![allow(dead_code)]

use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use client_core::call::CallTicket;
use client_core::groupcall::{run_group_call, GroupCallEvent, GroupLeg, PeerGains};
use client_core::media::{MediaToggles, VideoStats};
use client_core::Client;
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};

use super::shaper::{MemberLink, PipeSpec, Shaper};
use super::video::{FrameLog, ScreenFeed};
use super::voice::{SynthVoice, VoiceRec, MAX_MEMBERS};

/// Which transport every leg rides.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Via {
    WebSocket,
    Quic,
}

/// One leg handed to an engine: the leg as the shell hands it to `run_group_call`, and the
/// caps the peer's offer carried (the shell learns them before the leg exists).
pub struct MeshLeg {
    pub leg: GroupLeg,
    pub peer_caps: Vec<String>,
}

/// What an engine tells the harness, per peer (its own events mapped onto these).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MemberEvent {
    Connected(String),
    Left(String),
    Ended,
    /// Anything else the engine reports, as text (kept in the log, printed when verbose).
    Note(String),
}

/// Everything one member's engine is given for one stint in the call.
pub struct MemberRun {
    pub index: usize,
    /// The member's device key: what its peers' legs and events name it by.
    pub key: String,
    /// Legs, as pairs are made (people join mid-call). Closing does not end the call.
    pub legs: UnboundedReceiver<MeshLeg>,
    /// Microphone and speaker ([`SynthVoice`]).
    pub audio: SynthVoice,
    /// The member's screen (painted only once asked for a frame).
    pub screen: ScreenFeed,
    /// Where decoded video lands: per sender, per track, every frame and its age.
    pub sink: FrameLog,
    /// The member's switches: `muted`, `screen_on`, `screen_width` (the capture ask)…
    pub toggles: MediaToggles,
    pub gains: PeerGains,
    pub stop: tokio::sync::watch::Receiver<bool>,
    pub events: UnboundedSender<MemberEvent>,
}

pub type EngineFuture = Pin<Box<dyn Future<Output = client_core::Result<()>> + Send>>;

/// A group-call engine, as the harness runs it for a member.
pub trait Engine: Send + Sync {
    /// Names it in tables and logs.
    fn label(&self) -> &'static str;
    /// The caps this member's offers carry (what its peers' engines are told it can do).
    fn caps(&self) -> Vec<String>;
    /// The member's engine for one stint, until `member.stop`.
    fn run(&self, member: MemberRun) -> EngineFuture;
}

/// The voice-only engine every released client runs (`run_group_call`): the engine with
/// the flag off, and "a member on 0.1.69" in a mixed call.
pub struct Voice069;

impl Engine for Voice069 {
    fn label(&self) -> &'static str {
        "0.1.69"
    }

    fn caps(&self) -> Vec<String> {
        Vec::new()
    }

    fn run(&self, m: MemberRun) -> EngineFuture {
        Box::pin(async move {
            let (leg_tx, leg_rx) = unbounded_channel();
            let mut legs = m.legs;
            tokio::spawn(async move {
                while let Some(l) = legs.recv().await {
                    if leg_tx.send(l.leg).is_err() {
                        break;
                    }
                }
            });
            let (ev_tx, mut ev_rx) = unbounded_channel();
            let events = m.events;
            tokio::spawn(async move {
                while let Some(e) = ev_rx.recv().await {
                    let _ = events.send(match e {
                        GroupCallEvent::PeerConnected { peer_key } => {
                            MemberEvent::Connected(peer_key)
                        }
                        GroupCallEvent::PeerLeft { peer_key } => MemberEvent::Left(peer_key),
                        GroupCallEvent::Ended => MemberEvent::Ended,
                    });
                }
            });
            run_group_call(
                leg_rx,
                m.audio,
                m.stop,
                m.toggles.muted.clone(),
                m.gains,
                ev_tx,
            )
            .await
        })
    }
}

/// One member of the call.
#[derive(Clone)]
pub struct MemberSpec {
    pub engine: Arc<dyn Engine>,
    pub link: MemberLink,
    /// In the call from the start (`None`), or joining at this ms (see also [`Action`]).
    pub join_at_ms: Option<u64>,
    /// The member's screen, if it shares.
    pub screen: (usize, usize),
    /// A microphone that keeps time ([`SynthVoice::real_mic`]).
    pub real_mic: bool,
}

impl MemberSpec {
    pub fn new(engine: Arc<dyn Engine>, link: MemberLink) -> MemberSpec {
        MemberSpec {
            engine,
            link,
            join_at_ms: None,
            screen: (1280, 720),
            real_mic: false,
        }
    }

    pub fn real_mic(mut self) -> MemberSpec {
        self.real_mic = true;
        self
    }

    pub fn joins_at(mut self, ms: u64) -> MemberSpec {
        self.join_at_ms = Some(ms);
        self
    }
}

/// Something that happens to the call at a moment of it.
#[derive(Clone)]
pub enum Action {
    /// The member joins (again): fresh pair rooms with everyone in the call.
    Join(usize),
    /// The member hangs up: its engine stops and its legs close.
    Leave(usize),
    /// A member's uplink rate (`None` unshaped, `Some(0)` a stall).
    Up(usize, Option<u64>),
    /// A member's way back: its downlink, or every flow's path ([`super::shaper::Split`]).
    Down(usize, Option<u64>),
    /// A member's way back, every knob.
    DownSpec(usize, PipeSpec),
    /// A member's uplink, every knob.
    UpSpec(usize, PipeSpec),
    /// A member's network goes away (`true`: dead, dropping) or stalls (`false`), both ways;
    /// [`Action::Up`]/[`Action::Down`] end it.
    Outage(usize, bool),
    /// A member's share on or off (`toggles.screen_on`).
    Share(usize, bool),
    /// Fresh pair rooms between the member and everyone in the call, handed to both ends'
    /// running engines: the shell's pair recovery after the old legs dropped (the engines
    /// keep running; a leg whose peer was heard on the old room is refused while it lives).
    Relink(usize),
    /// A member's microphone muted or not (`toggles.muted`).
    Mute(usize, bool),
    /// Anything else, against the live call.
    Call(Arc<dyn Fn(&MeshCtl) + Send + Sync>),
}

/// The live call as an [`Action::Call`] sees it.
pub struct MeshCtl<'a> {
    pub members: &'a [MemberCtl],
    pub ms: u32,
}

/// A member's controls.
pub struct MemberCtl {
    pub key: String,
    pub toggles: MediaToggles,
    pub gains: PeerGains,
    pub shaper: Arc<Shaper>,
}

#[derive(Clone)]
pub struct MeshSpec {
    pub via: Via,
    pub members: Vec<MemberSpec>,
    pub secs: u64,
    /// `(ms, what)`, in any order.
    pub plan: Vec<(u64, Action)>,
    /// Each member on a runtime of its own with this many workers, as two machines would
    /// be (`share_uplink.rs`'s `machines`); `None`: all on the test's runtime.
    pub machines: Option<usize>,
    /// Print events and the plan as they happen.
    pub verbose: bool,
    /// How often the shapers' queues are sampled.
    pub sample_ms: u64,
}

impl MeshSpec {
    pub fn new(via: Via, members: Vec<MemberSpec>, secs: u64) -> MeshSpec {
        assert!((2..=MAX_MEMBERS).contains(&members.len()), "2..=8 members");
        MeshSpec {
            via,
            members,
            secs,
            plan: Vec::new(),
            machines: Some(2),
            verbose: std::env::var("MESH_VERBOSE").is_ok(),
            sample_ms: 20,
        }
    }

    pub fn at(mut self, ms: u64, action: Action) -> MeshSpec {
        self.plan.push((ms, action));
        self
    }
}

/// What a member did and was shown, for [`super::report`].
pub struct MemberOutcome {
    pub key: String,
    pub engine: &'static str,
    pub rec: Arc<VoiceRec>,
    pub frames: FrameLog,
    pub events: Vec<(u32, MemberEvent)>,
    pub shaper: Arc<Shaper>,
    /// `(ms, uplink queue ms, downlink queue ms)` every [`MeshSpec::sample_ms`] (the
    /// downlink's is the member's bucket: per-flow splits are not sampled).
    pub queue: Vec<(u32, f64, f64)>,
    /// When the member was in the call: `(joined ms, left ms)`; `left` = the end if it
    /// stayed.
    pub stints: Vec<(u32, u32)>,
    /// In the call from the start.
    pub initial: bool,
    /// What its engine said of itself (`MediaToggles::video_stats`: the 1:1 call's video
    /// lines, the group engine's share and leg lines), taken once a second: `(ms, line)`.
    pub stats: Vec<(u32, String)>,
}

pub struct MeshOutcome {
    pub via: Via,
    pub secs: u64,
    pub members: Vec<MemberOutcome>,
}

struct Live {
    legs: UnboundedSender<MeshLeg>,
    stop: tokio::sync::watch::Sender<bool>,
    task: tokio::task::JoinHandle<client_core::Result<()>>,
}

struct Member {
    spec: MemberSpec,
    key: String,
    shaper: Arc<Shaper>,
    ws_url: String,
    udp_port: u16,
    rt: Option<tokio::runtime::Runtime>,
    rec: Arc<VoiceRec>,
    frames: FrameLog,
    toggles: MediaToggles,
    gains: PeerGains,
    events: Arc<Mutex<Vec<(u32, MemberEvent)>>>,
    live: Option<Live>,
    stints: Vec<(u32, u32)>,
    stats: Vec<(u32, String)>,
}

struct Relay {
    base: String,
    ws: String,
    pinned: String,
    state: server::AppState,
    real_quic: server::quic::QuicInfo,
    relay_tcp: SocketAddr,
    relay_udp: SocketAddr,
}

/// The real relay in-process (`tests/common`'s, with room for a mesh of eight: 56 call
/// sockets from one address against a default cap of 64, and members come back).
async fn spawn_relay() -> Relay {
    let config = server::Config {
        max_call_ws_per_client: 1024,
        ..server::Config::default()
    };
    let state = server::AppState::new(config);
    let quic = server::quic::start(state.clone(), 0).expect("quic endpoint");
    *state.quic.lock().unwrap() = Some(quic.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app_state = state.clone();
    tokio::spawn(async move {
        axum::serve(listener, server::app(app_state).into_make_service())
            .await
            .unwrap();
    });
    let base = format!("http://{addr}");
    let pinned = Client::fetch_kt_pubkey(&base, None).await.unwrap();
    Relay {
        ws: format!("ws://{addr}/v1/ws"),
        base,
        pinned,
        state,
        relay_udp: SocketAddr::from(([127, 0, 0, 1], quic.port)),
        real_quic: quic,
        relay_tcp: addr,
    }
}

fn spawn_on<F>(rt: Option<&tokio::runtime::Runtime>, task: F) -> tokio::task::JoinHandle<F::Output>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    match rt {
        Some(rt) => rt.spawn(task),
        None => tokio::spawn(task),
    }
}

struct Mesh {
    spec: MeshSpec,
    relay: Relay,
    epoch: Instant,
    members: Vec<Member>,
}

impl Mesh {
    fn ms(&self) -> u32 {
        self.epoch.elapsed().as_millis() as u32
    }

    fn say(&self, what: &str) {
        if self.spec.verbose {
            eprintln!("  [{:>6} ms] {what}", self.ms());
        }
    }

    /// Join `ticket`'s room as member `m`, through `m`'s network, from `m`'s machine, and
    /// name the flow it opened after the leg.
    async fn join_leg(
        &self,
        m: usize,
        peer: usize,
        ticket: &CallTicket,
    ) -> client_core::call::CallMedia {
        let member = &self.members[m];
        let before = member.shaper.flows().len();
        let call_id = ticket.call_id.clone();
        let rt = member.rt.as_ref();
        let media = match self.spec.via {
            Via::WebSocket => {
                let client = Client::new(&self.relay.base, &member.ws_url, &self.relay.pinned);
                spawn_on(rt, async move { client.join_call_ws(&call_id).await })
                    .await
                    .unwrap()
                    .expect("joined the pair room over WebSocket")
            }
            Via::Quic => {
                // The client learns the QUIC port from the relay's discovery document, so
                // that is where a member's network is spliced in: the relay advertises the
                // member's front door while it joins (`share_uplink.rs` does the same).
                // Joins are one at a time, so nobody reads another member's port.
                *self.relay.state.quic.lock().unwrap() = Some(server::quic::QuicInfo {
                    port: member.udp_port,
                    ..self.relay.real_quic.clone()
                });
                let client = Client::new(&self.relay.base, &member.ws_url, &self.relay.pinned);
                let media = spawn_on(rt, async move { client.join_call(&call_id).await })
                    .await
                    .unwrap()
                    .expect("joined the pair room over QUIC");
                assert_eq!(
                    media.transport(),
                    "quic",
                    "a QUIC leg fell back to WebSocket"
                );
                media
            }
        };
        let label = format!("{}>{}", member.key, self.members[peer].key);
        for flow in &member.shaper.flows()[before..] {
            *flow.label.lock().unwrap() = label.clone();
        }
        media
    }

    /// Member `j` comes into the call: its engine starts, and a pair room is made with
    /// every member already in it.
    async fn join(&mut self, j: usize) {
        assert!(
            self.members[j].live.is_none(),
            "m{j} is in the call already"
        );
        let peers: Vec<usize> = (0..self.members.len())
            .filter(|&i| i != j && self.members[i].live.is_some())
            .collect();
        // A member coming back: its peers must have let its old legs go, or a newer room
        // for a pair whose peer was heard is refused (`run_group_call`'s leg intake).
        if let Some(&(_, left)) = self.members[j].stints.last() {
            let deadline = Instant::now() + Duration::from_secs(12);
            let key = self.members[j].key.clone();
            while Instant::now() < deadline
                && !peers.iter().all(|&i| {
                    self.members[i]
                        .events
                        .lock()
                        .unwrap()
                        .iter()
                        .any(|(at, e)| *at >= left && *e == MemberEvent::Left(key.clone()))
                })
            {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
        let at = self.ms();
        self.say(&format!("m{j} joins ({} pair rooms)", peers.len()));
        let m = &mut self.members[j];
        m.toggles = MediaToggles {
            video_stats: VideoStats::own(),
            ..MediaToggles::default()
        };
        let (legs_tx, legs_rx) = unbounded_channel();
        let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
        let (ev_tx, mut ev_rx) = unbounded_channel::<MemberEvent>();
        let run = MemberRun {
            index: j,
            key: m.key.clone(),
            legs: legs_rx,
            audio: if m.spec.real_mic {
                SynthVoice::new(j, self.epoch, m.rec.clone()).real_mic()
            } else {
                SynthVoice::new(j, self.epoch, m.rec.clone())
            },
            screen: ScreenFeed::new(self.epoch, m.spec.screen, m.toggles.screen_width.clone()),
            sink: m.frames.clone(),
            toggles: m.toggles.clone(),
            gains: m.gains.clone(),
            stop: stop_rx,
            events: ev_tx,
        };
        let task = spawn_on(m.rt.as_ref(), m.spec.engine.run(run));
        let (log, epoch, verbose, key) = (
            m.events.clone(),
            self.epoch,
            self.spec.verbose,
            m.key.clone(),
        );
        tokio::spawn(async move {
            while let Some(e) = ev_rx.recv().await {
                let at = epoch.elapsed().as_millis() as u32;
                if verbose {
                    eprintln!("  [{at:>6} ms] {key}: {e:?}");
                }
                log.lock().unwrap().push((at, e));
            }
        });
        m.live = Some(Live {
            legs: legs_tx,
            stop: stop_tx,
            task,
        });
        m.stints.push((at, u32::MAX));
        self.link_pairs(j, peers).await;
        self.say(&format!("m{j} joined"));
    }

    /// A fresh pair room between `j` and each of `peers`, a leg into each end's engine.
    async fn link_pairs(&mut self, j: usize, peers: Vec<usize>) {
        for i in peers {
            let ticket = CallTicket::mint();
            let mine = self.join_leg(j, i, &ticket).await;
            let theirs = self.join_leg(i, j, &ticket).await;
            for (me, peer, media) in [(j, i, mine), (i, j, theirs)] {
                let (my_key, peer_key) = (&self.members[me].key, &self.members[peer].key);
                let leg = MeshLeg {
                    leg: GroupLeg {
                        peer_key: peer_key.clone(),
                        media,
                        key_b64: ticket.key_b64.clone(),
                        caller: my_key < peer_key,
                    },
                    peer_caps: self.members[peer].spec.engine.caps(),
                };
                if let Some(live) = &self.members[me].live {
                    let _ = live.legs.send(leg);
                }
            }
        }
    }

    async fn leave(&mut self, j: usize) {
        let at = self.ms();
        let m = &mut self.members[j];
        if let Some(live) = m.live.take() {
            let _ = live.stop.send(true);
            let began = Instant::now();
            let ended = tokio::time::timeout(Duration::from_secs(5), live.task).await;
            let took = began.elapsed();
            if ended.is_err() || took > Duration::from_secs(2) {
                m.stats.push((at, format!("ENGINE SLOW TO STOP: {took:?}")));
            }
            if let Some(s) = m.stints.last_mut() {
                s.1 = at;
            }
        }
        self.take_stats(j);
        self.say(&format!("m{j} left"));
    }

    /// What member `j`'s engine said of itself since the last look.
    fn take_stats(&mut self, j: usize) {
        let at = self.ms();
        let lines = self.members[j].toggles.video_stats.take();
        for line in lines {
            if self.spec.verbose {
                eprintln!("  [{at:>6} ms] m{j} stats: {line}");
            }
            self.members[j].stats.push((at, line));
        }
    }

    fn ctls(&self) -> Vec<MemberCtl> {
        self.members
            .iter()
            .map(|m| MemberCtl {
                key: m.key.clone(),
                toggles: m.toggles.clone(),
                gains: m.gains.clone(),
                shaper: m.shaper.clone(),
            })
            .collect()
    }

    async fn apply(&mut self, action: Action) {
        match action {
            Action::Join(j) => self.join(j).await,
            Action::Leave(j) => self.leave(j).await,
            Action::Up(j, bps) => {
                self.say(&format!("m{j} uplink {bps:?}"));
                self.members[j].shaper.set_up(bps);
            }
            Action::Down(j, bps) => {
                self.say(&format!("m{j} downlink {bps:?}"));
                self.members[j].shaper.set_down(bps);
            }
            Action::DownSpec(j, spec) => {
                self.say(&format!("m{j} downlink {spec:?}"));
                self.members[j].shaper.set_down_spec(spec);
            }
            Action::UpSpec(j, spec) => {
                self.say(&format!("m{j} uplink {spec:?}"));
                self.members[j].shaper.up.set(spec);
            }
            Action::Outage(j, dead) => {
                self.say(&format!("m{j} network out (dead: {dead})"));
                self.members[j].shaper.outage(dead);
            }
            Action::Share(j, on) => {
                self.say(&format!("m{j} share {on}"));
                self.members[j]
                    .toggles
                    .screen_on
                    .store(on, Ordering::Relaxed);
            }
            Action::Relink(j) => {
                let peers: Vec<usize> = (0..self.members.len())
                    .filter(|&i| i != j && self.members[i].live.is_some())
                    .collect();
                self.say(&format!("m{j} relinks ({} pair rooms)", peers.len()));
                if self.members[j].live.is_some() {
                    self.link_pairs(j, peers).await;
                }
            }
            Action::Mute(j, on) => {
                self.say(&format!("m{j} muted {on}"));
                self.members[j].toggles.muted.store(on, Ordering::Relaxed);
            }
            Action::Call(f) => {
                let ctls = self.ctls();
                f(&MeshCtl {
                    members: &ctls,
                    ms: self.ms(),
                });
            }
        }
    }
}

/// Run one call to its end and hand back what every member did and was shown.
pub async fn run_mesh(spec: MeshSpec) -> MeshOutcome {
    let relay = spawn_relay().await;
    let epoch = Instant::now();
    let mut members = Vec::new();
    for (i, ms) in spec.members.iter().enumerate() {
        let shaper = Shaper::new(&ms.link, epoch);
        let ws_url = format!("ws://{}/v1/ws", shaper.tcp(relay.relay_tcp).await);
        let udp_port = shaper.udp(relay.relay_udp).await;
        members.push(Member {
            spec: ms.clone(),
            key: format!("m{i}"),
            shaper,
            ws_url,
            udp_port,
            rt: spec.machines.map(|workers| {
                tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(workers)
                    .enable_all()
                    .build()
                    .expect("a member's runtime")
            }),
            rec: VoiceRec::new(),
            frames: FrameLog::new(epoch),
            toggles: MediaToggles::default(),
            gains: PeerGains::default(),
            events: Arc::default(),
            live: None,
            stints: Vec::new(),
            stats: Vec::new(),
        });
    }
    let mut plan = spec.plan.clone();
    for (i, m) in spec.members.iter().enumerate() {
        if let Some(at) = m.join_at_ms {
            plan.push((at, Action::Join(i)));
        }
    }
    plan.sort_by_key(|(at, _)| *at);
    let mut mesh = Mesh {
        spec,
        relay,
        epoch,
        members,
    };
    for j in 0..mesh.members.len() {
        if mesh.spec.members[j].join_at_ms.is_none() {
            mesh.join(j).await;
        }
    }

    let end = epoch + Duration::from_secs(mesh.spec.secs);
    let mut queues: Vec<Vec<(u32, f64, f64)>> = vec![Vec::new(); mesh.members.len()];
    let mut next_sample = Instant::now();
    let mut next_stats = Instant::now() + Duration::from_secs(1);
    let mut plan = plan.into_iter().peekable();
    while Instant::now() < end {
        tokio::time::sleep_until(next_sample.into()).await;
        next_sample += Duration::from_millis(mesh.spec.sample_ms);
        while let Some((_, action)) =
            plan.next_if(|(at, _)| mesh.epoch.elapsed() >= Duration::from_millis(*at))
        {
            mesh.apply(action).await;
        }
        let ms = mesh.ms();
        for (m, q) in mesh.members.iter().zip(queues.iter_mut()) {
            q.push((ms, m.shaper.up.queue_ms(), m.shaper.down.queue_ms()));
        }
        if Instant::now() >= next_stats {
            next_stats += Duration::from_secs(1);
            for j in 0..mesh.members.len() {
                mesh.take_stats(j);
            }
        }
    }
    let end_ms = mesh.ms();
    for j in 0..mesh.members.len() {
        mesh.leave(j).await;
    }
    // The engines' tasks are aborted as they end, not waited for: give them a moment
    // before their runtimes go (as `share_uplink.rs` does).
    tokio::time::sleep(Duration::from_millis(200)).await;
    let mut out = Vec::new();
    for (m, queue) in mesh.members.into_iter().zip(queues) {
        if let Some(rt) = m.rt {
            rt.shutdown_background();
        }
        let stints = m.stints.iter().map(|&(a, b)| (a, b.min(end_ms))).collect();
        let events = m.events.lock().unwrap().clone();
        out.push(MemberOutcome {
            key: m.key,
            engine: m.spec.engine.label(),
            rec: m.rec,
            frames: m.frames,
            events,
            shaper: m.shaper,
            queue,
            stints,
            initial: m.spec.join_at_ms.is_none(),
            stats: m.stats,
        });
    }
    MeshOutcome {
        via: mesh.spec.via,
        secs: mesh.spec.secs,
        members: out,
    }
}
