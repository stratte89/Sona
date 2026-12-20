//! QUIC transport for call media — the client side of the relay's `quic` module.
//!
//! Why: WebSocket media rides TCP, where one lost packet stalls everything behind it
//! (head-of-line blocking) — the worst failure mode for a live call. Over QUIC:
//!
//! * voice + screen-audio frames are **unreliable datagrams**: a lost frame is 20 ms
//!   of silence, never a stall;
//! * each encoded video frame's cells travel on **their own short reliable stream**:
//!   a retransmit delays only that frame, and the H.264 reference chain never breaks;
//! * room control (`joined` / `peer_joined` / `peer_left`) is newline-framed JSON on
//!   one bidirectional stream — reliable for the life of the call. A dissolved room
//!   may also arrive as the connection-close *reason* (`peer_left`), which QUIC
//!   delivers atomically even when the control line didn't flush first.
//!
//! Trust: QUIC mandates TLS, but the relay's certificate is a boot-time self-signed
//! one. The client fetches `{port, cert_sha256}` from `GET /v1/call/quic` over the
//! HTTPS channel it already trusts, then pins the **exact certificate hash** for the
//! QUIC handshake. The TLS layer is transport armor only — media above it is
//! end-to-end encrypted and the relay is blind either way (see `docs/PROTOCOL.md`).
//!
//! Failure anywhere here (UDP blocked, old relay, timeout) is silent: the caller
//! falls back to the WebSocket path. Latency is a bonus, never a requirement.

use std::sync::Arc;

use protocol_types::quicwire::{frame_cells, parse_cells, ALPN, MAX_STREAM_GROUP_BYTES};
use sha2::{Digest, Sha256};

use crate::call::CallWireEvent;
use crate::{ClientError, Result};

/// How long the whole QUIC attempt may take before the WebSocket fallback wins.
pub(crate) const CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

/// How long a QUIC join waits for the relay's `joined` before failing.
///
/// Writing the join is not joining: `write_all` returns once the bytes are handed to the
/// stream, so without this the connect reported success the instant the request left.
const JOIN_ACK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// How long a reliable group may go without a single byte arriving before it is given
/// up on. An *idle* bound, not a bound on the whole group: it used to be the latter —
/// two seconds from first byte to last — and that quietly made a slow downlink unable
/// to receive any frame larger than two seconds of itself. A keyframe of a full-size
/// screen is over a megabit; on a 500 kbit/s downlink it was dropped every time, the
/// decoder asked for another, and that one was dropped too. A group that is still
/// arriving is not stuck.
const GROUP_IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// Trust exactly one certificate, identified by the SHA-256 of its DER encoding (the
/// hash arrives over the already-authenticated HTTPS channel). Signatures are still
/// verified — the pin binds the key, the handshake proves possession of it.
#[derive(Debug)]
struct PinnedCert {
    sha256: [u8; 32],
}

impl rustls::client::danger::ServerCertVerifier for PinnedCert {
    fn verify_server_cert(
        &self,
        end_entity: &rustls::pki_types::CertificateDer<'_>,
        _intermediates: &[rustls::pki_types::CertificateDer<'_>],
        _server_name: &rustls::pki_types::ServerName<'_>,
        _ocsp: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> std::result::Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        if Sha256::digest(end_entity.as_ref()).as_slice() == self.sha256 {
            Ok(rustls::client::danger::ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::General("certificate pin mismatch".into()))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> std::result::Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &rustls::crypto::ring::default_provider().signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> std::result::Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &rustls::crypto::ring::default_provider().signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        rustls::crypto::ring::default_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// Datagram queue depth, in bytes: eight 20 ms voice frames (~2.2 kB).
///
/// quinn's default is **1 MiB**, and on a stream that runs at 14 kB/s that is not a
/// buffer, it is *seventy-four seconds* of voice. Datagrams are congestion-controlled
/// like everything else in QUIC, so on a path whose window has collapsed quinn keeps
/// accepting frames into that queue and dribbles them out as the window allows — the far
/// end hears a long silence and then a burst of audio from the past, and the frames that
/// finally overflow the queue are dropped after having been held for a minute. Measured
/// 2026-08-02: one leg delivering 52 of 250 frames in a window while its sender reported
/// 250 handed over successfully, with the receiver's jitter buffer trimming bursts.
///
/// Voice is worthless late. Eight frames is enough to ride out a scheduling hiccup in the
/// UDP socket and short enough that anything the path cannot carry is discarded while it
/// is still recent — the same discipline [`crate::callmedia::LossySender`] applies one
/// layer up, which was pointless while the layer below held a minute of backlog.
const DATAGRAM_QUEUE_BYTES: usize = 8 * crate::call::WIRE_FRAME;

/// Per-window packet loss, in percent, at which this network is judged UDP-hostile.
///
/// Fifteen percent is far past anything a codec can paper over — Opus' in-band FEC
/// carries one frame back, so it covers isolated losses and nothing like this — and far
/// past what any sane path does to a 112 kbit/s stream. A link this bad is not jittering,
/// it is dropping.
const LOSS_DEMOTE_RATIO: u64 = 15;
/// Loss so far past argument that one window is enough. Measured 2026-08-02: 53–62 %,
/// every window, for the whole call — a link doing this is not having a moment.
const LOSS_DEMOTE_NOW: u64 = 40;
/// Consecutive bad windows before demoting at [`LOSS_DEMOTE_RATIO`]. Two, so one burst
/// does not condemn a path that is otherwise fine.
const LOSS_DEMOTE_WINDOWS: u32 = 2;
/// How long a demotion lasts. Long enough to cover the rest of a conversation and the
/// call after it; short enough that a network fixed at the router comes back on its own.
const DEMOTE_FOR: std::time::Duration = std::time::Duration::from_secs(15 * 60);

/// When the QUIC media path was last measured as unusable, if it has been.
static QUIC_DEMOTED_AT: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);

/// Record that UDP is not carrying media on this network.
///
/// Measured 2026-08-02 on a real pair: one leg's QUIC connection lost 160 of every 340
/// packets it sent — 47 % — for the whole call, while the *same machine minutes earlier*
/// on the WebSocket path delivered 251 frames of 251 with none missing. quinn had put
/// every datagram on the wire (`frame_tx.datagram` matched what the engine handed over);
/// the network simply ate half of them. Nothing above the transport can fix that, and the
/// transport that works was already implemented — so use it.
fn demote_quic_media() {
    if let Ok(mut at) = QUIC_DEMOTED_AT.lock() {
        *at = Some(std::time::Instant::now());
    }
}

/// Whether the QUIC media path is currently out of favour (see [`demote_quic_media`]).
pub(crate) fn quic_media_demoted() -> bool {
    QUIC_DEMOTED_AT
        .lock()
        .ok()
        .and_then(|at| *at)
        .is_some_and(|at| at.elapsed() < DEMOTE_FOR)
}

/// How long a call's QUIC connection may receive nothing at all before it is dead.
///
/// It was quinn's default, 30 s: a network that died silently left the call on screen,
/// frozen, for half a minute. QUIC takes the **smaller** of the two ends' values, so this
/// also has the relay let go of a dead member's seat that soon and tell its peer
/// `peer_left` — which is how a peer without [`crate::media::PEER_SILENCE_DROP`] (an
/// older client, a group leg) learns of the drop. A relay that asks for longer (it asks
/// for 30 s) changes nothing; nothing on the relay needs to change for it.
///
/// Not a threshold a bad link can reach: a call in progress receives a voice datagram
/// every 20 ms, and an idle one (waiting alone in its room) the relay's answers to
/// [`KEEP_ALIVE`]. Measured against 10 % loss with 300 ms stalls
/// (`tests/call_liveness_lossy`).
pub(crate) const IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
/// Ping when nothing else has been sent for this long — five to an idle timeout, so a few
/// lost in a row cannot make a live connection look dead.
const KEEP_ALIVE: std::time::Duration = std::time::Duration::from_secs(2);

/// Transport settings for a call: real-time media, not a bulk transfer.
fn realtime_transport() -> quinn::TransportConfig {
    let mut t = quinn::TransportConfig::default();
    t.datagram_send_buffer_size(DATAGRAM_QUEUE_BYTES);
    t.keep_alive_interval(Some(KEEP_ALIVE));
    t.max_idle_timeout(Some(
        quinn::IdleTimeout::try_from(IDLE_TIMEOUT).expect("a ten-second idle timeout"),
    ));
    t
}

/// The reliable-send half of a QUIC leg (see [`QuicMedia::cells`]).
#[derive(Clone)]
pub(crate) struct QuicCells {
    conn: quinn::Connection,
}

impl QuicCells {
    /// Reliable group send (one video frame's cells, or a control cell): one short
    /// unidirectional stream, so a retransmit delays only its own frame.
    pub(crate) async fn send_cells(&self, cells: Vec<Vec<u8>>) -> Result<()> {
        let mut s = self
            .conn
            .open_uni()
            .await
            .map_err(|e| ClientError::Ws(format!("quic: {e}")))?;
        s.write_all(&frame_cells(&cells))
            .await
            .map_err(|e| ClientError::Ws(format!("quic: {e}")))?;
        let _ = s.finish();
        Ok(())
    }

    /// Start a reliable group that is written a cell at a time. See [`QuicGroup`].
    pub(crate) fn group(&self) -> QuicGroup {
        QuicGroup {
            conn: self.conn.clone(),
            stream: None,
        }
    }

    /// Loss-tolerant send from a cloned handle — the same datagram write as
    /// [`QuicMedia::send_lossy`], reachable from wherever the voice cadence lives.
    pub(crate) fn send_lossy(&self, frame: Vec<u8>) -> Result<()> {
        send_datagram(&self.conn, frame)
    }
}

/// One reliable group written a cell at a time, over however long the sender takes.
///
/// The same bytes on the wire as [`QuicCells::send_cells`] — one unidirectional stream,
/// each cell length-prefixed — so a relay cannot tell the difference and an old one
/// needs to know nothing. What differs is *when* they are written: a frame released at
/// a pace (see `media::uplink`) trickles into its stream as the pacer lets each cell
/// go, instead of landing in quinn's send buffer whole and being pushed at the link as
/// fast as the congestion window allows.
pub(crate) struct QuicGroup {
    conn: quinn::Connection,
    stream: Option<quinn::SendStream>,
}

impl QuicGroup {
    pub(crate) async fn cell(&mut self, cell: Vec<u8>) -> Result<()> {
        let stream = match self.stream.as_mut() {
            Some(stream) => stream,
            None => self.stream.insert(
                self.conn
                    .open_uni()
                    .await
                    .map_err(|e| ClientError::Ws(format!("quic: {e}")))?,
            ),
        };
        stream
            .write_all(&frame_cells(&[cell]))
            .await
            .map_err(|e| ClientError::Ws(format!("quic: {e}")))
    }

    /// End the group. Nothing was sent if no cell was written.
    pub(crate) fn finish(mut self) {
        if let Some(mut stream) = self.stream.take() {
            let _ = stream.finish();
        }
    }
}

/// One loss-tolerant frame onto a QUIC connection. Dropped frames are fine; a dead
/// connection is not — that's the only error surfaced.
fn send_datagram(conn: &quinn::Connection, frame: Vec<u8>) -> Result<()> {
    match conn.send_datagram(frame.into()) {
        Ok(()) => Ok(()),
        Err(quinn::SendDatagramError::ConnectionLost(e)) => {
            Err(ClientError::Ws(format!("quic: {e}")))
        }
        Err(_) => Ok(()), // too large / not supported: drop, engine cadence continues
    }
}

/// One QUIC call leg: the connection (for sending) plus a unified event queue fed by
/// background pump tasks (control lines, datagrams, incoming streams). The pumps keep
/// `next_event` cancel-safe — dropping its future loses nothing.
pub(crate) struct QuicMedia {
    conn: quinn::Connection,
    /// `(sent, lost)` at the previous [`QuicMedia::stats`] call, so each report is a rate
    /// over its own window rather than a lifetime total nobody can read at a glance.
    /// `Cell` because the report is taken through a shared reference from inside a
    /// `select!` arm that has already lent the connection out.
    last_path: std::cell::Cell<(u64, u64)>,
    /// Consecutive windows whose loss was over [`LOSS_DEMOTE_RATIO`].
    bad_windows: std::cell::Cell<u32>,
    events: tokio::sync::mpsc::UnboundedReceiver<CallWireEvent>,
    /// Keeps the endpoint (and its UDP socket) alive for the call's lifetime — and a moment
    /// past it: see [`QuicMedia::close`].
    endpoint: quinn::Endpoint,
    /// The relay's `joined`, read by the join itself and handed to the session on its first
    /// [`QuicMedia::next_event`] so nothing downstream can tell the difference.
    pending: Option<CallWireEvent>,
    /// The RTT estimate as last looked at, when it last changed, and when to look next (see
    /// [`UPLINK_DEAD`]).
    acked: (
        std::time::Duration,
        tokio::time::Instant,
        tokio::time::Instant,
    ),
}

/// A leg whose packets have gone this long without one being acknowledged has a dead
/// uplink, whatever it is still receiving. "Acknowledged" is read off the RTT estimate,
/// which quinn moves on every acknowledgement of a newer packet and on nothing else (ACK
/// frames themselves keep coming: the relay repeats its old ranges in everything it
/// sends).
///
/// The case is one direction of a path dying: this end goes on hearing the peer for a few
/// seconds — the relay keeps forwarding into this end's link until its congestion window
/// toward us fills, since our acknowledgements no longer reach it — while the peer, which
/// hears nothing from us, has already given up. The relay's `peer_left` cannot reach us
/// either: quinn holds a close behind the congestion window while datagrams are still
/// queued (quinn-proto 0.11, `poll_transmit`), and that window never reopens. Measured
/// (`tests/call_liveness`): this end noticed 13 s after the cut, by its own silence
/// watchdog, against the peer's 8 s; with this, 8 s.
///
/// The relay acknowledges within 25 ms, and something we send asks it to every 20 ms in a
/// call (voice) and every [`KEEP_ALIVE`] when nothing else goes (a quiet room), so on a
/// live path — lossy, stalling for seconds — acknowledgements never stop for this long.
const UPLINK_DEAD: std::time::Duration = crate::media::PEER_SILENCE_DROP;
/// How often the acknowledgements are looked at.
const ACK_LOOK_EVERY: std::time::Duration = std::time::Duration::from_secs(1);

impl QuicMedia {
    /// Connect, join the room, and start the receive pumps. `access_token` rides after
    /// the call id when set — a token-mode relay refuses the join without it (an open
    /// relay never reads the extra line, so sending it is always safe).
    pub(crate) async fn connect(
        addr: std::net::SocketAddr,
        server_name: &str,
        cert_sha256: [u8; 32],
        call_id: &str,
        access_token: Option<&str>,
    ) -> Result<QuicMedia> {
        let err = |e: String| ClientError::Ws(format!("quic: {e}"));

        let mut tls = rustls::ClientConfig::builder()
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(PinnedCert {
                sha256: cert_sha256,
            }))
            .with_no_client_auth();
        tls.alpn_protocols = vec![ALPN.to_vec()];
        let mut cfg = quinn::ClientConfig::new(Arc::new(
            quinn::crypto::rustls::QuicClientConfig::try_from(tls)
                .map_err(|e| err(e.to_string()))?,
        ));
        cfg.transport_config(Arc::new(realtime_transport()));
        let bind: std::net::SocketAddr = if addr.is_ipv4() {
            "0.0.0.0:0".parse().expect("addr")
        } else {
            "[::]:0".parse().expect("addr")
        };
        let mut endpoint = quinn::Endpoint::client(bind).map_err(|e| err(e.to_string()))?;
        endpoint.set_default_client_config(cfg);

        let conn = endpoint
            .connect(addr, server_name)
            .map_err(|e| err(e.to_string()))?
            .await
            .map_err(|e| err(e.to_string()))?;

        // Join: our first bidi stream carries the call id (+ the access token line on a
        // private relay); the server talks back in newline-framed JSON for the rest of
        // the call.
        let (mut ctrl_tx, ctrl_rx) = conn.open_bi().await.map_err(|e| err(e.to_string()))?;
        let mut join = call_id.as_bytes().to_vec();
        if let Some(token) = access_token.map(str::trim).filter(|t| !t.is_empty()) {
            join.extend_from_slice(token.as_bytes());
            join.push(b'\n');
        }
        ctrl_tx
            .write_all(&join)
            .await
            .map_err(|e| err(e.to_string()))?;

        let (ev_tx, events) = tokio::sync::mpsc::unbounded_channel();

        // ── Control pump: JSON lines → events; close reason `peer_left` → PeerLeft. ──
        {
            let ev_tx = ev_tx.clone();
            let conn = conn.clone();
            let mut ctrl_rx = ctrl_rx;
            tokio::spawn(async move {
                let mut line = Vec::new();
                let mut byte = [0u8; 1];
                loop {
                    match ctrl_rx.read_exact(&mut byte).await {
                        Ok(()) => {}
                        Err(_) => {
                            // Stream/connection gone. A room dissolved by the peer
                            // hanging up closes with reason "peer_left" — surface it
                            // as the event the engine expects, then end the session.
                            if let Some(quinn::ConnectionError::ApplicationClosed(ac)) =
                                conn.close_reason()
                            {
                                if ac.reason.as_ref() == b"peer_left" {
                                    let _ = ev_tx.send(CallWireEvent::PeerLeft);
                                }
                            }
                            let _ = ev_tx.send(CallWireEvent::Closed);
                            return;
                        }
                    }
                    if byte[0] != b'\n' {
                        line.push(byte[0]);
                        continue;
                    }
                    let v: serde_json::Value = match serde_json::from_slice(&line) {
                        Ok(v) => v,
                        Err(_) => {
                            line.clear();
                            continue;
                        }
                    };
                    line.clear();
                    let ev = match v["type"].as_str() {
                        Some("joined") => Some(CallWireEvent::Joined {
                            peers: v["peers"].as_u64().unwrap_or(1) as u8,
                            media: v["media"].as_u64().unwrap_or(1) as u8,
                        }),
                        Some("peer_joined") => Some(CallWireEvent::PeerJoined),
                        Some("peer_left") => Some(CallWireEvent::PeerLeft),
                        _ => None,
                    };
                    if let Some(ev) = ev {
                        if ev_tx.send(ev).is_err() {
                            return;
                        }
                    }
                }
            });
        }

        // ── Datagram pump: each datagram is one loss-tolerant media frame. ──
        {
            let ev_tx = ev_tx.clone();
            let conn = conn.clone();
            tokio::spawn(async move {
                while let Ok(b) = conn.read_datagram().await {
                    if ev_tx.send(CallWireEvent::Frame(b.to_vec())).is_err() {
                        return;
                    }
                }
            });
        }

        // ── Stream pump: each incoming uni stream is one reliable cell group. ──
        //
        // Drained one at a time, in the order the streams were accepted, because that is
        // the order the frames were encoded in. Reading each group in its own task instead
        // let a small frame overtake a large one — a keyframe is many times the size of the
        // P-frames around it — and a decoder handed frames out of order loses its reference
        // chain, blanks, and asks for another keyframe, which is itself large. The result
        // was video that stuttered worst exactly when it was busiest.
        //
        // Sequential draining cannot delay voice: that lives in the datagram pump above,
        // in its own task, by design. The only thing it could delay is later video, and the
        // timeout bounds that — a group that stops arriving costs one frame, not the call's
        // video, whatever the relay on the other end is doing.
        {
            let ev_tx = ev_tx.clone();
            let conn = conn.clone();
            tokio::spawn(async move {
                while let Ok(mut s) = conn.accept_uni().await {
                    let mut group = Vec::new();
                    let whole = loop {
                        let chunk =
                            tokio::time::timeout(GROUP_IDLE_TIMEOUT, s.read_chunk(64 * 1024, true));
                        match chunk.await {
                            Ok(Ok(Some(chunk)))
                                if group.len() + chunk.bytes.len() <= MAX_STREAM_GROUP_BYTES =>
                            {
                                group.extend_from_slice(&chunk.bytes);
                            }
                            Ok(Ok(None)) => break true,
                            _ => break false,
                        }
                    };
                    if !whole {
                        continue; // truncated, oversized or stalled — drop this frame only
                    }
                    let Some(cells) = parse_cells(&group) else {
                        continue; // malformed — drop the group, not the call
                    };
                    for cell in cells {
                        if ev_tx.send(CallWireEvent::Frame(cell)).is_err() {
                            return;
                        }
                    }
                }
            });
        }

        let mut media = QuicMedia {
            conn,
            last_path: std::cell::Cell::new((0, 0)),
            bad_windows: std::cell::Cell::new(0),
            events,
            endpoint,
            pending: None,
            acked: (
                std::time::Duration::ZERO,
                tokio::time::Instant::now(),
                tokio::time::Instant::now() + ACK_LOOK_EVERY,
            ),
        };
        // Writing the join is not joining. `write_all` returns when the bytes are handed to
        // the stream, so this used to report success the instant the request left — and if
        // the relay then refused it, or never processed it, the caller sat in a room it had
        // never been admitted to, waiting for a peer that was never paired with it.
        //
        // Measured 2026-08-01: the caller's log said "room joined" while the relay logged no
        // join for that room at all, and the callee — on the WebSocket path, which had
        // already been gated — was alone with `peers=1` and gave up twenty seconds later.
        // The WebSocket fix could not help, because this side never went near it.
        let ack = tokio::time::timeout(JOIN_ACK_TIMEOUT, async {
            loop {
                match media.events.recv().await {
                    Some(joined @ CallWireEvent::Joined { .. }) => return Some(joined),
                    // The control stream ended, or the connection went, before we were let
                    // in: a refusal, seen from here.
                    Some(CallWireEvent::Closed) | None => return None,
                    // Anything else this early is not ours to interpret; keep waiting.
                    Some(_) => continue,
                }
            }
        })
        .await;
        // Give the seat back before failing.
        //
        // The join has already been WRITTEN by this point, so the relay has counted this
        // member — and a room holds exactly two. Simply returning `None` here drops the
        // connection and lets the caller fall back to WebSocket, but quinn's close is not
        // instant and the relay still reads the member as open: the fallback's join then
        // arrives at a room that is "already full" of this very client's ghost. Observed
        // 2026-08-01 on the relay, four joins to one room inside a single second:
        //
        //   join: … newcomer sees peers=1
        //   join: … newcomer sees peers=2
        //   join REFUSED: already full
        //   join REFUSED: already full
        //
        // Before the join gates existed that refusal was silent, and the client sat alone in
        // a room it had never been let into — which is the whole of the original hang.
        let ack = match ack {
            Ok(Some(joined)) => joined,
            Ok(None) => {
                media.close_with(b"join-not-confirmed");
                return Err(err(
                    "the relay closed the call connection without admitting it".into(),
                ));
            }
            Err(_) => {
                media.close_with(b"join-timeout");
                return Err(err("the relay never confirmed the call room join".into()));
            }
        };
        // Kept, not consumed: the session needs the `peers` count to know whether the peer is
        // already in the room.
        media.pending = Some(ack);
        Ok(media)
    }

    /// Loss-tolerant send (voice / screen audio). Dropped frames are fine; a dead
    /// connection is not — that's the only error surfaced.
    pub(crate) fn send_lossy(&self, frame: Vec<u8>) -> Result<()> {
        send_datagram(&self.conn, frame)
    }

    /// A send-only handle for the reliable path, cheap to clone.
    ///
    /// Reliable sends may block — on congestion, on a retransmit, on the peer's
    /// stream-concurrency limit — so they must not run on the task that owns the voice
    /// cadence. Cloning the connection is how they get their own; a `quinn::Connection`
    /// is a handle, and its send calls take `&self`.
    pub(crate) fn cells(&self) -> QuicCells {
        QuicCells {
            conn: self.conn.clone(),
        }
    }

    /// What QUIC itself thinks happened on this path, for the periodic call diagnostic.
    ///
    /// `send_datagram` returning `Ok` means "queued", not "sent" — so our own frame
    /// counter cannot tell a wire that dropped audio from a transport that never put it
    /// on the wire. These are the numbers that can: `dgram` is datagram frames quinn
    /// actually transmitted, and if it trails the frames handed over, the loss is in
    /// here. `lost`/`cong` and a collapsed `cwnd` say the path is the reason.
    pub(crate) fn stats(&self) -> String {
        let s = self.conn.stats();
        let (prev_sent, prev_lost) = self
            .last_path
            .replace((s.path.sent_packets, s.path.lost_packets));
        let sent = s.path.sent_packets.saturating_sub(prev_sent);
        let lost = s.path.lost_packets.saturating_sub(prev_lost);
        // Loss over *this* window, which is the number that decides anything. A lifetime
        // total keeps climbing after a path recovers and reads the same as one that never
        // did.
        let pct = lost.saturating_mul(100).checked_div(sent).unwrap_or(0);

        let demoted = if pct >= LOSS_DEMOTE_RATIO {
            let n = self.bad_windows.get() + 1;
            self.bad_windows.set(n);
            // Catastrophic loss demotes on the spot. Waiting out a second window is a
            // reasonable caution at 15 %; at 60 % it just means a call short enough to
            // end first never records what it learned, and the next one starts over on
            // the same dead path.
            let now = n == LOSS_DEMOTE_WINDOWS || pct >= LOSS_DEMOTE_NOW;
            if now && !quic_media_demoted() {
                demote_quic_media();
                true
            } else {
                false
            }
        } else {
            self.bad_windows.set(0);
            false
        };

        format!(
            "quic: dgram tx {} rx {} | udp tx {} rx {} | this window: {lost}/{sent} \
             packets lost ({pct} %) | {} congestion event(s) total | cwnd {} B, rtt {} ms{}",
            s.frame_tx.datagram,
            s.frame_rx.datagram,
            s.udp_tx.datagrams,
            s.udp_rx.datagrams,
            s.path.congestion_events,
            s.path.cwnd,
            s.path.rtt.as_millis(),
            if demoted {
                " — UDP is unusable here; later calls will use the WebSocket path"
            } else {
                ""
            },
        )
    }

    /// Next room/media event. Cancel-safe (pumps own the sockets).
    pub(crate) async fn next_event(&mut self) -> CallWireEvent {
        if let Some(pending) = self.pending.take() {
            return pending;
        }
        loop {
            // (The next look is kept in `self`, so a future dropped by the caller's `select!`
            // loses nothing and postpones nothing.)
            tokio::select! {
                ev = self.events.recv() => return ev.unwrap_or(CallWireEvent::Closed),
                _ = tokio::time::sleep_until(self.acked.2) => {
                    let now = tokio::time::Instant::now();
                    self.acked.2 = now + ACK_LOOK_EVERY;
                    let rtt = self.conn.rtt();
                    if rtt != self.acked.0 {
                        self.acked = (rtt, now, self.acked.2);
                    } else if now.duration_since(self.acked.1) >= UPLINK_DEAD {
                        return CallWireEvent::Closed; // see [`UPLINK_DEAD`]
                    }
                }
            }
        }
    }

    /// Leave: close the connection, and keep the endpoint up for up to a second so that the
    /// close is actually sent.
    ///
    /// It used to be dropped with the call, straight after `close()`: the CONNECTION_CLOSE
    /// never left, and the relay learned of the leave only from its idle timeout — and
    /// the peer, through it, only then. Measured with one direction of a path dead
    /// (`tests/call_liveness`): the end that noticed first closed at 8 s, and the other end,
    /// which could have been told at once, went on until its own watchdog, 14 s in.
    pub(crate) fn close(self) {
        self.close_with(b"bye");
    }

    fn close_with(self, reason: &[u8]) {
        self.conn.close(0u32.into(), reason);
        let endpoint = self.endpoint;
        tokio::spawn(async move {
            let _ =
                tokio::time::timeout(std::time::Duration::from_secs(1), endpoint.wait_idle()).await;
        });
    }
}
