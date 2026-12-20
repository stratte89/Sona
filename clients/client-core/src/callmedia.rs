//! The call-room transport: joining a blind relay room and moving media through it.
//!
//! Split out of [`crate::call`], which owns the *cryptography and cadence* of a call —
//! keys, frame sealing, the 20 ms voice loop. This module owns the *pipe*: which
//! transport a leg negotiated, and the two very different disciplines media travels
//! under once it has one.
//!
//! That split is the point. Voice is loss-tolerant and on a hard deadline; video is
//! loss-intolerant and allowed to take its time. Keeping them apart is what
//! [`CellSender`] exists for, and having the transport in its own file makes the
//! asymmetry visible instead of buried in a thousand-line module.
//!
//! # Liveness
//!
//! A path can die without a word: a network that drops everything, a relay that is gone.
//! Three things notice, from the most to the least specific:
//!
//! * **The peer's voice stops** ([`crate::media::PEER_SILENCE_DROP`], 8 s). A call that
//!   has been heard always goes on being heard — a muted or silent peer sends encoded
//!   silence every 20 ms — so a session that hears nothing at all for that long ends, and
//!   the shell resumes the call. This is what catches every way a path can die, the far
//!   end's included, on either transport.
//! * **The leg's own transport goes quiet** (10 s): QUIC's negotiated idle timeout
//!   ([`crate::quicmedia`]), and on WebSocket a read watchdog with a ping every 2 s
//!   ([`WS_IDLE_TIMEOUT`]). These cover a leg that has no voice to hear — waiting alone in
//!   its room, a group leg — and, on QUIC, make the *relay* let go of a dead member as
//!   soon (an idle timeout is the smaller of the two ends'), which is how a peer without
//!   the watchdog above learns of the drop at all.
//! * The relay saying the peer left (`peer_left`).
//!
//! None of them may be tripped by a link that is only bad: `tests/call_liveness_lossy`
//! holds them to that.

use std::sync::Arc;

use futures_util::{FutureExt, SinkExt, StreamExt};
use tokio_tungstenite::tungstenite::Message as WsMessage;

use crate::{Client, ClientError, Result};

#[path = "callmedia_watch.rs"]
mod watch;
use watch::{close_code, WsEnd, WsWatch};

/// What the relay room socket yields.
#[derive(Debug)]
pub enum CallWireEvent {
    /// We are in the room; `peers` counts members including us. `media` is the relay's
    /// media protocol level: 1 = voice-only frame cap (legacy relay), 2 = video-size
    /// frames allowed. Video/screen tracks are enabled only when the relay says 2.
    Joined { peers: u8, media: u8 },
    /// The other party arrived — start streaming.
    PeerJoined,
    /// The other party left/hung up.
    PeerLeft,
    /// An opaque media frame from the peer (still sealed).
    Frame(Vec<u8>),
    /// Socket closed.
    Closed,
}

/// One leg of a call room, over either transport. QUIC is preferred (no TCP
/// head-of-line blocking: lost voice frames become silence, not stalls; each video
/// frame rides its own short reliable stream); WebSocket is the always-works fallback
/// for old relays and UDP-hostile networks. Same blind room, same E2E media.
///
/// "Preferred", not "assumed better". A network that drops half its UDP demotes itself
/// out of the QUIC path for the next quarter of an hour — see
/// [`crate::quicmedia::quic_media_demoted`] — because a transport whose only advantage is
/// latency is worth nothing on a link that is not delivering.
pub struct CallMedia {
    inner: MediaTransport,
    /// The relay's `joined`, consumed by the join itself and handed to the session on its
    /// first [`CallMedia::next_event`] so nothing downstream can tell the difference.
    ///
    /// The join has to *see* that message — see [`CallMedia::join_ack_timeout`] — but the
    /// media loop needs it too: its `peers` count is what tells a second joiner the peer is
    /// already in the room, and dropping it would trade one hang for another.
    pending: Option<CallWireEvent>,
    /// How long a session on this leg waits for the peer to join; see
    /// [`CallMedia::set_join_giveup`].
    join_giveup: std::time::Duration,
}

/// A WebSocket leg that has received nothing at all — no frame, no pong — for this long is
/// dead (see the module docs, "Liveness"). The QUIC leg's idle timeout is the same.
pub const WS_IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
/// A WebSocket leg that has received nothing for this long pings the relay, whose answer
/// is what keeps a quiet leg — alone in its room, waiting — from looking dead. A leg with
/// a peer in it hears a voice frame every 20 ms and never pings.
const WS_KEEPALIVE: std::time::Duration = std::time::Duration::from_secs(2);

/// When a WebSocket leg last received anything, and last pinged — counted from the first
/// time it is read, not from the join: the shell may spend up to 15 s on the audio devices
/// before the session reads anything, and a leg nobody was listening to has not been silent.
struct WsAlive {
    heard: tokio::time::Instant,
    pinged: tokio::time::Instant,
    read_yet: bool,
}

impl WsAlive {
    fn new() -> WsAlive {
        let now = tokio::time::Instant::now();
        WsAlive {
            heard: now,
            pinged: now,
            read_yet: false,
        }
    }
}

/// How long a join waits for the relay to confirm it (`joined`) before failing.
///
/// The WebSocket upgrade completes before the relay checks anything, so a refused join — a
/// malformed room id, a room already full, a relay at capacity — arrives as a socket that
/// opens and is then silently dropped. Without this the client reported a successful join for
/// a room it had never been admitted to, started a media session, and waited for a peer the
/// relay had never paired it with. Measured 2026-08-01: the caller logged "room joined" for a
/// room the relay logged no join against at all.
const JOIN_ACK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// The write half of a WebSocket leg, shared between the voice path and the reliable
/// path. `tokio::sync::Mutex` rather than `std`: it is held across `await`s.
type WsSink = Arc<tokio::sync::Mutex<futures_util::stream::SplitSink<crate::WsStream, WsMessage>>>;

/// One message onto a WebSocket leg: the sink's lock, then the write, watched (see
/// [`WsWatch`]). A failure is the leg's end as `what` saw it.
async fn ws_write(
    sink: &WsSink,
    watch: &WsWatch,
    msg: WsMessage,
    what: &'static str,
) -> Result<()> {
    let mut sink = sink.lock().await;
    let writing = watch.writing();
    let sent = sink.send(msg).await;
    writing.done(sent.is_ok());
    sent.map_err(|e| {
        let e = e.to_string();
        watch.ended(WsEnd::WriteFailed(what, e.clone()));
        ClientError::Ws(e)
    })
}

enum MediaTransport {
    /// Split, because the two halves belong to different tasks: the read half stays with
    /// the session loop, and the write half is shared with the reliable-send task through
    /// [`CellSender`].
    Ws {
        sink: WsSink,
        source: futures_util::stream::SplitStream<crate::WsStream>,
        alive: WsAlive,
        sock: WsSock,
        watch: Arc<WsWatch>,
    },
    Quic(crate::quicmedia::QuicMedia),
}

/// The TCP socket under a WebSocket leg — a second handle on it, taken at the join (the
/// stream is split and its halves handed out after that) — for what
/// [`CellSender::bound_unsent`] sets on it, and the last value set. `None` for a stream
/// that is not a plain or TLS TCP socket.
#[cfg(any(target_os = "linux", target_os = "android"))]
#[derive(Clone)]
struct WsSock(Option<Arc<(socket2::Socket, std::sync::atomic::AtomicU32)>>);

#[cfg(any(target_os = "linux", target_os = "android"))]
impl WsSock {
    fn of(ws: &crate::WsStream) -> WsSock {
        use tokio_tungstenite::MaybeTlsStream;
        let tcp = match ws.get_ref() {
            MaybeTlsStream::Plain(tcp) => tcp,
            MaybeTlsStream::Rustls(tls) => tls.get_ref().0,
            _ => return WsSock(None),
        };
        WsSock(
            socket2::SockRef::from(tcp)
                .try_clone()
                .ok()
                .map(|s| Arc::new((s, std::sync::atomic::AtomicU32::new(0)))),
        )
    }

    /// `TCP_NOTSENT_LOWAT`: the kernel takes no more from us while this much of what we
    /// wrote is still unsent (`u32::MAX`, its default: no such bound). Set only on change.
    fn bound_unsent(&self, bytes: u32) {
        use std::sync::atomic::Ordering;
        let Some(sock) = &self.0 else { return };
        if sock.1.swap(bytes, Ordering::Relaxed) != bytes
            && sock.0.set_tcp_notsent_lowat(bytes).is_err()
        {
            sock.1.store(0, Ordering::Relaxed);
        }
    }
}

/// Elsewhere there is no `TCP_NOTSENT_LOWAT`, and nothing is set.
#[cfg(not(any(target_os = "linux", target_os = "android")))]
#[derive(Clone)]
struct WsSock;

#[cfg(not(any(target_os = "linux", target_os = "android")))]
impl WsSock {
    fn of(_ws: &crate::WsStream) -> WsSock {
        WsSock
    }

    fn bound_unsent(&self, _bytes: u32) {}
}

/// Send-only handle for the **reliable** media path (video cells, control cells), cheap
/// to clone and safe to hand to another task.
///
/// This exists because a reliable send is allowed to take its time and a voice frame is
/// not. One encoded 1080p frame is tens of kilobytes; putting it on the wire means
/// waiting for congestion control, for a retransmit, or for a free QUIC stream — any of
/// which is tens to hundreds of milliseconds. While the session loop was doing that
/// wait inside its own `select!`, it was not capturing voice, not sending voice, and not
/// decoding the voice arriving from the peer: a screen share made the entire call — both
/// directions of speech, the share's own audio, and the video — go choppy at once. The
/// reliable path gets its own task so that wait costs nothing else.
#[derive(Clone)]
pub struct CellSender {
    inner: CellTransport,
}

#[derive(Clone)]
enum CellTransport {
    Ws(WsSink, WsSock, Arc<WsWatch>),
    Quic(crate::quicmedia::QuicCells),
}

/// Frames the WebSocket lossy pump may hold before it starts shedding (500 ms).
///
/// Deep enough that an ordinary TCP hiccup is absorbed rather than heard, shallow enough
/// that a wire which cannot carry 112 kbit/s is not allowed to build a queue nobody will
/// ever want played. Nothing waits on this queue by design.
const LOSSY_QUEUE: usize = 25;

/// Send handle for the **loss-tolerant** path (voice, screen audio) that never makes the
/// caller wait.
///
/// The voice tick has 20 ms to capture, encode, seal, send, decode whatever arrived and
/// service the video negotiation. On the QUIC transport a lossy send is one
/// fire-and-forget datagram and costs nothing. On the WebSocket fallback
/// [`CallMedia::send_lossy`] is a full TCP write **and flush**, behind the very mutex the
/// reliable path takes to push video cells — so the tick could sit there waiting on
/// congestion control or on a 40 kB screen-share frame, and while it waited it captured
/// nothing, sent nothing and decoded nothing. That is a stall in *both* directions, and
/// with the old drifting tick it also permanently cost the cadence the time it burned.
///
/// The pump task takes that wait. A frame that cannot be queued is dropped, which is
/// what "lossy" means: 20 ms of concealed silence at the far end beats a stalled call.
#[derive(Clone)]
pub struct LossySender {
    inner: LossyPath,
    /// Set by the pump when the transport is gone. The session ends on the read side
    /// too, but the tick must not keep encoding into a dead socket until it notices.
    dead: Arc<std::sync::atomic::AtomicBool>,
}

#[derive(Clone)]
enum LossyPath {
    /// A datagram send is a socket write that already cannot block; a task in front of
    /// it would only add a hop and a queue to fall behind in.
    Quic(crate::quicmedia::QuicCells),
    Ws(tokio::sync::mpsc::Sender<Vec<u8>>),
}

impl LossySender {
    /// Queue one loss-tolerant frame. Never blocks, never awaits.
    ///
    /// `false` means the transport is gone and the session should end — the same signal
    /// the awaiting `send_lossy` used to give by returning `Err`.
    pub fn send(&self, wire: Vec<u8>) -> bool {
        use std::sync::atomic::Ordering;
        if self.dead.load(Ordering::Relaxed) {
            return false;
        }
        match &self.inner {
            LossyPath::Quic(q) => {
                if q.send_lossy(wire).is_err() {
                    self.dead.store(true, Ordering::Relaxed);
                    return false;
                }
            }
            // A full queue is a wire that is already behind; the newest frame is the one
            // with the best chance of still being wanted, but so is every frame ahead of
            // it, and there is nothing to gain by reordering them. A *closed* one is the
            // pump having found the socket dead.
            LossyPath::Ws(tx) => {
                use tokio::sync::mpsc::error::TrySendError;
                match tx.try_send(wire) {
                    Ok(()) | Err(TrySendError::Full(_)) => {}
                    Err(TrySendError::Closed(_)) => {
                        self.dead.store(true, Ordering::Relaxed);
                        return false;
                    }
                }
            }
        }
        true
    }
}

impl CellSender {
    /// Send a group of cells that must arrive intact (one encoded video frame's
    /// fragments, or a control cell).
    pub async fn send_cells(&self, cells: Vec<Vec<u8>>) -> Result<()> {
        match &self.inner {
            // The lock is taken and released **per cell**, not per group: a voice frame
            // that comes due mid-frame gets the sink between two cells instead of waiting
            // for the whole group. Cells are individually addressed and reassembled by
            // the receiver, so interleaving costs nothing.
            CellTransport::Ws(sink, _, watch) => {
                for cell in cells {
                    ws_write(sink, watch, WsMessage::Binary(cell), "a reliable cell").await?;
                }
                Ok(())
            }
            CellTransport::Quic(q) => q.send_cells(cells).await,
        }
    }

    /// Let a WebSocket leg's kernel hold about `unsent` bytes of what we hand it and it has
    /// not yet put on the wire, and no more: past that, a send waits until it has. `None`:
    /// as much as the kernel takes (its own buffers, as ever).
    ///
    /// Voice and video of one pair leave through one TCP stream, and a sender's kernel
    /// takes megabytes. Whatever video it holds unsent when the link falls is in front of
    /// the voice until it has left — seconds, at the rate the link was left with. Bounded,
    /// the rest waits in the pacer, where a hold keeps it and an abandon
    /// (`uplink::Path::should_abandon`) throws it away.
    ///
    /// `TCP_NOTSENT_LOWAT`, on Linux and Android; elsewhere nothing is set. On QUIC nothing
    /// either: voice is datagrams that quinn puts in each packet ahead of stream data, and
    /// what quinn holds of the video measured no more than its congestion window lets it
    /// send — the voice's wait there is the path's queue, not the transport's.
    pub(crate) fn bound_unsent(&self, unsent: Option<u32>) {
        if let CellTransport::Ws(_, sock, _) = &self.inner {
            sock.bound_unsent(unsent.unwrap_or(u32::MAX));
        }
    }
}

/// One video frame's cells on their way out, a cell at a time — see
/// [`CellSender::group`].
pub struct GroupWriter {
    inner: GroupInner,
}

enum GroupInner {
    /// Every cell is its own WebSocket message, as it always was.
    Ws(WsSink, Arc<WsWatch>),
    /// Every cell is its own reliable group (a relay that keeps groups in order).
    QuicSplit(crate::quicmedia::QuicCells),
    /// All the cells are one reliable group, written as they are released.
    QuicWhole(crate::quicmedia::QuicGroup),
}

impl GroupWriter {
    /// Send the next cell of the frame. Returns once the transport has taken it, which
    /// under back-pressure is how the caller finds out there is any.
    pub async fn cell(&mut self, cell: Vec<u8>) -> Result<()> {
        match &mut self.inner {
            GroupInner::Ws(sink, watch) => {
                ws_write(sink, watch, WsMessage::Binary(cell), "a video cell").await
            }
            GroupInner::QuicSplit(q) => q.send_cells(vec![cell]).await,
            GroupInner::QuicWhole(group) => group.cell(cell).await,
        }
    }

    /// The frame is complete.
    pub fn finish(self) {
        if let GroupInner::QuicWhole(group) = self.inner {
            group.finish();
        }
    }
}

impl CellSender {
    /// Start sending one frame's cells one at a time, so that the caller can space
    /// them (and send other things between them).
    ///
    /// `split`: the relay keeps reliable groups in the order they were sent
    /// (`media >= 3` in its `joined`), so each cell may be a group of its own and the
    /// far end sees the frame arrive piece by piece. Without that promise the frame
    /// stays one group — on QUIC one stream, written into as the cells are released —
    /// because a relay that may reorder groups would reorder the pieces of a frame.
    pub fn group(&self, split: bool) -> GroupWriter {
        GroupWriter {
            inner: match &self.inner {
                CellTransport::Ws(sink, _, watch) => GroupInner::Ws(sink.clone(), watch.clone()),
                CellTransport::Quic(q) if split => GroupInner::QuicSplit(q.clone()),
                CellTransport::Quic(q) => GroupInner::QuicWhole(q.group()),
            },
        }
    }
}

/// Whether `SONA_CALL_TRANSPORT=ws` is set, pinning media to the WebSocket path.
///
/// An escape hatch, and a way to answer a question no log can: whether a bad call is bad
/// *because* of the transport. Measured 2026-08-02 on one pair of machines, back to back
/// — the leg on WebSocket delivered 251 frames of every 251, and the same machine on QUIC
/// minutes later delivered 52 of 250 while reporting all 250 handed over successfully.
/// One flag turns that from a suspicion into a controlled comparison, and meanwhile it
/// gives anyone on a UDP-hostile network a call that works.
///
/// Read per join rather than cached: a call placed after the variable changed should
/// honour it, and this is not on a hot path.
fn force_ws_media() -> bool {
    std::env::var("SONA_CALL_TRANSPORT")
        .map(|v| v.eq_ignore_ascii_case("ws"))
        .unwrap_or(false)
}

/// The relay's QUIC discovery document (`GET /v1/call/quic`).
#[derive(serde::Deserialize)]
struct QuicInfoResp {
    enabled: bool,
    #[serde(default)]
    port: u16,
    #[serde(default)]
    cert_sha256: String,
}

impl Client {
    /// The relay-room URL for a call id (same host as the delivery socket).
    pub fn call_ws_url(&self, call_id: &str) -> String {
        let base = self.ws_url.trim_end_matches("/v1/ws");
        format!("{base}/v1/call/{call_id}")
    }

    /// Join a call room. No identity is presented — the random id is the capability.
    /// Tries the QUIC media path first (lower latency on lossy links) and falls back
    /// to WebSocket silently; the choice is invisible to the engine and the peer (the
    /// relay bridges transports).
    pub async fn join_call(&self, call_id: &str) -> Result<CallMedia> {
        if let Some(quic) = self.try_join_call_quic(call_id).await {
            return Ok(CallMedia {
                inner: MediaTransport::Quic(quic),
                // The QUIC join negotiates on its own control stream and does not upgrade
                // first, so it has nothing to hold back here.
                pending: None,
                join_giveup: crate::media::PEER_JOIN_GIVEUP,
            });
        }
        self.join_call_ws(call_id).await
    }

    /// Join over WebSocket explicitly (fallback path; also useful in tests).
    pub async fn join_call_ws(&self, call_id: &str) -> Result<CallMedia> {
        let ws = self
            .ws_connect(self.ws_request(&self.call_ws_url(call_id))?)
            .await
            .map_err(|e| ClientError::Ws(e.to_string()))?;
        let sock = WsSock::of(&ws);
        let (sink, source) = ws.split();
        let mut media = CallMedia {
            inner: MediaTransport::Ws {
                sink: Arc::new(tokio::sync::Mutex::new(sink)),
                source,
                alive: WsAlive::new(),
                sock,
                watch: Arc::new(WsWatch::new()),
            },
            pending: None,
            join_giveup: crate::media::PEER_JOIN_GIVEUP,
        };
        // Not joined until the relay says so. The upgrade proves only that the socket opened,
        // and every server-side refusal happens after it — so accepting the upgrade as a join
        // is what let a client hold a room it was never admitted to.
        let ack = tokio::time::timeout(JOIN_ACK_TIMEOUT, async {
            loop {
                match media.next_event().await? {
                    joined @ CallWireEvent::Joined { .. } => return Ok(joined),
                    // The refusal, seen from here: the socket opens and is then dropped
                    // without a word.
                    CallWireEvent::Closed => {
                        return Err(ClientError::Protocol(
                            "the relay closed the call socket without admitting it to the room"
                                .into(),
                        ))
                    }
                    // Anything else before `joined` is not ours to interpret; keep reading.
                    _ => continue,
                }
            }
        })
        .await;
        let ack = match ack {
            Ok(ack) => ack?,
            Err(_) => {
                if let MediaTransport::Ws { watch, .. } = &media.inner {
                    watch.ended(WsEnd::Ours("the relay never confirmed the join"));
                }
                return Err(ClientError::Protocol(
                    "the relay never confirmed the call room join".into(),
                ));
            }
        };
        media.pending = Some(ack);
        Ok(media)
    }

    /// Best-effort QUIC attempt: discovery + connect + join, all inside one short
    /// timeout. Any failure (endpoint disabled, old relay, UDP blocked, bad pin)
    /// returns `None` and costs the call nothing but the timeout.
    async fn try_join_call_quic(&self, call_id: &str) -> Option<crate::quicmedia::QuicMedia> {
        // SOCKS proxy set: QUIC is UDP, which neither SOCKS5-over-TCP nor Tor carries —
        // a direct connect would bypass the proxy and leak the real IP it is hiding.
        // Skip straight to the relay-bridged WebSocket media path (proxied).
        if self.proxy_active() || force_ws_media() {
            return None;
        }
        // This network has already been measured losing UDP outright (see
        // `quicmedia::demote_quic_media`). Trying it again costs the first ten seconds of
        // the next call before it fails the same way.
        if crate::quicmedia::quic_media_demoted() {
            return None;
        }
        tokio::time::timeout(crate::quicmedia::CONNECT_TIMEOUT, async {
            let info: QuicInfoResp = self
                .http
                .get(format!("{}/v1/call/quic", self.base_url))
                .send()
                .await
                .ok()?
                .json()
                .await
                .ok()?;
            if !info.enabled || info.port == 0 {
                return None;
            }
            use base64::{engine::general_purpose::STANDARD_NO_PAD, Engine as _};
            let hash: [u8; 32] = STANDARD_NO_PAD
                .decode(&info.cert_sha256)
                .ok()?
                .try_into()
                .ok()?;
            let host = reqwest::Url::parse(&self.base_url)
                .ok()?
                .host_str()?
                .to_string();
            let addr = tokio::net::lookup_host((host.as_str(), info.port))
                .await
                .ok()?
                .next()?;
            crate::quicmedia::QuicMedia::connect(
                addr,
                &host,
                hash,
                call_id,
                self.access_token.as_deref(),
            )
            .await
            .ok()
        })
        .await
        .ok()
        .flatten()
    }
}

impl CallMedia {
    /// Let a session on this leg wait `d` for the peer to join, instead of
    /// [`crate::media::PEER_JOIN_GIVEUP`].
    ///
    /// For a **resumed** call: whichever end re-dials joins its fresh room as soon as its
    /// offer is through, and the other end may be on a network that is still down — it
    /// joins when it comes back, which may be most of the resume window later. The shell
    /// bounds that wait with the window itself.
    ///
    /// For a call **still ringing**: the caller joins its room as its offers go out, and the
    /// callee may answer — and only then join — at any moment of its ring. The shell bounds
    /// that wait with the ring.
    pub fn set_join_giveup(&mut self, d: std::time::Duration) {
        self.join_giveup = d.max(crate::media::PEER_JOIN_GIVEUP);
    }

    pub(crate) fn join_giveup(&self) -> std::time::Duration {
        self.join_giveup
    }

    /// Which transport this leg runs on (`"quic"` or `"ws"`), for status/UI/tests.
    pub fn transport(&self) -> &'static str {
        match &self.inner {
            MediaTransport::Ws { .. } => "ws",
            MediaTransport::Quic(_) => "quic",
        }
    }

    /// Send one loss-tolerant wire frame (voice, screen audio). Over QUIC this is an
    /// unreliable datagram — a dropped frame plays as 20 ms of silence and never
    /// stalls the stream. `Err` means the connection itself is gone.
    pub async fn send_lossy(&mut self, wire: Vec<u8>) -> Result<()> {
        match &mut self.inner {
            MediaTransport::Ws { sink, watch, .. } => {
                ws_write(sink, watch, WsMessage::Binary(wire), "voice").await
            }
            MediaTransport::Quic(q) => q.send_lossy(wire),
        }
    }

    /// What the transport itself reports about this leg, when it keeps such a thing.
    ///
    /// `None` on WebSocket, which has nothing of the sort to offer — TCP hides its own
    /// losses by definition, and a stall there shows up as latency rather than as a
    /// number. On QUIC it is the only way to tell "the wire dropped our audio" from "the
    /// transport never sent it", which our own counters cannot distinguish: a datagram
    /// send that returns `Ok` has been *queued*, not transmitted.
    pub fn transport_stats(&self) -> Option<String> {
        match &self.inner {
            MediaTransport::Quic(q) => Some(q.stats()),
            MediaTransport::Ws { .. } => None,
        }
    }

    /// A handle for the lossy path that cannot block the voice cadence, spawning the
    /// WebSocket pump task if this leg needs one. See [`LossySender`].
    ///
    /// One per session: each call mints a fresh queue and (on WebSocket) a fresh task,
    /// which lives until the handle and the session's frames stop coming.
    pub fn lossy_sender(&self) -> LossySender {
        let dead = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let inner = match &self.inner {
            MediaTransport::Quic(q) => LossyPath::Quic(q.cells()),
            MediaTransport::Ws { sink, watch, .. } => {
                let (tx, mut rx) = tokio::sync::mpsc::channel::<Vec<u8>>(LOSSY_QUEUE);
                let sink = sink.clone();
                let watch = watch.clone();
                let dead = dead.clone();
                tokio::spawn(async move {
                    while let Some(wire) = rx.recv().await {
                        let sent = ws_write(&sink, &watch, WsMessage::Binary(wire), "voice").await;
                        if sent.is_err() {
                            dead.store(true, std::sync::atomic::Ordering::Relaxed);
                            return;
                        }
                    }
                });
                LossyPath::Ws(tx)
            }
        };
        LossySender { inner, dead }
    }

    /// A handle for the reliable path, to be driven from its own task. See [`CellSender`]
    /// for why that separation is not optional.
    pub fn cell_sender(&self) -> CellSender {
        CellSender {
            inner: match &self.inner {
                MediaTransport::Ws {
                    sink, sock, watch, ..
                } => CellTransport::Ws(sink.clone(), sock.clone(), watch.clone()),
                MediaTransport::Quic(q) => CellTransport::Quic(q.cells()),
            },
        }
    }

    /// Await the next room event. Cancel-safe (a dropped future loses nothing).
    pub async fn next_event(&mut self) -> Result<CallWireEvent> {
        // The `joined` the join itself read, handed over once so the session sees the same
        // event stream it always did.
        if let Some(pending) = self.pending.take() {
            return Ok(pending);
        }
        match &mut self.inner {
            MediaTransport::Quic(q) => Ok(q.next_event().await),
            MediaTransport::Ws {
                sink,
                source,
                alive,
                watch,
                ..
            } => {
                if !alive.read_yet {
                    *alive = WsAlive {
                        read_yet: true,
                        ..WsAlive::new()
                    };
                }
                loop {
                    // Cancel-safe as before: the deadlines live in `alive`, not in this future,
                    // and a ping that is cut short has at worst been queued for the next write.
                    let dead_at = alive.heard + WS_IDLE_TIMEOUT;
                    let ping_at = alive.heard.max(alive.pinged) + WS_KEEPALIVE;
                    // Biased: what has arrived is read before any timer is believed.
                    let frame = tokio::select! {
                        biased;
                        frame = source.next() => frame,
                        _ = tokio::time::sleep_until(ping_at) => {
                            alive.pinged = tokio::time::Instant::now();
                            // Never waits for the sink: if something else is writing, the
                            // ping goes at the next look; and if the socket will not take it
                            // now (a group pair's bound on what it may hold unsent), it is
                            // left queued in the sink and leaves with the next write.
                            if let Ok(mut sink) = sink.try_lock() {
                                watch.pinged();
                                let _ = sink.send(WsMessage::Ping(Vec::new())).now_or_never();
                            }
                            continue;
                        }
                        _ = tokio::time::sleep_until(dead_at) => {
                            watch.ended(WsEnd::Idle(WS_IDLE_TIMEOUT));
                            return Err(ClientError::Ws(format!(
                                "call socket: nothing received for {} s",
                                WS_IDLE_TIMEOUT.as_secs()
                            )));
                        }
                    };
                    let Some(frame) = frame else {
                        watch.ended(WsEnd::Ended);
                        break;
                    };
                    alive.heard = tokio::time::Instant::now();
                    let frame = frame.map_err(|e| {
                        let e = e.to_string();
                        watch.ended(WsEnd::ReadFailed(e.clone()));
                        ClientError::Ws(e)
                    })?;
                    watch.received();
                    match frame {
                        WsMessage::Binary(b) => return Ok(CallWireEvent::Frame(b.to_vec())),
                        WsMessage::Text(t) => {
                            let v: serde_json::Value = match serde_json::from_str(t.as_str()) {
                                Ok(v) => v,
                                Err(_) => continue,
                            };
                            match v["type"].as_str() {
                                Some("joined") => {
                                    return Ok(CallWireEvent::Joined {
                                        peers: v["peers"].as_u64().unwrap_or(1) as u8,
                                        media: v["media"].as_u64().unwrap_or(1) as u8,
                                    })
                                }
                                Some("peer_joined") => return Ok(CallWireEvent::PeerJoined),
                                Some("peer_left") => {
                                    watch.ended(WsEnd::PeerLeft);
                                    return Ok(CallWireEvent::PeerLeft);
                                }
                                _ => continue,
                            }
                        }
                        // tungstenite answers a ping itself: it queues the pong as it reads
                        // the ping and writes it at the next read or write, never waiting
                        // for the socket. Sent from here, the reader would wait for the sink
                        // — behind a video cell a group pair's bound keeps from the kernel
                        // until the link has taken what is ahead of it, seconds on a
                        // collapsed uplink — and hear nothing from the peer meanwhile. (The
                        // relay pings every 30 s and needs no answer: it reads pongs and drops
                        // them.)
                        WsMessage::Ping(_) => {
                            watch.relay_pinged();
                            continue;
                        }
                        WsMessage::Close(frame) => {
                            watch.ended(WsEnd::RelayClosed(close_code(frame.as_ref())));
                            return Ok(CallWireEvent::Closed);
                        }
                        _ => continue,
                    }
                }
                Ok(CallWireEvent::Closed)
            }
        }
    }

    pub async fn close(self) {
        match self.inner {
            // Send a Close frame and go. Deliberately *not* `SinkExt::close`, which drives
            // the full closing handshake and therefore waits for the peer's Close reply —
            // a reply nobody is left to read, because the read half of this split is being
            // dropped right here. That wait would never finish, and `close` is on the path
            // that ends a call: hanging in it would leave the session task alive forever.
            // The relay treats the socket going away as leaving the room regardless, so
            // the frame is a courtesy and the timeout is the guarantee.
            MediaTransport::Ws { sink, watch, .. } => {
                watch.ended(WsEnd::Ours("the session let the leg go"));
                let _ = tokio::time::timeout(std::time::Duration::from_secs(1), async {
                    sink.lock().await.send(WsMessage::Close(None)).await
                })
                .await;
            }
            MediaTransport::Quic(q) => q.close(),
        }
    }
}

#[cfg(test)]
#[path = "callmedia_tests.rs"]
mod tests;
