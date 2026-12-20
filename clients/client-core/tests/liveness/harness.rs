//! A call between two engines, each reaching the real relay through a path that can be
//! cut: dropped both ways (the network gone), one way only, or the relay itself gone
//! (every connection closed, new ones refused) — and, for the other half of the question,
//! made merely bad: random datagram loss and short stalls.
//!
//! Shared by `call_liveness` (detection, quiet calls) and `call_liveness_lossy` (bad
//! links). They are separate test binaries because a lossy QUIC leg may demote QUIC for
//! the whole process (`quicmedia::demote_quic_media`), and a demotion must not quietly
//! turn the next test's QUIC leg into a WebSocket one.

#![allow(dead_code)] // each test binary uses its own part of this

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use client_core::call::{AudioIo, CallMedia, CallTicket, SAMPLES_PER_FRAME};
use client_core::media::{
    run_media_call, video, MediaEvent, MediaIo, MediaSink, MediaToggles, NoScreenAudio, NoVideo,
    Track, SCREEN_AUDIO_SAMPLES,
};
use client_core::Client;
use server::AppState;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::common::spawn_relay;

// ── A path that can be cut ───────────────────────────────────────────────────────────

/// The path carries everything.
pub const OPEN: u8 = 0;
/// Nothing either way, silently: the network is gone (a dead Wi-Fi, a tunnel).
pub const BLACKHOLE: u8 = 1;
/// Nothing from the client to the relay; the other way still works.
pub const UP_LOST: u8 = 2;
/// Nothing from the relay to the client; the other way still works.
pub const DOWN_LOST: u8 = 3;
/// The relay is gone: every connection through here is closed and new ones refused, and
/// datagrams go nowhere (a QUIC endpoint that is not there anymore says nothing).
pub const DEAD: u8 = 4;

pub struct Path {
    cut: AtomicU8,
    /// Datagrams lost at random, per mille, each way. TCP loses nothing here: what a lossy
    /// link does to TCP is delay, and that is what [`Path::stall`] is for.
    loss_permille: AtomicU32,
    /// Everything waits until this moment (ms after `epoch`), then goes.
    stalled_until: AtomicU64,
    epoch: Instant,
    dice: Mutex<u32>,
    /// Bumped by [`Path::rebind`]: the client's address as the relay sees it changed.
    generation: AtomicU32,
}

impl Path {
    pub fn new() -> Arc<Path> {
        Arc::new(Path {
            cut: AtomicU8::new(OPEN),
            loss_permille: AtomicU32::new(0),
            stalled_until: AtomicU64::new(0),
            epoch: Instant::now(),
            dice: Mutex::new(0x2545_f491),
            generation: AtomicU32::new(0),
        })
    }

    pub fn set(&self, cut: u8) {
        self.cut.store(cut, Ordering::Relaxed);
    }

    /// The client moves to another network (Wi-Fi to cellular): from now on it reaches the
    /// relay from a different address. Datagrams simply come from the new one — QUIC can
    /// follow a peer that moves — while a TCP connection belongs to the old address and
    /// is dead from here on, silently; new connections work.
    pub fn rebind(&self) {
        self.generation.fetch_add(1, Ordering::Relaxed);
    }

    fn generation(&self) -> u32 {
        self.generation.load(Ordering::Relaxed)
    }

    pub fn loss(&self, share: f64) {
        self.loss_permille
            .store((share * 1000.0) as u32, Ordering::Relaxed);
    }

    /// Hold everything, both ways, for `d` from now.
    pub fn stall(&self, d: Duration) {
        let until = self.epoch.elapsed() + d;
        self.stalled_until
            .store(until.as_millis() as u64, Ordering::Relaxed);
    }

    fn dead(&self) -> bool {
        self.cut.load(Ordering::Relaxed) == DEAD
    }

    /// This direction carries nothing at the moment.
    fn cut(&self, up: bool) -> bool {
        match self.cut.load(Ordering::Relaxed) {
            BLACKHOLE | DEAD => true,
            UP_LOST => up,
            DOWN_LOST => !up,
            _ => false,
        }
    }

    /// How much of a stall is left, if one is on.
    fn stall_left(&self) -> Option<Duration> {
        let until = Duration::from_millis(self.stalled_until.load(Ordering::Relaxed));
        until.checked_sub(self.epoch.elapsed())
    }

    fn lose(&self) -> bool {
        let p = self.loss_permille.load(Ordering::Relaxed);
        if p == 0 {
            return false;
        }
        let mut d = self.dice.lock().unwrap();
        *d ^= *d << 13;
        *d ^= *d >> 17;
        *d ^= *d << 5;
        *d % 1000 < p
    }
}

/// A TCP forwarder to `upstream` through `path`.
pub async fn tcp_path(upstream: SocketAddr, path: Arc<Path>) -> SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((client, _)) = listener.accept().await {
            let path = path.clone();
            tokio::spawn(async move {
                if path.dead() {
                    return; // a relay that is not there refuses: closed at once
                }
                let Ok(server) = tokio::net::TcpStream::connect(upstream).await else {
                    return;
                };
                let _ = client.set_nodelay(true);
                let _ = server.set_nodelay(true);
                let (cr, cw) = client.into_split();
                let (sr, sw) = server.into_split();
                let born = path.generation();
                let up = tokio::spawn(tcp_pump(cr, sw, path.clone(), true, born));
                let down = tokio::spawn(tcp_pump(sr, cw, path.clone(), false, born));
                let (stop_up, stop_down) = (up.abort_handle(), down.abort_handle());
                // The relay going away takes every connection with it.
                let gone = async {
                    while !path.dead() {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                };
                tokio::select! {
                    _ = up => {}
                    _ = down => {}
                    _ = gone => {}
                }
                stop_up.abort();
                stop_down.abort();
            });
        }
    });
    addr
}

/// One direction of a forwarded TCP connection. A cut path carries nothing and TCP gives
/// nothing up: what was written waits, and goes if the path comes back — as a real TCP
/// connection's retransmissions would carry it.
async fn tcp_pump(
    mut from: tokio::net::tcp::OwnedReadHalf,
    mut to: tokio::net::tcp::OwnedWriteHalf,
    path: Arc<Path>,
    up: bool,
    born: u32,
) {
    let mut buf = vec![0u8; 16 * 1024];
    loop {
        let n = match from.read(&mut buf).await {
            Ok(0) | Err(_) => return,
            Ok(n) => n,
        };
        // (A connection from an address the client has since left carries nothing again.)
        while path.cut(up) || path.stall_left().is_some() || path.generation() != born {
            if path.dead() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        if to.write_all(&buf[..n]).await.is_err() {
            return;
        }
    }
}

/// A UDP forwarder (one client) to `upstream` through `path`; returns its port.
pub async fn udp_path(upstream: SocketAddr, path: Arc<Path>) -> u16 {
    let front = Arc::new(tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap());
    let port = front.local_addr().unwrap().port();
    let client: Arc<Mutex<Option<SocketAddr>>> = Arc::default();
    let mut back = udp_back(upstream, &front, &client, &path, 0).await;
    {
        let (front, client, path) = (front.clone(), client.clone(), path.clone());
        tokio::spawn(async move {
            let mut buf = vec![0u8; 2048];
            let mut generation = 0;
            while let Ok((n, from)) = front.recv_from(&mut buf).await {
                *client.lock().unwrap() = Some(from);
                // Moved: the relay sees this client from a new address from now on.
                if path.generation() != generation {
                    generation = path.generation();
                    back = udp_back(upstream, &front, &client, &path, generation).await;
                }
                if path.cut(true) || path.lose() {
                    continue;
                }
                let bytes = buf[..n].to_vec();
                match path.stall_left() {
                    Some(wait) => {
                        let back = back.clone();
                        tokio::spawn(async move {
                            tokio::time::sleep(wait).await;
                            let _ = back.send(&bytes).await;
                        });
                    }
                    None => {
                        let _ = back.send(&bytes).await;
                    }
                }
            }
        });
    }
    port
}

/// The relay-facing socket of a UDP path for one of the client's addresses, and what
/// carries the relay's datagrams back from it — only while the client is still there.
async fn udp_back(
    upstream: SocketAddr,
    front: &Arc<tokio::net::UdpSocket>,
    client: &Arc<Mutex<Option<SocketAddr>>>,
    path: &Arc<Path>,
    generation: u32,
) -> Arc<tokio::net::UdpSocket> {
    let back = Arc::new(tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap());
    back.connect(upstream).await.unwrap();
    let (front, client, path) = (front.clone(), client.clone(), path.clone());
    let socket = back.clone();
    tokio::spawn(async move {
        let mut buf = vec![0u8; 2048];
        while let Ok(n) = back.recv(&mut buf).await {
            let Some(to) = *client.lock().unwrap() else {
                continue;
            };
            if path.generation() != generation {
                return; // sent to an address the client has left
            }
            if path.cut(false) || path.lose() {
                continue;
            }
            let bytes = buf[..n].to_vec();
            match path.stall_left() {
                Some(wait) => {
                    let front = front.clone();
                    tokio::spawn(async move {
                        tokio::time::sleep(wait).await;
                        let _ = front.send_to(&bytes, to).await;
                    });
                }
                None => {
                    let _ = front.send_to(&bytes, to).await;
                }
            }
        }
    });
    socket
}

// ── Two ends ─────────────────────────────────────────────────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Via {
    Ws,
    Quic,
}

/// The relay and how to reach it through a path.
pub struct Relay {
    pub base: String,
    pub ws: String,
    pub pinned: String,
    pub state: AppState,
    tcp: SocketAddr,
    udp: SocketAddr,
    quic: server::quic::QuicInfo,
}

impl Relay {
    pub async fn start() -> Relay {
        let (base, ws, state) = spawn_relay().await;
        let pinned = Client::fetch_kt_pubkey(&base, None).await.unwrap();
        let tcp: SocketAddr = base.trim_start_matches("http://").parse().unwrap();
        let quic = state.quic.lock().unwrap().clone().expect("quic endpoint");
        let udp = SocketAddr::from(([127, 0, 0, 1], quic.port));
        Relay {
            base,
            ws,
            pinned,
            state,
            tcp,
            udp,
            quic,
        }
    }

    /// Join `call_id` over `via`, through `path`. The QUIC port reaches the client in the
    /// relay's discovery document, so that is where the path is spliced in: the relay
    /// advertises the forwarder's port while this leg joins.
    pub async fn join(&self, call_id: &str, via: Via, path: &Arc<Path>) -> CallMedia {
        match via {
            Via::Ws => {
                let front = tcp_path(self.tcp, path.clone()).await;
                Client::new(&self.base, format!("ws://{front}/v1/ws"), &self.pinned)
                    .join_call_ws(call_id)
                    .await
                    .unwrap()
            }
            Via::Quic => {
                let port = udp_path(self.udp, path.clone()).await;
                *self.state.quic.lock().unwrap() = Some(server::quic::QuicInfo {
                    port,
                    ..self.quic.clone()
                });
                let joined = Client::new(&self.base, &self.ws, &self.pinned)
                    .join_call(call_id)
                    .await
                    .unwrap();
                *self.state.quic.lock().unwrap() = Some(self.quic.clone());
                assert_eq!(joined.transport(), "quic", "the QUIC leg was not used");
                joined
            }
        }
    }
}

/// A microphone with nothing to say — the engine sends encoded silence, exactly as for a
/// muted one — and a speaker that notes when it is handed the peer's voice.
#[derive(Clone)]
pub struct Quiet {
    epoch: Instant,
    /// Frames handed to the speaker.
    pub heard: Arc<AtomicU64>,
    /// When the last one was, ms after `epoch`; and the longest wait between two.
    last_ms: Arc<AtomicU64>,
    pub longest_gap_ms: Arc<AtomicU64>,
    /// Gaps are counted from here on (not across the call's own start).
    pub counting: Arc<AtomicBool>,
}

impl Quiet {
    fn new() -> Quiet {
        Quiet {
            epoch: Instant::now(),
            heard: Arc::default(),
            last_ms: Arc::default(),
            longest_gap_ms: Arc::default(),
            counting: Arc::default(),
        }
    }
}

impl AudioIo for Quiet {
    fn read_frame(&mut self, _buf: &mut [i16; SAMPLES_PER_FRAME]) -> bool {
        false
    }
    fn write_frame(&mut self, _frame: &[i16; SAMPLES_PER_FRAME]) {
        let now = self.epoch.elapsed().as_millis() as u64;
        let last = self.last_ms.swap(now, Ordering::Relaxed);
        if self.counting.load(Ordering::Relaxed) && last > 0 {
            self.longest_gap_ms
                .fetch_max(now.saturating_sub(last), Ordering::Relaxed);
        }
        self.heard.fetch_add(1, Ordering::Relaxed);
    }
}

struct NullSink;
impl MediaSink for NullSink {
    fn video(&mut self, _t: Track, _f: video::Frame) {}
    fn video_off(&mut self, _t: Track) {}
    fn screen_audio(&mut self, _p: &[i16; SCREEN_AUDIO_SAMPLES]) {}
}

/// One end's media session, watched.
pub struct End {
    pub audio: Quiet,
    pub toggles: MediaToggles,
    /// Every event, with when it came.
    pub events: Arc<Mutex<Vec<(Instant, MediaEvent)>>>,
    /// When the session ended, and how it said it did.
    pub ended: Arc<Mutex<Option<(Instant, String)>>>,
    stop: tokio::sync::watch::Sender<bool>,
}

impl End {
    pub fn start(media: CallMedia, key: &str, caller: bool, muted: bool) -> End {
        let (stop, stop_rx) = tokio::sync::watch::channel(false);
        let (ev_tx, mut ev_rx) = tokio::sync::mpsc::unbounded_channel();
        let toggles = MediaToggles::default();
        toggles.muted.store(muted, Ordering::Relaxed);
        let audio = Quiet::new();
        let end = End {
            audio: audio.clone(),
            toggles: toggles.clone(),
            events: Arc::default(),
            ended: Arc::default(),
            stop,
        };
        {
            let events = end.events.clone();
            tokio::spawn(async move {
                while let Some(ev) = ev_rx.recv().await {
                    events.lock().unwrap().push((Instant::now(), ev));
                }
            });
        }
        let ended = end.ended.clone();
        let key = key.to_string();
        tokio::spawn(async move {
            let io = MediaIo {
                audio,
                camera: NoVideo,
                screen: NoVideo,
                screen_audio: NoScreenAudio,
                encoders: None,
                sink: NullSink,
            };
            let result = run_media_call(
                media,
                &key,
                caller,
                Arc::new(AtomicBool::new(true)),
                io,
                stop_rx,
                toggles,
                ev_tx,
            )
            .await;
            let how = match result {
                Ok(()) => "ok".to_string(),
                Err(e) => e.to_string(),
            };
            *ended.lock().unwrap() = Some((Instant::now(), how));
        });
        end
    }

    pub fn flowing(&self) -> bool {
        self.events
            .lock()
            .unwrap()
            .iter()
            .any(|(_, e)| *e == MediaEvent::VoiceFlowing)
    }

    /// When the session ended, after `from`.
    pub fn ended_after(&self, from: Instant) -> Option<Duration> {
        self.ended
            .lock()
            .unwrap()
            .as_ref()
            .map(|(at, _)| at.saturating_duration_since(from))
    }

    pub fn how(&self) -> String {
        self.ended
            .lock()
            .unwrap()
            .as_ref()
            .map_or("still running".into(), |(_, how)| how.clone())
    }

    pub fn running(&self) -> bool {
        self.ended.lock().unwrap().is_none()
    }

    pub fn hang_up(&self) {
        let _ = self.stop.send(true);
    }
}

/// A call in progress: A is the caller, B the callee, each through its own path.
pub struct Call {
    pub relay: Relay,
    pub a: End,
    pub b: End,
    pub a_path: Arc<Path>,
    pub b_path: Arc<Path>,
}

impl Call {
    /// Place a call over the given transports and wait until voice flows both ways.
    pub async fn up(via: [Via; 2], muted: bool) -> Call {
        let relay = Relay::start().await;
        let ticket = CallTicket::mint();
        let (a_path, b_path) = (Path::new(), Path::new());
        let a_media = relay.join(&ticket.call_id, via[0], &a_path).await;
        let b_media = relay.join(&ticket.call_id, via[1], &b_path).await;
        let a = End::start(a_media, &ticket.key_b64, true, muted);
        let b = End::start(b_media, &ticket.key_b64, false, muted);
        let call = Call {
            relay,
            a,
            b,
            a_path,
            b_path,
        };
        let deadline = Instant::now() + Duration::from_secs(15);
        while !(call.a.flowing() && call.b.flowing()) {
            assert!(Instant::now() < deadline, "voice never flowed both ways");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        call.a.audio.counting.store(true, Ordering::Relaxed);
        call.b.audio.counting.store(true, Ordering::Relaxed);
        call
    }

    /// Wait until both sessions have ended, or `limit` from `from`.
    pub async fn both_end(&self, from: Instant, limit: Duration) {
        while (self.a.running() || self.b.running()) && from.elapsed() < limit {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    pub fn hang_up(&self) {
        self.a.hang_up();
        self.b.hang_up();
    }
}

/// `Some(secs)` as "N.N s", `None` as "not within the wait".
pub fn secs(d: Option<Duration>) -> String {
    d.map_or("not within the wait".into(), |d| {
        format!("{:.1} s", d.as_secs_f64())
    })
}
