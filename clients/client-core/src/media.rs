//! Media v2: camera video, screen sharing, and screen audio on top of the voice-call
//! engine — same blind relay room, same E2E posture, extra tracks.
//!
//! Design (what changed vs. [`crate::call`] and why):
//!
//! * **One room, multiplexed tracks.** Video does not get its own relay room (a second
//!   room would give the relay a linkable "this call has video" record and a second
//!   join event to correlate). Instead every wire frame carries a track id; voice keeps
//!   the exact v1 format so a v2 client interoperates with a v1 peer bit-for-bit.
//! * **Wire compatibility by construction.** A v1 voice frame is `seq(8) || ct` and its
//!   first byte is the high byte of a u64 sequence counter — zero for the next ~45
//!   million years of 20 ms frames. v2 cells start with a nonzero track byte
//!   (1/2/3/15), so the two framings cannot collide and no version handshake is needed
//!   on the media socket itself. A v1 peer that somehow receives a v2 cell drops it as
//!   an unauthenticated frame; nothing breaks.
//! * **Per-track, per-direction keys.** Each track direction gets its own AEAD key from
//!   HKDF over the same per-call root key (`sona-call-v2 <dir> track <id>`), so nonces
//!   are counters with no cross-track collision surface, and each track's sequence is
//!   independently replay-checked. Voice stays under the v1 labels — untouched.
//! * **Padded cells, honest threat model.** Video is bursty by nature (keyframes).
//!   Every cell's plaintext is padded to a 1 KiB multiple (max 16 KiB; larger encoded
//!   frames fragment), the encoder runs CBR-ish with periodic-IDR only, and screen
//!   audio/control ride constant-size cells — but unlike voice, video's *rate* still
//!   varies with motion, and track on/off is visible to the relay as a bandwidth
//!   change. We do not pretend otherwise: the relay learns "call with video-ish
//!   bandwidth", never content. Voice retains its perfectly constant cadence.
//! * **Negotiated, three ways.** Video tracks are enabled only when (a) the peer
//!   advertised the `media2` capability inside the ratchet-encrypted offer/answer,
//!   and (b) the relay's `joined` message reports `media >= 2` (an old relay closes
//!   connections on video-sized frames — better to degrade to voice than drop calls).
//! * **Latency discipline.** Encoding is skipped — never queued — when the socket is
//!   backlogged (drop-before-encode keeps the H.264 reference chain intact), capture
//!   sources hand over only their freshest frame, and decode runs off the socket task
//!   so a slow decode can't stall voice.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;

use chacha20poly1305::{
    aead::{Aead, KeyInit},
    XChaCha20Poly1305, XNonce,
};
use hkdf::Hkdf;
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use zeroize::{Zeroize, Zeroizing};

use crate::call::{
    codec, AudioIo, CallKeys, CallMedia, CallWireEvent, SAMPLES_PER_FRAME, SAMPLE_RATE, WIRE_FRAME,
};
use crate::{ClientError, Result};

mod decode;
mod encode;
pub mod fan;
pub mod group;
mod offload;
pub(crate) mod pad;
pub(crate) mod playout;
pub mod qp;
pub mod scale;
mod send;
pub mod sharerx;
pub(crate) mod stamp;
pub mod uplink;

use decode::DecodeMsg;
use send::{Outbound, Pacing};

/// Capability string advertised in v2 call offers/answer claims by clients that can
/// run this module. Absent (old client) ⇒ the call runs voice-only, v1 wire format.
pub const MEDIA2_CAP: &str = "media2";

/// Capability string advertised by clients that hold a dropped call for the long resume
/// window and re-dial through it (re-offering until the window closes, rather than once).
/// A peer without it gives up on a resume after about fifteen seconds of its own, so the
/// shell waits for it only as long as that can still come to anything.
pub const RESUME2_CAP: &str = "resume2";

/// The caps this client advertises when offering/answering a call.
pub fn local_caps() -> Vec<String> {
    vec![MEDIA2_CAP.to_string(), RESUME2_CAP.to_string()]
}

/// Did the peer advertise [`RESUME2_CAP`]?
pub fn peer_holds_resumes(caps: &[String]) -> bool {
    caps.iter().any(|c| c == RESUME2_CAP)
}

/// Did the peer advertise media v2?
pub fn peer_supports_media2(caps: &[String]) -> bool {
    caps.iter().any(|c| c == MEDIA2_CAP)
}

// ── Tracks ──────────────────────────────────────────────────────────────────────────

/// Media tracks multiplexed over one call room. Voice is implicit track 0 (v1 wire
/// format, no track byte). Byte values are on the wire — never renumber.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum Track {
    /// Camera video (H.264, camera-tuned realtime encoder).
    Camera = 1,
    /// Screen-share video (H.264, screen-content realtime encoder).
    Screen = 2,
    /// Screen-share audio (Opus stereo, CBR — system sound, not the mic).
    ScreenAudio = 3,
    /// In-band control: track on/off, keyframe requests. Sealed like everything else.
    Control = 15,
}

impl Track {
    pub fn from_byte(b: u8) -> Option<Track> {
        match b {
            1 => Some(Track::Camera),
            2 => Some(Track::Screen),
            3 => Some(Track::ScreenAudio),
            15 => Some(Track::Control),
            _ => None,
        }
    }
}

/// What kind of frame arrived on the call socket.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WireClass {
    /// A v1 voice frame (open with [`CallKeys`]).
    VoiceV1,
    /// A v2 media cell for this track (open with [`TrackOpen`]).
    Cell(Track),
}

/// Classify a raw relay frame. `None` = not ours (drop it; the relay is untrusted).
pub fn classify(frame: &[u8]) -> Option<WireClass> {
    let first = *frame.first()?;
    if frame.len() == WIRE_FRAME && first == 0 {
        return Some(WireClass::VoiceV1);
    }
    Track::from_byte(first).map(WireClass::Cell)
}

// ── Cells: sealed, padded, fragmenting wire units ──────────────────────────────────

/// How long a call may have both parties in the room and still no voice frame that opens
/// before it is given up on (E-7).
///
/// Generous by an order of magnitude: with the room up and the keys agreeing, the first
/// frame opens within a frame interval. This is not a "poor network" threshold — a lossy
/// link still lands frames, and the ones that arrive still open — it is the threshold for
/// "these two endpoints cannot talk to each other at all", which is what a `caller`-flag
/// disagreement produces, in both directions, permanently.
pub const VOICE_SILENCE_GIVEUP: std::time::Duration = std::time::Duration::from_secs(10);

/// How long a session waits for the **peer to join the room at all** before giving up.
///
/// [`VOICE_SILENCE_GIVEUP`] only starts counting once the peer has joined, so it says nothing
/// about a peer that never arrives — and nothing else bounded that wait. A call whose room
/// never assembles therefore hung indefinitely: both ends held a live call, the callee sat on
/// "establishing secure connection…" with no timeout at all, and the only thing that ever
/// ended it was the signal TTL minutes later. Measured 2026-08-01, on the fifth call of a run
/// with a minute between each, so not a teardown race.
///
/// Bounded well inside the ring timeout, because by the time this expires the answer has
/// already happened and the user is looking at a call that is going nowhere. That holds for
/// a session started by an answer. A caller's starts as its offers go out, while the callee
/// may answer for the whole ring: the shell gives that one the ring to wait in
/// ([`CallMedia::set_join_giveup`]), as it gives a resume its window.
pub const PEER_JOIN_GIVEUP: std::time::Duration = std::time::Duration::from_secs(20);

/// How long a call that has been heard may then hear **nothing at all** from the peer
/// before its path is taken for dead and the session ends (the shell then resumes the
/// call). See [`crate::callmedia`]'s module docs, "Liveness".
///
/// A healthy call never goes this quiet: voice goes out every 20 ms whether the peer is
/// talking, silent or muted (encoded silence, CBR — never nothing), so this is not a quiet
/// call. Before it, a path that died silently was noticed only by quinn's 30 s idle timeout
/// on QUIC and never on WebSocket, with the peer's last frame on screen all the while.
/// Measured against links with 10 % datagram loss and 300 ms stalls every two seconds, the
/// longest wait between two voice frames stays far below this (`tests/call_liveness_lossy`).
pub const PEER_SILENCE_DROP: std::time::Duration = std::time::Duration::from_secs(8);

/// Cell plaintexts are padded to a multiple of this (coarse size hiding).
pub const CELL_QUANTUM: usize = 1024;
/// Largest single cell plaintext; bigger messages fragment across cells.
pub const MAX_CELL_PLAINTEXT: usize = 16 * 1024;
/// Cell plaintext header: `more(1) || chunk_len(4, BE)`.
const CELL_HEADER: usize = 5;
/// Largest wire cell: `track(1) || seq(8) || ct(plaintext + 16 tag)`. The relay's
/// per-frame cap must admit this.
pub const MAX_WIRE_CELL: usize = 1 + 8 + MAX_CELL_PLAINTEXT + 16;
/// Reassembly bound: no encoded media message may exceed this (a hostile relay must
/// not be able to balloon our memory by never sending a final fragment).
pub const MAX_MEDIA_MESSAGE: usize = 256 * 1024;
/// Fixed plaintext size for control cells (tiny JSON, constant on the wire).
pub const CONTROL_PLAINTEXT: usize = 128;
/// Fixed plaintext size for screen-audio cells (Opus stereo CBR fits with headroom).
pub const SCREEN_AUDIO_PLAINTEXT: usize = 256;

/// Round a plaintext length up to the cell padding grid.
fn bucket(n: usize) -> usize {
    n.div_ceil(CELL_QUANTUM) * CELL_QUANTUM
}

fn derive_track_key(key_b64: &str, caller_to_callee: bool, track: Track) -> Result<[u8; 32]> {
    use base64::{engine::general_purpose::STANDARD_NO_PAD, Engine as _};
    let raw = Zeroizing::new(
        STANDARD_NO_PAD
            .decode(key_b64)
            .map_err(|_| ClientError::Crypto("bad call key".into()))?,
    );
    if raw.len() != 32 {
        return Err(ClientError::Crypto("bad call key length".into()));
    }
    let hk = Hkdf::<Sha256>::new(None, &raw);
    let mut info = Vec::with_capacity(48);
    info.extend_from_slice(b"sona-call-v2 ");
    info.extend_from_slice(if caller_to_callee {
        b"caller->callee"
    } else {
        b"callee->caller"
    });
    info.extend_from_slice(b" track ");
    info.push(track as u8);
    let mut key = [0u8; 32];
    hk.expand(&info, &mut key)
        .map_err(|e| ClientError::Crypto(e.to_string()))?;
    Ok(key)
}

/// XChaCha20 nonce for a cell: track byte, zeros, then the counter (big-endian). Keys
/// are per track+direction, so counters can never collide across tracks anyway; the
/// track byte in the nonce (and AAD) is belt-and-suspenders.
fn cell_nonce(track: Track, seq: u64) -> [u8; 24] {
    let mut n = [0u8; 24];
    n[0] = track as u8;
    n[16..].copy_from_slice(&seq.to_be_bytes());
    n
}

/// Sealing half of one track direction. Zeroized on drop.
pub struct TrackSeal {
    key: [u8; 32],
    track: Track,
    next_seq: u64,
}

impl Drop for TrackSeal {
    fn drop(&mut self) {
        self.key.zeroize();
    }
}

impl TrackSeal {
    /// `caller: true` on the side that minted the offer (we seal caller→callee).
    pub fn derive(key_b64: &str, caller: bool, track: Track) -> Result<TrackSeal> {
        Ok(TrackSeal {
            key: derive_track_key(key_b64, caller, track)?,
            track,
            next_seq: 0,
        })
    }

    fn seal_one(&mut self, more: bool, chunk: &[u8], padded_plaintext: usize) -> Result<Vec<u8>> {
        debug_assert!(CELL_HEADER + chunk.len() <= padded_plaintext);
        let seq = self.next_seq;
        self.next_seq += 1;
        let mut plain = Zeroizing::new(vec![0u8; padded_plaintext]);
        plain[0] = more as u8;
        plain[1..5].copy_from_slice(&(chunk.len() as u32).to_be_bytes());
        plain[5..5 + chunk.len()].copy_from_slice(chunk);

        let mut wire = Vec::with_capacity(1 + 8 + padded_plaintext + 16);
        wire.push(self.track as u8);
        wire.extend_from_slice(&seq.to_be_bytes());
        let cipher = XChaCha20Poly1305::new((&self.key).into());
        let ct = cipher
            .encrypt(
                XNonce::from_slice(&cell_nonce(self.track, seq)),
                chacha20poly1305::aead::Payload {
                    msg: &plain,
                    aad: &wire[..9], // track byte + sequence
                },
            )
            .map_err(|_| ClientError::Crypto("seal failed".into()))?;
        wire.extend_from_slice(&ct);
        Ok(wire)
    }

    /// The sequence number the next cell will be sealed under. A frame sealed now
    /// occupies `next_seq()..` up to whatever this reads afterwards, which is how the
    /// uplink controller matches the peer's acknowledgements to frames.
    pub fn next_seq(&self) -> u64 {
        self.next_seq
    }

    /// Seal one encoded media message into 1..n cells, each padded to the 1 KiB grid.
    pub fn seal_cells(&mut self, data: &[u8]) -> Result<Vec<Vec<u8>>> {
        self.seal_cells_sized(data, MAX_CELL_PLAINTEXT)
    }

    /// As [`TrackSeal::seal_cells`], cutting the message into cells of at most
    /// `max_plaintext` bytes of plaintext each (clamped to what a cell can be).
    ///
    /// The receiver reassembles whatever sizes arrive, so this is the sender's choice
    /// alone — and small cells, released at a pace (see [`uplink`]), are what let a
    /// voice frame go out *between* the pieces of a video frame instead of after all of
    /// it, and let the far end say how much of a large frame has arrived so far.
    pub fn seal_cells_sized(&mut self, data: &[u8], max_plaintext: usize) -> Result<Vec<Vec<u8>>> {
        if data.is_empty() || data.len() > MAX_MEDIA_MESSAGE {
            return Err(ClientError::Crypto("media message size".into()));
        }
        let max_chunk = max_plaintext.clamp(CELL_QUANTUM, MAX_CELL_PLAINTEXT) - CELL_HEADER;
        let mut cells = Vec::with_capacity(data.len().div_ceil(max_chunk));
        let mut chunks = data.chunks(max_chunk).peekable();
        while let Some(chunk) = chunks.next() {
            let more = chunks.peek().is_some();
            cells.push(self.seal_one(more, chunk, bucket(CELL_HEADER + chunk.len()))?);
        }
        Ok(cells)
    }

    /// Seal a small message into a single cell with an exact (constant) plaintext size.
    /// Used for control and screen-audio cells so their wire size never varies.
    pub fn seal_padded(&mut self, data: &[u8], padded_plaintext: usize) -> Result<Vec<u8>> {
        if CELL_HEADER + data.len() > padded_plaintext {
            return Err(ClientError::Crypto("cell payload too large".into()));
        }
        self.seal_one(false, data, padded_plaintext)
    }
}

/// Opening half of one track direction: authenticates, replay-checks, reassembles
/// fragments. Zeroized on drop.
pub struct TrackOpen {
    key: [u8; 32],
    track: Track,
    last_seq: Option<u64>,
    /// `Some` on a track whose cells may arrive in any order: which of the
    /// [`crate::call::REPLAY_WINDOW`] sequences below `last_seq` have been accepted
    /// (bit *i* is `last_seq - 1 - i`). `None` on a track that requires order.
    seen: Option<u64>,
    partial: Vec<u8>,
}

impl Drop for TrackOpen {
    fn drop(&mut self) {
        self.key.zeroize();
    }
}

impl TrackOpen {
    /// `caller: true` on the side that minted the offer (we open callee→caller).
    pub fn derive(key_b64: &str, caller: bool, track: Track) -> Result<TrackOpen> {
        Ok(TrackOpen {
            key: derive_track_key(key_b64, !caller, track)?,
            track,
            last_seq: None,
            seen: None,
            partial: Vec::new(),
        })
    }

    /// As [`TrackOpen::derive`], for a track of **single-cell messages that need not
    /// arrive in order** — in practice, the control track.
    ///
    /// The ordinary opener refuses any cell whose sequence is not above the last one it
    /// accepted. That is right for video, whose cells are fragments of a frame and are
    /// meaningless out of order. For control it was a quiet way to lose messages: each
    /// control cell travels as its own reliable group, the relay forwards a group
    /// toward a QUIC member from a freshly spawned task, and two tasks spawned
    /// back to back are not obliged to run in that order. When they do not, the later
    /// cell arrives first, raises the mark, and the earlier one — delivered intact, a
    /// moment late — is thrown away as a "replay". That is the `TrackOff` that
    /// "does not always arrive" and left a stopped share frozen on the far screen.
    ///
    /// So here the rule is the one voice already uses (RFC 3711 / RFC 4303): each
    /// sequence is accepted **at most once**, anything within the window behind the mark
    /// that has not been seen is accepted, and order is not what enforces either.
    pub fn derive_unordered(key_b64: &str, caller: bool, track: Track) -> Result<TrackOpen> {
        let mut open = TrackOpen::derive(key_b64, caller, track)?;
        open.seen = Some(0);
        Ok(open)
    }

    /// The highest cell sequence opened so far — what a [`ControlMsg::VideoAck`] reports.
    pub fn last_seq(&self) -> Option<u64> {
        self.last_seq
    }

    /// Open one wire cell. `Ok(Some(msg))` when a complete message is reassembled,
    /// `Ok(None)` for a middle fragment. Errors are non-fatal to the call: the relay is
    /// untrusted, so a bad cell is dropped and any half-built message is discarded.
    pub fn open_cell(&mut self, wire: &[u8]) -> Result<Option<Vec<u8>>> {
        if wire.len() < 1 + 8 + CELL_HEADER + 16
            || wire.len() > MAX_WIRE_CELL
            || wire[0] != self.track as u8
        {
            self.partial.clear();
            return Err(ClientError::Crypto("bad cell".into()));
        }
        let seq = u64::from_be_bytes(wire[1..9].try_into().expect("8 bytes"));
        // Video requires order — its cells are fragments reassembled across
        // `self.partial` — so there the rule is a high-water mark. A track opened with
        // [`TrackOpen::derive_unordered`] (control) gets the sliding window voice uses.
        //
        // **Screen-audio** cells are single, ride datagrams, and would be correct under
        // the window too; they are still on the high-water mark, so a reordered datagram
        // costs them 20 ms. Deliberately left: accepting late audio frames changes what
        // the Opus decoder is fed and wants a test round with a live share behind it.
        if let Some(last) = self.last_seq.filter(|last| seq <= *last) {
            let back = last - seq;
            // In order: anything not ahead of the mark is refused. Unordered: refused
            // only if it is the mark itself, already accepted, or too old to tell.
            let fresh = self.seen.is_some_and(|seen| {
                back != 0 && back < crate::call::REPLAY_WINDOW && seen & (1 << (back - 1)) == 0
            });
            if !fresh {
                self.partial.clear();
                return Err(ClientError::Crypto("replayed media cell".into()));
            }
        }
        let cipher = XChaCha20Poly1305::new((&self.key).into());
        let plain = Zeroizing::new(
            cipher
                .decrypt(
                    XNonce::from_slice(&cell_nonce(self.track, seq)),
                    chacha20poly1305::aead::Payload {
                        msg: &wire[9..],
                        aad: &wire[..9],
                    },
                )
                .map_err(|_| {
                    self.partial.clear();
                    ClientError::Crypto("cell authentication failed".into())
                })?,
        );
        // Cells of an ordered track are numbered consecutively, so a gap means cells
        // that will never come — skipped past by this end's own backlog rule, or
        // abandoned by a sender whose link collapsed under the frame. Whatever was
        // being assembled is missing its end; joining the next frame onto it would hand
        // the decoder something that was never sent.
        if self.seen.is_none() && self.last_seq.is_some_and(|last| seq != last + 1) {
            self.partial.clear();
        }
        self.mark_seen(seq);
        let more = match plain[0] {
            0 => false,
            1 => true,
            _ => {
                self.partial.clear();
                return Err(ClientError::Crypto("bad cell header".into()));
            }
        };
        let len = u32::from_be_bytes(plain[1..5].try_into().expect("4 bytes")) as usize;
        if CELL_HEADER + len > plain.len() || self.partial.len() + len > MAX_MEDIA_MESSAGE {
            self.partial.clear();
            return Err(ClientError::Crypto("bad cell length".into()));
        }
        // An unordered track carries whole messages only: a fragment has no meaning
        // without its neighbours in order, so it is refused rather than reassembled
        // into something that was never sent.
        if self.seen.is_some() {
            self.partial.clear();
            if more {
                return Err(ClientError::Crypto("fragment on an unordered track".into()));
            }
            return Ok(Some(plain[5..5 + len].to_vec()));
        }
        self.partial.extend_from_slice(&plain[5..5 + len]);
        if more {
            return Ok(None);
        }
        Ok(Some(std::mem::take(&mut self.partial)))
    }

    /// Record `seq` as accepted. On an unordered track this slides the window; the
    /// arithmetic is [`crate::call::CallKeys`]', for the same reasons.
    fn mark_seen(&mut self, seq: u64) {
        let Some(seen) = self.seen.as_mut() else {
            self.last_seq = Some(seq);
            return;
        };
        match self.last_seq {
            Some(last) if seq > last => {
                let jump = seq - last;
                *seen = if jump >= crate::call::REPLAY_WINDOW {
                    0
                } else {
                    (*seen << jump) | (1 << (jump - 1))
                };
                self.last_seq = Some(seq);
            }
            Some(last) => *seen |= 1 << (last - seq - 1),
            None => self.last_seq = Some(seq),
        }
    }
}

// ── In-band control ─────────────────────────────────────────────────────────────────

/// Control messages on [`Track::Control`]. Sealed and replay-checked like media; the
/// relay sees only a constant-size cell.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum ControlMsg {
    /// The sender started streaming this track.
    TrackOn {
        track: u8,
    },
    /// The sender stopped this track (peer hides the tile / resets its decoder).
    TrackOff {
        track: u8,
    },
    /// Ask the sender to force an IDR on this track (our decoder lost sync).
    KeyframeReq {
        track: u8,
    },
    /// "Do you acknowledge video, and how far away are you?" — answered with a
    /// [`ControlMsg::ProbeAck`] carrying the same number.
    ///
    /// Two questions in one cell. A client from before video acknowledgements existed
    /// does not know this message and drops it, so *no answer* is the answer "treat me
    /// as you always did"; and the time an answer takes is the round trip on this path
    /// with nothing queued in front of it, which is the baseline every later
    /// acknowledgement is judged against (see [`uplink`]).
    Probe {
        n: u32,
    },
    ProbeAck {
        n: u32,
    },
    /// What this end has measured of the sender's video and voice: [`uplink::Report`],
    /// field for field (see there for what each is). The one thing a sender on a
    /// reliable transport never had is knowledge of what has actually arrived — and
    /// without it the only sign that a link is too small is the transport refusing
    /// more, which both transports do only after megabytes: at a slow link's rate, many
    /// seconds of video already in the past.
    ///
    /// Short names on the wire: a control cell has 123 bytes for all of it.
    #[serde(rename = "va")]
    VideoAck {
        #[serde(rename = "k")]
        track: u8,
        #[serde(rename = "s", default, skip_serializing_if = "Option::is_none")]
        seq: Option<u64>,
        #[serde(rename = "h", default, skip_serializing_if = "is_zero")]
        held_ms: u32,
        #[serde(rename = "v")]
        voice: u32,
        #[serde(rename = "l", default, skip_serializing_if = "Option::is_none")]
        lo: Option<i32>,
        #[serde(rename = "g", default, skip_serializing_if = "is_zero")]
        gap_ms: u32,
        #[serde(rename = "q", default, skip_serializing_if = "is_zero")]
        decode_queue: u32,
    },
    /// Group calls only: what this viewer asks the sharer to send it of `track` — `l` is
    /// [`Layer`](crate::groupshare::api::Layer) numbered 0 nothing, 1 the thumbnail, 2
    /// the full stream (`group::control`). The sharer applies one only if its control
    /// sequence is above the last `want` it applied for that track on this leg.
    ///
    /// Sent only through `group::control`, which refuses any peer that has not shown
    /// `gshare1`: a 1:1 call and a group leg to an older member never carry one. An
    /// older client cannot read it and drops it, as it drops any control message it
    /// does not know; a 1:1 session ignores one.
    Want {
        #[serde(rename = "k")]
        track: u8,
        #[serde(rename = "l", with = "group::control::layer_wire")]
        layer: crate::groupshare::api::Layer,
    },
    /// Group calls only: what the sharer is sending this viewer of `track` (`l` as in
    /// [`ControlMsg::Want`]); `r`: the thumbnail although the viewer asked for the full
    /// stream — the sharer's uplink holds it there. Applied in control-sequence order,
    /// like `want`; sent through the same gate.
    Serving {
        #[serde(rename = "k")]
        track: u8,
        #[serde(rename = "l", with = "group::control::layer_wire")]
        layer: crate::groupshare::api::Layer,
        #[serde(rename = "r", default, skip_serializing_if = "is_false")]
        reduced: bool,
    },
}

fn is_zero(v: &u32) -> bool {
    *v == 0
}

fn is_false(v: &bool) -> bool {
    !*v
}

impl ControlMsg {
    pub fn seal(&self, seal: &mut TrackSeal) -> Result<Vec<u8>> {
        let json = serde_json::to_vec(self).map_err(|e| ClientError::Crypto(e.to_string()))?;
        seal.seal_padded(&json, CONTROL_PLAINTEXT)
    }

    pub fn open(open: &mut TrackOpen, wire: &[u8]) -> Result<ControlMsg> {
        let msg = open
            .open_cell(wire)?
            .ok_or_else(|| ClientError::Crypto("fragmented control cell".into()))?;
        serde_json::from_slice(&msg).map_err(|e| ClientError::Crypto(e.to_string()))
    }
}

// ── Video codec (openh264, realtime) ────────────────────────────────────────────────

/// Thin realtime-tuned wrapper over the `openh264` crate (safe Rust bindings over
/// Cisco's C++ encoder/decoder, vendored + built from source). H.264 baseline-ish,
/// zero frame lag, no B-frames — every encoded frame decodes immediately.
pub mod video {
    use openh264::decoder;
    use openh264::encoder::{
        self, BitRate, Complexity, EncoderConfig, FrameRate, IntraFramePeriod, RateControlMode,
        UsageType,
    };
    use openh264::formats::{YUVBuffer, YUVSource};
    use openh264::OpenH264API;

    /// One raw video frame, packed planar I420 (Y then U then V, even dimensions).
    #[derive(Clone)]
    pub struct Frame {
        pub width: usize,
        pub height: usize,
        pub i420: Vec<u8>,
    }

    impl Frame {
        /// Wellformedness: even dimensions, exact plane sizes, sane bounds.
        pub fn valid(&self) -> bool {
            self.width >= 16
                && self.height >= 16
                && self.width <= 4096
                && self.height <= 4096
                && self.width.is_multiple_of(2)
                && self.height.is_multiple_of(2)
                && self.i420.len() == self.width * self.height * 3 / 2
        }
    }

    /// What the encoder is looking at — picks the tuning profile.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Content {
        Camera,
        Screen,
    }

    /// Camera encode target: ~600 kb/s @ up to 30 fps (VGA-ish source).
    pub const CAMERA_BITRATE: u32 = 600_000;
    pub const CAMERA_MAX_FPS: f32 = 30.0;
    /// Screen encode target: ~3 Mb/s @ up to 20 fps.
    ///
    /// The original 1.5 Mb/s @ 15 fps was chosen for a shared text editor. What people
    /// actually share is motion — a game, a video, a scrolling page — and at that
    /// budget a 1080p source spends the whole frame on quantisation noise and still
    /// stutters. Motion reads as "laggy" long before resolution reads as "soft", so
    /// the rate and the frame rate both go up; the capture side caps resolution
    /// instead (`media_shell::SCREEN_MAX_W`).
    ///
    /// What a screen encoder opens at, and all an unsteered share is ever given: the
    /// ladder's [`super::uplink::SCREEN_UNSTEERED`], by name — the rungs above it are only
    /// ever climbed to.
    pub const SCREEN_BITRATE: u32 = super::uplink::SCREEN_UNSTEERED.bitrate;
    pub const SCREEN_MAX_FPS: f32 = super::uplink::SCREEN_UNSTEERED.fps;

    /// One H.264 encoder, whatever is actually doing the work.
    ///
    /// The software encoder below always exists; a platform may offer a hardware one
    /// through [`super::EncoderFactory`]. Everything downstream — the sealing, the
    /// cells, the wire — is identical either way: this trait hands back an Annex-B
    /// access unit and nothing above it knows or cares where it came from.
    pub trait H264Encode: Send {
        /// Encode one frame. An empty return means "the rate controller skipped this
        /// one, send nothing", which is not an error.
        fn encode(&mut self, frame: &Frame) -> Result<Vec<u8>, String>;
        /// Make the next encoded frame an IDR (the peer's decoder lost sync).
        fn force_keyframe(&mut self);
        /// Aim for `bitrate` bits per second at `fps` frames per second from here on.
        ///
        /// Called when the uplink controller changes rung (see [`super::uplink`]): the
        /// link has shown it carries less, or more, than the encoder was aiming at. An
        /// encoder that can change its target mid-stream should do so without a
        /// keyframe; one that cannot may restart itself, which costs one. The default
        /// ignores the request — the track is then steered by frame rate and the
        /// uplink gate alone, which is slower to settle but still bounded.
        fn set_rate(&mut self, _bitrate: u32, _fps: f32) {}
        /// Does a change of rate restart this encoder — a stall of a frame or several
        /// while it comes back up, and a keyframe? True of the hardware backends,
        /// which reopen rather than trust a driver to retarget mid-stream. The engine
        /// then asks for a new rate rarely (see `Leg::rate`) instead of at every rung.
        fn rate_change_restarts(&self) -> bool {
            false
        }
    }

    pub struct Encoder {
        inner: encoder::Encoder,
        content: Content,
        bitrate: u32,
        fps: f32,
        /// Size of the last frame encoded; `None` until the first one.
        dims: Option<(usize, usize)>,
    }

    impl H264Encode for Encoder {
        fn encode(&mut self, frame: &Frame) -> Result<Vec<u8>, String> {
            Encoder::encode(self, frame)
        }
        fn force_keyframe(&mut self) {
            Encoder::force_keyframe(self)
        }
        fn set_rate(&mut self, bitrate: u32, fps: f32) {
            Encoder::set_rate(self, bitrate, fps)
        }
    }

    impl Encoder {
        pub fn realtime(content: Content) -> Result<Encoder, String> {
            let (bitrate, fps) = match content {
                Content::Camera => (CAMERA_BITRATE, CAMERA_MAX_FPS),
                Content::Screen => (SCREEN_BITRATE, SCREEN_MAX_FPS),
            };
            Ok(Encoder {
                inner: Self::build(content, bitrate, fps)?,
                content,
                bitrate,
                fps,
                dims: None,
            })
        }

        fn build(content: Content, bitrate: u32, fps: f32) -> Result<encoder::Encoder, String> {
            let cfg = EncoderConfig::new()
                // The same usage type for a screen as for a camera, deliberately.
                // OpenH264's "screen content" mode holds every frame at one fixed
                // quantiser and meets its bitrate only by *skipping frames*: measured on
                // moving content at 1080p it sent 5 frames a second at 3 Mb/s, each of
                // them 70 kB, and no bitrate target changed the size of any of them —
                // which makes a ladder of bitrates a ladder of nothing. The ordinary
                // rate control trades sharpness for motion the way a share needs it
                // to: every frame is sent, blurrier while things move, and refined
                // back to sharp within a second of their stopping (48–49 dB on a page
                // of text at the upper rungs, against 41 in screen mode).
                .usage_type(UsageType::CameraVideoRealTime)
                .bitrate(BitRate::from_bps(bitrate))
                .max_frame_rate(FrameRate::from_hz(fps))
                .rate_control_mode(RateControlMode::Bitrate)
                // No periodic keyframes. A keyframe is the largest thing a link is ever
                // asked to carry — a second or more of a slow one — and the transport is
                // reliable: nothing is lost that a keyframe would repair. The peer asks
                // when its decoder needs one, and a track nobody reports on is sent one
                // on a timer by the session (`BLIND_KEYFRAME_EVERY`).
                .intra_frame_period(IntraFramePeriod::from_num_frames(0));
            let cfg = match content {
                Content::Camera => cfg.complexity(Complexity::Medium).num_threads(0),
                Content::Screen => cfg
                    // Screen frames are 4–9× the pixels of a camera frame at a
                    // comparable deadline. Low complexity buys back the encode time a
                    // full-screen share needs to hit its frame rate at all.
                    .complexity(Complexity::Low)
                    // Auto — one encode thread per core the machine has.
                    .num_threads(0)
                    // Coarse enough at the top that a busy screen fits a small rung
                    // without the encoder dropping frames to get there (that decision
                    // belongs to the sender, which knows what the link is doing), fine
                    // enough at the bottom that still text ends up sharp.
                    .qp(openh264::encoder::QpRange::new(18, 48))
                    .skip_frames(false)
                    // A window switch is a new scene, and would be made a keyframe —
                    // an unplanned one, at a size nothing budgeted for.
                    .scene_change_detect(false),
            };
            encoder::Encoder::with_api_config(OpenH264API::from_source(), cfg)
                .map_err(|e| e.to_string())
        }

        /// Change the target bitrate and frame rate, live where possible.
        ///
        /// OpenH264 takes both as options on a running encoder and applies them from the
        /// next frame with no keyframe — the same two calls WebRTC makes on every
        /// bandwidth estimate. The safe wrapper has no method for it (it only knows the
        /// rate it was constructed with), hence the raw API.
        ///
        /// If the encoder refuses, it is rebuilt at the new rate instead: that costs a
        /// keyframe, which is exactly what a narrowing link least wants, so it is the
        /// fallback and not the plan.
        pub fn set_rate(&mut self, bitrate: u32, fps: f32) {
            if bitrate == self.bitrate && fps == self.fps {
                return;
            }
            let rising = bitrate > self.bitrate;
            self.bitrate = bitrate;
            self.fps = fps;
            // Not initialised until the first frame: nothing live to change, and the
            // configuration it will initialise from is the one to replace.
            let live = self.dims.is_some() && self.apply_rate_live(rising);
            if !live {
                if let Ok(inner) = Self::build(self.content, bitrate, fps) {
                    self.inner = inner;
                    self.dims = None;
                }
            }
        }

        /// `true` if the running encoder accepted the new rate.
        fn apply_rate_live(&mut self, rising: bool) -> bool {
            use openh264_sys2::{
                SBitrateInfo, ENCODER_OPTION_BITRATE, ENCODER_OPTION_FRAME_RATE,
                ENCODER_OPTION_MAX_BITRATE, SPATIAL_LAYER_ALL,
            };
            let Ok(bps) = i32::try_from(self.bitrate) else {
                return false;
            };
            let mut target = SBitrateInfo {
                iLayer: SPATIAL_LAYER_ALL,
                iBitrate: bps,
            };
            let mut ceiling = SBitrateInfo {
                iLayer: SPATIAL_LAYER_ALL,
                iBitrate: bps,
            };
            let mut fps = self.fps;
            // SAFETY: each option is paired with the struct its documentation names —
            // `SBitrateInfo` for the two bitrates, a `float` for the frame rate — and all
            // three outlive the calls, which copy what they are given. The encoder is
            // initialised (the caller checked a frame has been encoded), which is the
            // precondition for `SetOption` on anything rate-related.
            unsafe {
                let raw = self.inner.raw_api();
                let max = |raw: &mut encoder::EncoderRawAPI, v: &mut SBitrateInfo| {
                    raw.set_option(ENCODER_OPTION_MAX_BITRATE, std::ptr::from_mut(v).cast())
                };
                let rate = |raw: &mut encoder::EncoderRawAPI, v: &mut SBitrateInfo| {
                    raw.set_option(ENCODER_OPTION_BITRATE, std::ptr::from_mut(v).cast())
                };
                // The target may never exceed the ceiling, so which goes first depends
                // on the direction of travel. Both are always attempted; a refusal of
                // either sends the caller to the rebuild.
                let codes = if rising {
                    [max(raw, &mut ceiling), rate(raw, &mut target)]
                } else {
                    [rate(raw, &mut target), max(raw, &mut ceiling)]
                };
                codes == [0, 0]
                    && raw.set_option(
                        ENCODER_OPTION_FRAME_RATE,
                        std::ptr::from_mut(&mut fps).cast(),
                    ) == 0
            }
        }

        /// Encode one frame; returns the Annex-B access unit (may be empty when the
        /// rate controller skips a frame — send nothing).
        ///
        /// A change of frame size rebuilds the encoder rather than letting the wrapped
        /// one re-initialise itself: its own re-initialisation starts from the rate it
        /// was *constructed* with, so a share that had been steered down to a slow link
        /// would open its new resolution with a keyframe sized for a fast one.
        pub fn encode(&mut self, frame: &Frame) -> Result<Vec<u8>, String> {
            if !frame.valid() {
                return Err("invalid frame".into());
            }
            let dims = (frame.width, frame.height);
            if self.dims.is_some_and(|d| d != dims) {
                self.inner = Self::build(self.content, self.bitrate, self.fps)?;
            }
            self.dims = Some(dims);
            let buf = YUVBuffer::from_vec(frame.i420.clone(), frame.width, frame.height);
            Ok(self.inner.encode(&buf).map_err(|e| e.to_string())?.to_vec())
        }

        /// Force the next encoded frame to be an IDR (peer decoder asked for sync).
        pub fn force_keyframe(&mut self) {
            self.inner.force_intra_frame();
        }
    }

    pub struct Decoder {
        inner: decoder::Decoder,
    }

    impl Decoder {
        pub fn new() -> Result<Decoder, String> {
            Ok(Decoder {
                inner: decoder::Decoder::new().map_err(|e| e.to_string())?,
            })
        }

        /// Decode one access unit. `Ok(None)` = no picture yet (e.g. bare SPS/PPS).
        pub fn decode(&mut self, packet: &[u8]) -> Result<Option<Frame>, String> {
            let Some(yuv) = self.inner.decode(packet).map_err(|e| e.to_string())? else {
                return Ok(None);
            };
            let (w, h) = yuv.dimensions();
            // Bound decoder-reported dimensions before allocating: the stream is only
            // peer-authenticated, so a malicious call peer could otherwise declare huge
            // dimensions to force an oversized allocation (memory amplification). Reuse the
            // same 4096 cap the encode side enforces via `Frame::valid` (L-4).
            if w == 0 || h == 0 || w > 4096 || h > 4096 || w % 2 != 0 || h % 2 != 0 {
                return Err(format!("decoded frame dimensions out of bounds: {w}x{h}"));
            }
            let (sy, su, sv) = yuv.strides();
            let (cw, ch) = (w / 2, h / 2);
            // The decoder is only peer-authenticated, so its self-reported strides and plane
            // lengths are untrusted too. If the (dimensions, stride, plane-length) triple is
            // inconsistent, the per-row `plane[row*stride .. row*stride + width]` slices below
            // would panic and take down the call-media task — return an error instead so a
            // crafted stream is a dropped frame, not a crash.
            if sy < w
                || su < cw
                || sv < cw
                || yuv.y().len() < (h - 1) * sy + w
                || yuv.u().len() < (ch - 1) * su + cw
                || yuv.v().len() < (ch - 1) * sv + cw
            {
                return Err("decoded frame planes inconsistent with dimensions".into());
            }
            let mut i420 = vec![0u8; w * h * 3 / 2];
            for (row, dst) in i420[..w * h].chunks_exact_mut(w).enumerate() {
                dst.copy_from_slice(&yuv.y()[row * sy..row * sy + w]);
            }
            let (upl, vpl) = i420[w * h..].split_at_mut(cw * ch);
            for (row, dst) in upl.chunks_exact_mut(cw).enumerate() {
                dst.copy_from_slice(&yuv.u()[row * su..row * su + cw]);
            }
            for (row, dst) in vpl.chunks_exact_mut(cw).enumerate() {
                dst.copy_from_slice(&yuv.v()[row * sv..row * sv + cw]);
            }
            Ok(Some(Frame {
                width: w,
                height: h,
                i420,
            }))
        }
    }
}

// ── Engine ──────────────────────────────────────────────────────────────────────────

/// Screen audio format: 20 ms of 48 kHz *stereo*, interleaved.
pub const SCREEN_AUDIO_SAMPLES: usize = SAMPLES_PER_FRAME * 2;
/// Opus stereo CBR for system sound (music survives; 160 B/frame fits the padded cell).
pub const SCREEN_AUDIO_BITRATE: i32 = 64_000;

/// A camera or screen frame source. `frame()` must be non-blocking and hand over only
/// a *fresh* frame (return `None` if nothing new since the last poll) — the capture
/// thread paces the frame rate, the engine just drains it.
pub trait VideoSource: Send + 'static {
    fn frame(&mut self) -> Option<video::Frame>;
    /// The track was switched on: a share (or the camera) begins. Nothing the source
    /// captured before now, while the track was off, may be handed out from here on — a
    /// capture that ran on after the last share stopped grabbed what was on the screen
    /// *then*, and the next share may be of another window, to other people. The default
    /// holds nothing.
    fn begin(&mut self) {}
}

/// Screen-audio (system sound) source; same non-blocking contract as [`AudioIo`].
pub trait ScreenAudioSource: Send + 'static {
    fn read_frame(&mut self, buf: &mut [i16; SCREEN_AUDIO_SAMPLES]) -> bool;
}

/// Where decoded peer media lands. Must not block (called from engine tasks).
pub trait MediaSink: Send + 'static {
    /// A decoded peer video frame for this track.
    fn video(&mut self, track: Track, frame: video::Frame);
    /// The peer stopped this video track — hide the tile.
    fn video_off(&mut self, track: Track);
    /// 20 ms of decoded peer screen audio (48 kHz stereo, interleaved).
    fn screen_audio(&mut self, pcm: &[i16; SCREEN_AUDIO_SAMPLES]);
}

/// Sources that produce nothing — for voice-only shells/tests and the callee side of
/// capability-degraded calls.
pub struct NoVideo;
impl VideoSource for NoVideo {
    fn frame(&mut self) -> Option<video::Frame> {
        None
    }
}
pub struct NoScreenAudio;
impl ScreenAudioSource for NoScreenAudio {
    fn read_frame(&mut self, _buf: &mut [i16; SCREEN_AUDIO_SAMPLES]) -> bool {
        false
    }
}

/// Live toggles shared with the shell. All flips are safe at any time; the engine
/// notices within one tick. Mic mute keeps the voice cadence (silence goes out);
/// camera/screen toggles start/stop those tracks (visible to the relay as bandwidth —
/// see the module docs).
#[derive(Clone)]
pub struct MediaToggles {
    pub muted: Arc<AtomicBool>,
    pub camera_on: Arc<AtomicBool>,
    pub screen_on: Arc<AtomicBool>,
    pub screen_audio_on: Arc<AtomicBool>,
    /// What the screen capture is asked for, written by the encode task and read by the
    /// platform capture source: the width to scale to (see [`SCREEN_WIDTHS`]) and how
    /// many frames a second to hand over, packed into one word ([`CaptureAsk`]) so that
    /// one store hands over both. A capture that reads only the width finds it in the low
    /// bits; a frame rate of 0 is the capture's own default.
    pub screen_width: Arc<AtomicU32>,
    /// How loud to play *this peer's voice*, in percent ([`crate::call::GAIN_UNITY`] =
    /// as sent, 0 = muted for us only). The listener's own setting: it never reaches the
    /// wire, so the peer cannot tell they have been turned down, and it is applied after
    /// decode so a boost lifts concealed frames with the rest.
    pub voice_gain: Arc<AtomicU32>,
    /// Take part in video feedback: ask the peer whether it acknowledges video, answer
    /// when it asks, acknowledge what arrives (see [`uplink`]). On unless
    /// `SONA_VIDEO_FEEDBACK=off`.
    ///
    /// Off, this client behaves on the wire exactly like one from before feedback
    /// existed — which is what it is for: the means by which the tests put a new client
    /// opposite an "old" one, and a way to rule the whole mechanism out from the
    /// command line. It is read for the whole of a call as it stood at the start: a
    /// peer that has been reported to and then is not, mid-call, cannot tell that from
    /// a link that has gone, and holds its video waiting. What is safe to flip at any
    /// moment is [`MediaToggles::video_adaptive`].
    pub video_feedback: Arc<AtomicBool>,
    /// "Adaptive video": steer *this end's* outbound video by what the far end reports.
    /// On by default.
    ///
    /// Off, this end sends video as it did before any of this existed — a fixed top
    /// quality, unpaced, whatever is between the two ends. An engine-internal toggle:
    /// the shipped shell leaves it on and offers the user no switch for it (the tests
    /// drive it directly). It may be flipped in the middle of a call, either way: off,
    /// the video stops being steered at once; on, the peer is asked again whether it
    /// reports. Only the sending changes. This end goes on reporting what it receives
    /// and answering when asked, so the *peer's* video is steered as before — one end
    /// turning this off must not be the other's picture freezing.
    pub video_adaptive: Arc<AtomicBool>,
    /// Where this session's account of its outbound video goes: the process-wide record
    /// [`take_video_stats`] reads, unless it is given one of its own. Read once, as the
    /// session starts.
    pub video_stats: VideoStats,
}

/// `SONA_VIDEO_FEEDBACK=off` (or `0`): see [`MediaToggles::video_feedback`].
fn video_feedback_enabled() -> bool {
    !std::env::var("SONA_VIDEO_FEEDBACK").is_ok_and(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "off" | "0" | "false"
        )
    })
}

impl Default for MediaToggles {
    fn default() -> Self {
        MediaToggles {
            muted: Arc::default(),
            camera_on: Arc::default(),
            screen_on: Arc::default(),
            screen_audio_on: Arc::default(),
            screen_width: Arc::new(AtomicU32::new(SCREEN_WIDTHS[0])),
            voice_gain: Arc::new(AtomicU32::new(crate::call::GAIN_UNITY)),
            video_feedback: Arc::new(AtomicBool::new(video_feedback_enabled())),
            video_adaptive: Arc::new(AtomicBool::new(true)),
            video_stats: VideoStats::default(),
        }
    }
}

/// Capture widths the governor walks between, widest first. Dropping resolution is the
/// lever with the most effect per step: encode cost is roughly linear in pixels, so
/// 1920 → 1280 is well over half the work.
pub const SCREEN_WIDTHS: [u32; 4] = [1920, 1440, 1280, 960];

/// What the encode task asks of the screen capture ([`MediaToggles::screen_width`]).
///
/// The capture used to grab at a fixed twenty frames a second whatever the share was
/// being sent at — four times what the bottom rung sends, and too few for the rungs at
/// thirty. It is now told the rate as it is told the width.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CaptureAsk {
    /// Width to scale to; 0 = the source's own.
    pub width: u32,
    /// Frames a second to hand over; 0 = the capture's own default.
    pub fps: u32,
}

impl CaptureAsk {
    /// One word: the width in the low sixteen bits, the frame rate in the next eight.
    pub fn pack(self) -> u32 {
        self.width.min(0xFFFF) | (self.fps.min(0xFF) << 16)
    }

    pub fn unpack(word: u32) -> CaptureAsk {
        CaptureAsk {
            width: word & 0xFFFF,
            fps: (word >> 16) & 0xFF,
        }
    }
}

/// Share of one core's wall time the screen encoder may spend. Above this the machine
/// has nothing left for the 20 ms voice tick, and the call — which is the part that
/// must not break — starts stuttering before the video does.
const ENCODE_BUDGET: f32 = 0.5;

/// Session events surfaced to the shell/UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MediaEvent {
    /// Both parties are **in the room**. Nothing more: it is the relay reporting
    /// `peers >= 2`, and it is not evidence that a single byte has decrypted.
    ///
    /// It used to say "voice is flowing", and the shell believed it — starting the call
    /// timer and taking the system call out of CONNECTING on the strength of it. So a call
    /// whose frames never opened at either end presented as a healthy running call in
    /// silence (E-7). [`MediaEvent::VoiceFlowing`] is the claim that was actually wanted.
    Connected,
    /// The first voice frame that **decrypted and decoded**. This is the honest "the call
    /// is up": it can only happen if the room, the relay, and — the case that made this
    /// necessary — the direction-derived track keys all agree.
    ///
    /// Safe to gate the UI on, because voice is sent at a constant cadence whether or not
    /// the peer is muted (a muted peer sends encoded silence, not nothing). A call that
    /// never produces this is broken, not quiet.
    VoiceFlowing,
    /// Video/screen tracks are (un)available on this call: requires the peer's
    /// `media2` capability *and* a relay that admits video-sized frames.
    VideoReady(bool),
    /// The peer toggled a track (show/hide the tile before/after frames arrive).
    PeerTrack { track: Track, on: bool },
    /// The peer hung up (or its connection died).
    PeerLeft,
    /// The session ended (stop signal, socket close, or fatal error).
    Ended,
}

/// How the engine obtains an encoder for a track.
///
/// The shell supplies this so platform-specific hardware encoders can live in the
/// platform crate — `client-core` stays free of any OS media API. Returning `None` (or
/// having no factory at all) means the built-in software encoder, which is also the
/// automatic outcome whenever a hardware encoder fails to prove itself; see the
/// shell's probe. Never called on the socket task.
pub type EncoderFactory =
    Arc<dyn Fn(video::Content) -> Option<Box<dyn video::H264Encode>> + Send + Sync>;

/// Everything the platform shell plugs into the engine.
pub struct MediaIo<A, C, S, SA, K>
where
    A: AudioIo,
    C: VideoSource,
    S: VideoSource,
    SA: ScreenAudioSource,
    K: MediaSink,
{
    pub audio: A,
    pub camera: C,
    pub screen: S,
    pub screen_audio: SA,
    pub sink: K,
    /// Optional hardware-encoder source; `None` = software only.
    pub encoders: Option<EncoderFactory>,
}

/// Slot for a peer video track in the liveness arrays. Written by hand rather than cast
/// from the discriminant: `Track::Camera as usize` is 1 and `Track::Screen` is 2, so any
/// arithmetic mapping reads backwards and silently crosses the two tracks over.
fn peer_slot(track: Track) -> usize {
    match track {
        Track::Screen => 1,
        _ => 0,
    }
}

/// How long a peer video track may go without a cell before it is treated as off.
///
/// A last resort, and long. The peer says when a track goes off, on a control path that
/// no longer loses that message; and a track that is *on* can be silent for a good
/// while with nothing wrong — a sender on a link too small for video rests for up to
/// half a minute between attempts (see [`uplink`]), and hiding the picture every time
/// would be reporting a fault that is not one.
const PEER_TRACK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(40);

/// How long after the peer says a track is off its cells are not taken as the track
/// being on again. Long enough for what was already in flight to land; short enough
/// that a share restarted at once, whose track-on went missing, is still noticed by its
/// cells soon after.
const PEER_OFF_GUARD: std::time::Duration = std::time::Duration::from_secs(2);

/// What the session loop has heard from the peer about our outbound video, handed to
/// the encode task that owns the [`uplink::Path`].
#[derive(Default)]
struct Feedback {
    /// The peer answered a [`ControlMsg::Probe`]: it reports on video.
    peer_reports: bool,
    /// A whole round of probes went unanswered: the peer is a client that does not
    /// report, and there is nothing to wait for when a track starts.
    unanswered: bool,
    /// A fresh round trip on the control path.
    rtt: Option<std::time::Duration>,
    /// Reports not yet consumed, and when each arrived.
    reports: Vec<(uplink::Report, std::time::Instant)>,
    /// Our voice cadence was restarted since the encode task last looked.
    voice_restarted: bool,
}

/// How often the far end is told what has arrived while one of our tracks is on.
const REPORT_EVERY: std::time::Duration = std::time::Duration::from_millis(100);
/// ... and the least time between two reports when something is worth saying at once:
/// a frame has just arrived whole, or the voice has gone missing.
const REPORT_SPACING: std::time::Duration = std::time::Duration::from_millis(40);
/// A voice frame is due every 20 ms; this long without one is news.
const VOICE_OVERDUE: std::time::Duration = std::time::Duration::from_millis(60);
/// Probes sent, a second apart, each time one of our video tracks starts, before
/// concluding the peer is a client that does not answer them.
const PROBE_ATTEMPTS: u8 = 3;
/// How long a track that has just been switched on waits for that answer before its
/// first frame. Normally a round trip. A peer that never answers costs the start of a
/// share this much, once: opening blind at full size on a link that turns out to be
/// slow costs it seconds, and the voice with it.
const PROBE_HOLD: std::time::Duration = std::time::Duration::from_millis(1200);
/// Least time between two answers to probes. One is all a peer needs; a flood of
/// questions must not become a flood of answers on our own uplink.
const PROBE_ANSWER_EVERY: std::time::Duration = std::time::Duration::from_millis(250);
/// How often a track nobody reports on is sent a keyframe unasked. Encoders are built
/// with no periodic keyframes of their own — a keyframe is the most expensive thing a
/// link is ever asked to carry, and on a steered track the peer asks when it needs one
/// — but a peer from before reports existed gets what it always got.
const BLIND_KEYFRAME_EVERY: std::time::Duration = std::time::Duration::from_secs(15);

/// One record of the outbound video's account, for the shell's periodic call
/// diagnostics.
///
/// A share that "is laggy" has exactly three possible owners — this machine's uplink,
/// the far machine's downlink or decoder, or the display path — and without these lines
/// the first is indistinguishable from the other two. With them: the rung says what the
/// link was judged to carry, `voice late` says whether anything is queued in front of
/// speech, and `held` says how often a frame was not sent because of it.
struct Accounts {
    /// Things said once rather than every second (how a share's size is being chosen).
    notes: Vec<String>,
    /// The latest one-line account of each outbound video track, by [`peer_slot`];
    /// overwritten about once a second while the track is on.
    latest: [Option<String>; 2],
}

/// The process-wide record: where every session's account goes unless it was given one
/// of its own, and what [`take_video_stats`] reads. The shell runs one call at a time.
static VIDEO_STATS: std::sync::Mutex<Accounts> = std::sync::Mutex::new(Accounts {
    notes: Vec::new(),
    latest: [None, None],
});

/// Where a session keeps the account of its outbound video ([`MediaToggles::video_stats`]).
///
/// By default the process-wide record, which is what the shell reads. Two sessions in one
/// process — the tests' two ends of a call, both sharing — would write each other's lines
/// into it with nothing to say whose they were, so each can be given a record of its own
/// ([`VideoStats::own`]) and read it with [`VideoStats::take`].
#[derive(Clone, Default)]
pub struct VideoStats(Option<Arc<std::sync::Mutex<Accounts>>>);

impl VideoStats {
    /// A record of this session's own, apart from every other session's.
    pub fn own() -> VideoStats {
        VideoStats(Some(Arc::new(std::sync::Mutex::new(Accounts {
            notes: Vec::new(),
            latest: [None, None],
        }))))
    }

    /// Take what is pending: any one-off notes, then the camera's and the screen's latest
    /// account, if any.
    pub fn take(&self) -> Vec<String> {
        self.with(|record| {
            let mut out = std::mem::take(&mut record.notes);
            out.extend(record.latest.iter_mut().filter_map(Option::take));
            out
        })
        .unwrap_or_default()
    }

    /// Say something once (see [`Accounts::notes`]); a bounded number wait to be taken
    /// (the shell takes them every five seconds; a group share's state changes are notes).
    fn note(&self, note: String) {
        self.with(|record| {
            if record.notes.len() < 64 {
                record.notes.push(note);
            }
        });
    }

    /// A track's latest account, replacing the one before if it was not taken.
    fn latest(&self, slot: usize, line: String) {
        self.with(|record| record.latest[slot] = Some(line));
    }

    fn with<T>(&self, f: impl FnOnce(&mut Accounts) -> T) -> Option<T> {
        let record = match &self.0 {
            Some(own) => own.lock(),
            None => VIDEO_STATS.lock(),
        };
        record.ok().map(|mut record| f(&mut record))
    }
}

/// Take the pending outbound-video reports from the process-wide record: any one-off
/// notes, then the camera's and the screen's latest account, if any.
pub fn take_video_stats() -> Vec<String> {
    VideoStats::default().take()
}

/// Say something once in the process-wide record, which the shell prints with its call
/// report: for what belongs to no one session (a transport leg's end).
pub(crate) fn note_process_wide(note: String) {
    VideoStats::default().note(note);
}

/// Run a full-duplex call with optional camera/screen/screen-audio tracks until
/// hangup/peer-loss. Voice behaves exactly like [`crate::call::run_call`] (same keys,
/// same wire); extra tracks activate only when negotiated (`peer_media2` from the
/// offer/answer caps, relay `media >= 2` from the join message).
///
/// `peer_media2` is a live flag because the caller doesn't know the callee's caps
/// until the v2 answer claim arrives over the ratchet — usually around the same moment
/// the callee joins the room. The shell flips it whenever the answer lands; the
/// engine re-evaluates every tick and emits [`MediaEvent::VideoReady`] on changes.
#[allow(clippy::too_many_arguments)] // a call session simply has this many moving parts
pub async fn run_media_call<A, C, S, SA, K>(
    mut media: CallMedia,
    key_b64: &str,
    caller: bool,
    peer_media2: Arc<AtomicBool>,
    io: MediaIo<A, C, S, SA, K>,
    mut stop: tokio::sync::watch::Receiver<bool>,
    toggles: MediaToggles,
    events: tokio::sync::mpsc::UnboundedSender<MediaEvent>,
) -> Result<()>
where
    A: AudioIo,
    C: VideoSource,
    S: VideoSource,
    SA: ScreenAudioSource,
    K: MediaSink,
{
    let MediaIo {
        mut audio,
        camera,
        screen,
        mut screen_audio,
        sink,
        encoders,
    } = io;
    // No factory, or one that declines a track, means the built-in software encoder.
    let make: EncoderFactory = match encoders {
        Some(f) => Arc::new(move |content| {
            f(content).or_else(|| {
                video::Encoder::realtime(content)
                    .ok()
                    .map(|e| Box::new(e) as Box<dyn video::H264Encode>)
            })
        }),
        None => Arc::new(|content| {
            video::Encoder::realtime(content)
                .ok()
                .map(|e| Box::new(e) as Box<dyn video::H264Encode>)
        }),
    };

    // Voice: identical to v1 (keys, codec, framing).
    let mut voice_keys = CallKeys::derive(key_b64, caller)?;
    let mut voice_enc = codec::Encoder::voip_mono_cbr(SAMPLE_RATE, crate::call::OPUS_BITRATE)
        .map_err(ClientError::Crypto)?;
    let mut voice_dec = codec::Decoder::mono(SAMPLE_RATE).map_err(ClientError::Crypto)?;

    // v2 track crypto. Derived up front (cheap) even if never used.
    let mut ctl_seal = TrackSeal::derive(key_b64, caller, Track::Control)?;
    let mut ctl_open = TrackOpen::derive_unordered(key_b64, caller, Track::Control)?;
    let mut sa_seal = TrackSeal::derive(key_b64, caller, Track::ScreenAudio)?;
    let mut sa_open = TrackOpen::derive(key_b64, caller, Track::ScreenAudio)?;
    let mut sa_enc = codec::Encoder::audio_stereo_cbr(SAMPLE_RATE, SCREEN_AUDIO_BITRATE)
        .map_err(ClientError::Crypto)?;
    // Decodes the peer's shared audio and conceals what the network lost on the way.
    let mut sa_rx = sharerx::ShareAudioRx::new()?;

    let sink = Arc::new(std::sync::Mutex::new(sink));

    // Video tracks may stream only when: peer is in the room, peer speaks v2, and the
    // relay admits video-sized frames.
    let video_active = Arc::new(AtomicBool::new(false));
    let kf_camera = Arc::new(AtomicBool::new(false));
    let kf_screen = Arc::new(AtomicBool::new(false));

    // ── Reliable-send task: everything that must arrive intact (video cells, control
    //    cells) goes out from there and nowhere else — see [`send`]. ──
    let (cells_tx, cells_rx) = tokio::sync::mpsc::channel::<Outbound>(8);
    let (ctrl_tx, ctrl_rx) = tokio::sync::mpsc::unbounded_channel::<Vec<Vec<u8>>>();
    // Each cell as it goes onto the wire (see [`send::Released`]).
    let (out_tx, mut out_rx) = tokio::sync::mpsc::unbounded_channel::<send::Released>();
    let pacing = Arc::new(Pacing::default());
    let send_task = tokio::spawn(send::run(
        media.cell_sender(),
        stop.clone(),
        pacing.clone(),
        ctrl_rx,
        cells_rx,
        out_tx,
    ));

    // What the peer tells us about our outbound video, shared with the encode task.
    let feedback = Arc::new(std::sync::Mutex::new(Feedback::default()));
    // Capture times are stamped against this, so they run on across a track being
    // switched off and on again and the receiver's playout never sees them restart.
    // The reports this end sends are timed against it too.
    let session_epoch = std::time::Instant::now();
    // The share's own sound is given up while the link is too small for it — the
    // encode task's verdict (see [`uplink::Path::shed_audio`]), read by the tick.
    let audio_shed = Arc::new(AtomicBool::new(false));

    // ── Encode task: camera + screen → sealed cells. Skips (never queues) frames when
    //    the path is not ready for more; skipping happens *before* encoding so the
    //    peer's reference chain stays intact. See [`uplink`] for what "ready" means and
    //    why it is the whole of keeping a share live. ──
    let encode_task = {
        let seal_cam = TrackSeal::derive(key_b64, caller, Track::Camera)?;
        let seal_scr = TrackSeal::derive(key_b64, caller, Track::Screen)?;
        let toggles = toggles.clone();
        let video_active = video_active.clone();
        let (kf_camera, kf_screen) = (kf_camera.clone(), kf_screen.clone());
        let feedback = feedback.clone();
        let pacing = pacing.clone();
        let audio_shed = audio_shed.clone();
        let mut stop = stop.clone();
        tokio::spawn(async move {
            let secs = |fps: f32| std::time::Duration::from_secs_f32(1.0 / fps);
            let mut cam = encode::Leg::new(
                camera,
                video::Content::Camera,
                peer_slot(Track::Camera),
                toggles.camera_on,
                kf_camera,
                make.clone(),
                None,
                secs(video::CAMERA_MAX_FPS),
                session_epoch,
                toggles.video_stats.clone(),
            );
            let mut scr = encode::Leg::new(
                screen,
                video::Content::Screen,
                peer_slot(Track::Screen),
                toggles.screen_on,
                kf_screen,
                make,
                Some(toggles.screen_width.clone()),
                secs(video::SCREEN_MAX_FPS),
                session_epoch,
                toggles.video_stats.clone(),
            );
            // Where each track's frames go: sealed with its own key, onto the one send
            // queue.
            let mut cam_out = encode::one::OneQueue {
                seal: seal_cam,
                tx: cells_tx.clone(),
                kf: cam.kf.clone(),
            };
            let mut scr_out = encode::one::OneQueue {
                seal: seal_scr,
                tx: cells_tx,
                kf: scr.kf.clone(),
            };
            // One picture of the path for the whole call: the tracks share the link,
            // so they share what is known about it.
            let mut path = uplink::Path::new();
            let stats = toggles.video_stats.clone();
            let (feedback_on, adaptive_on) = (
                toggles.video_feedback.clone(),
                toggles.video_adaptive.clone(),
            );
            let adaptive =
                move || feedback_on.load(Ordering::Relaxed) && adaptive_on.load(Ordering::Relaxed);
            let mut steering = adaptive();
            let mut accounted = std::time::Instant::now();
            // Where the encoders run (see [`offload`]); the thread ends with this task.
            let codec = offload::Offload::spawn("sona-encode");
            let mut tick = tokio::time::interval(std::time::Duration::from_millis(10));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    _ = stop.changed() => break,
                    _ = tick.tick() => {}
                }
                if !video_active.load(Ordering::Relaxed) {
                    cam.enc = None;
                    scr.enc = None;
                    // Nothing is deciding the pace any more: do not leave the send task
                    // holding a frame for a hold nobody will lift.
                    pacing.hold.store(false, Ordering::Relaxed);
                    continue;
                }
                let now = std::time::Instant::now();
                let wanted = adaptive();
                let undecided = match feedback.lock() {
                    Ok(mut fb) => {
                        if !wanted {
                            // "Adaptive video" is off. Whatever the peer has said about
                            // reporting is void — it will be asked afresh if this is
                            // switched back on — and nothing it sends is steered by,
                            // now or for as long as this stays off. (It may well go on
                            // reporting: it cannot know, and does not need to.)
                            fb.peer_reports = false;
                            fb.unanswered = false;
                            fb.rtt = None;
                            fb.reports.clear();
                            if steering {
                                path.unsteer();
                            }
                        }
                        steering = wanted;
                        if fb.peer_reports {
                            path.peer_reports(fb.rtt.take());
                        }
                        if std::mem::take(&mut fb.voice_restarted) {
                            path.voice_restarted(now);
                        }
                        for (report, at) in fb.reports.drain(..) {
                            path.report(&report, at);
                        }
                        // Whether the peer reports is being asked, and has not been
                        // answered either way.
                        !fb.unanswered && wanted
                    }
                    Err(_) => false,
                };
                while let Ok((slot, seq, at)) = out_rx.try_recv() {
                    path.released(slot, seq, at);
                }
                let backlog = pacing.backlog.load(Ordering::Relaxed);
                // What the send task last measured is stale once it has nothing to send.
                let blocked = match backlog {
                    0 => 0.0,
                    _ => pacing.blocked.load(Ordering::Relaxed) as f32 / 1000.0,
                };
                path.tick(backlog, blocked, now);
                if path.should_abandon(backlog, now) {
                    // The link collapsed under what is waiting to leave. Throw it away;
                    // each track starts again from a keyframe once the queue has gone.
                    pacing.abandon.fetch_add(1, Ordering::Relaxed);
                    path.abandoned();
                    cam.kf.store(true, Ordering::Relaxed);
                    scr.kf.store(true, Ordering::Relaxed);
                }
                pacing.pace.store(path.pace(now), Ordering::Relaxed);
                pacing.hold.store(path.holding(), Ordering::Relaxed);
                audio_shed.store(path.shed_audio(), Ordering::Relaxed);

                let mut link = encode::one::OnePath {
                    path: &mut path,
                    pacing: &pacing,
                };
                encode::pump(&mut cam, &mut link, &mut cam_out, undecided, &codec).await;
                encode::pump(&mut scr, &mut link, &mut scr_out, undecided, &codec).await;

                let since = now.duration_since(accounted);
                if since >= std::time::Duration::from_secs(1) {
                    accounted = now;
                    // What waits to leave, and how busy the transport is, as each line
                    // is written.
                    let waiting = || {
                        (
                            pacing.backlog.load(Ordering::Relaxed),
                            pacing.blocked.load(Ordering::Relaxed),
                        )
                    };
                    let lines = [
                        cam.was_on
                            .then(|| cam.account(&link, waiting(), since.as_secs_f32())),
                        scr.was_on
                            .then(|| scr.account(&link, waiting(), since.as_secs_f32())),
                    ];
                    for (slot, line) in lines.into_iter().enumerate() {
                        if let Some(line) = line {
                            stats.latest(slot, line);
                        }
                    }
                }
            }
        })
    };

    // ── Decode task: sealed video cells → frames → sink, off the socket task so a slow
    //    decode can't delay voice — see [`decode`]. ──
    let (dec_tx, dec_rx) = tokio::sync::mpsc::unbounded_channel::<DecodeMsg>();
    let (kfreq_tx, mut kfreq_rx) = tokio::sync::mpsc::unbounded_channel::<Track>();
    // Every cell the decode task opens (see [`decode::Opened`]).
    let (ack_tx, mut ack_rx) = tokio::sync::mpsc::unbounded_channel::<decode::Opened>();
    // Bytes of cells queued for the decode task (see `decode::DECODE_BACKLOG_MAX`).
    let dec_queued = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let decode_task = {
        let open_cam = TrackOpen::derive(key_b64, caller, Track::Camera)?;
        let open_scr = TrackOpen::derive(key_b64, caller, Track::Screen)?;
        tokio::spawn(decode::run(
            dec_rx,
            dec_queued.clone(),
            open_cam,
            open_scr,
            sink.clone(),
            ack_tx,
            kfreq_tx,
        ))
    };

    // ── Socket task state ──
    let mut capture = [0i16; SAMPLES_PER_FRAME];
    let mut playout = [0i16; SAMPLES_PER_FRAME];
    let mut sa_capture = [0i16; SCREEN_AUDIO_SAMPLES];
    // The peer's shared sound, decoded and not yet handed to the sink (see its arm below).
    let mut sa_waiting = sharerx::Waiting::new();
    let mut opus_buf = [0u8; crate::call::PADDED_PLAINTEXT];
    let mut peer_here = false;
    let mut connected_sent = false;
    // Has a single voice frame opened yet? (E-7)
    let mut voice_flowing_sent = false;
    // The last voice tick read the microphone (there was one, and we were not muted).
    let mut reading_mic = false;
    // When the peer joined the room, so a call that never produces audio can be given up on
    // instead of presenting as a healthy running call in silence.
    let mut peer_here_since: Option<std::time::Instant> = None;
    // What the relay last said the room held, carried into the give-up error below.
    //
    // It is the one fact that splits the remaining question in two, and nothing reports it:
    // `peers: 1` means the relay believes this device is alone in the room — which it can,
    // because `join_room` prunes members that read as closed and then tells the newcomer the
    // count *after* pruning, so a peer dropped from the room leaves the joiner alone and the
    // peer, already in, is never sent a `peer_joined` either. `peers: 2` would mean the relay
    // paired them and the fault is on this side. `None` means no `joined` arrived at all.
    let mut last_joined_peers: Option<u8> = None;
    // Voice frames seen on the wire, and how many of those refused to open. Carried into the
    // give-up error because they separate three failures that look identical from outside:
    // nothing arriving (the relay or the room), arriving but not opening (the track keys
    // disagree), and opening but not decoding.
    let mut voice_frames_seen: u64 = 0;
    let mut voice_frames_unopened: u64 = 0;
    let mut conceal = crate::call::Conceal::default();
    let mut fec = crate::call::FecGap::default();
    let mut recovered = [0i16; SAMPLES_PER_FRAME];
    // Ticks until the next transport report. Same five-second cadence as the shell's
    // voice line so the two read as one picture.
    let mut until_stats: u32 = crate::call::TRANSPORT_STATS_TICKS;
    // Hoisted out of the tick: the listener's volume for this peer, read once per frame.
    let voice_gain = toggles.voice_gain.clone();
    let mut relay_media2 = false;
    let mut video_ready_sent: Option<bool> = None;
    // Which of our tracks the peer currently believes are on (for edge-triggered
    // TrackOn/TrackOff control cells).
    let mut sent_on = [false; 3]; // camera, screen, screen-audio
                                  // When each of the peer's video tracks last produced a cell, and what we last told
                                  // the shell about it. A `TrackOff` is a single control cell and it does not always
                                  // arrive — twice now a stopped share has left the far side showing a frozen frame,
                                  // and once it left `peer_screen` stuck true so the share button refused for the rest
                                  // of the call. Frames stopping is evidence in its own right and it cannot go missing.
    let mut peer_seen: [Option<std::time::Instant>; 2] = [None, None];
    let mut peer_on = [false; 2];
    // When the peer last said a track was off. Cells of it can still be on their way
    // (they travel apart from the control path, and nothing orders the two): for a
    // moment after, they are not taken as the track being back.
    let mut peer_off_at: [Option<std::time::Instant>; 2] = [None, None];

    // Video feedback, both directions of it (see [`uplink`]).
    //
    // Outbound: probes asking whether the peer reports on video. `probe_due` is when
    // the next one goes — or, once the last has gone, when to stop waiting for an
    // answer; `None` once answered or given up on.
    let mut probe_seq: u32 = 0;
    let mut probe_sent: Option<(u32, std::time::Instant)> = None;
    let mut probe_due: Option<std::time::Instant> = None;
    let mut probes_left: u8 = 0;
    // The switch as it stood at the last tick, to notice it being flipped mid-call.
    let mut steering_was = toggles.video_adaptive.load(Ordering::Relaxed);
    // A probe of the peer's that is owed an answer, and when one was last given.
    let mut probe_owed: Option<u32> = None;
    let mut probe_answered: Option<std::time::Instant> = None;
    // Has the peer shown it understands any of this (sent a probe, or answered one)?
    // Reports go only to a peer that has. To an older client they are noise it drops —
    // harmless in itself, but each is one more reliable group in flight, and on a
    // relay that can reorder groups a client with a strict control sequence loses
    // whichever real message one of them overtakes.
    let mut peer_speaks_feedback = false;
    // Inbound: what this end measures of the peer's media, for the reports it sends
    // back. Voice frames opened, the least `arrival − nominal send time` among those
    // since the last report, and when the last one arrived; per video track the newest
    // cell opened and when; when each track was last reported on; whether something
    // just happened that is worth reporting at once; and whether the peer has said
    // each track is on.
    let mut voice_heard: u32 = 0;
    let mut voice_lo: Option<i32> = None;
    let mut voice_at: Option<std::time::Instant> = None;
    let mut opened: [Option<(u64, std::time::Instant)>; 2] = [None, None];
    let mut reported_at: [Option<std::time::Instant>; 2] = [None, None];
    let mut report_now = false;
    let mut peer_declared = [false; 2];
    // The control sequence of the last track on/off applied, per track (camera, screen,
    // screen audio). Control cells may arrive out of order now; a track's state must
    // still be the one its sender set *last*, not the one that happened to land last.
    let mut track_state_seq: [Option<u64>; 3] = [None, None, None];

    // Report on each of the peer's live video tracks that is due one.
    macro_rules! report {
        () => {{
            let now = std::time::Instant::now();
            let overdue = voice_at.is_some_and(|at| now.duration_since(at) >= VOICE_OVERDUE);
            let willing = peer_speaks_feedback && toggles.video_feedback.load(Ordering::Relaxed);
            let mut sent = false;
            for (slot, track) in [Track::Camera, Track::Screen].into_iter().enumerate() {
                let live = peer_declared[slot]
                    || peer_seen[slot]
                        .is_some_and(|at| at.elapsed() < std::time::Duration::from_secs(2));
                let due = reported_at[slot].is_none_or(|at| {
                    let since = now.duration_since(at);
                    since >= REPORT_EVERY || ((report_now || overdue) && since >= REPORT_SPACING)
                });
                if !(willing && live && due) {
                    continue;
                }
                reported_at[slot] = Some(now);
                let age =
                    |at: std::time::Instant| now.duration_since(at).as_millis().min(60_000) as u32;
                let msg = ControlMsg::VideoAck {
                    track: track as u8,
                    seq: opened[slot].map(|(seq, _)| seq),
                    held_ms: opened[slot].map_or(0, |(_, at)| age(at)),
                    voice: voice_heard,
                    lo: voice_lo,
                    gap_ms: voice_at.map_or(0, age),
                    decode_queue: dec_queued.load(Ordering::Relaxed).min(64 << 20) as u32,
                };
                // A report that somehow does not fit its cell is skipped, not fatal.
                if let Ok(cell) = msg.seal(&mut ctl_seal) {
                    let _ = ctrl_tx.send(vec![cell]);
                    sent = true;
                }
            }
            if sent {
                voice_lo = None;
                report_now = false;
            }
        }};
    }

    // The wire, off the cadence — see [`CallMedia::lossy_sender`]. Both this loop's
    // outbound paths (voice and screen audio) hand frames over and move on; awaiting a
    // WebSocket flush inside the tick stalled capture, send and decode at once.
    let lossy = media.lossy_sender();
    // Absolute-deadline send clock. `tokio::time::interval` cannot hold 50 fps across a
    // stall and is why calls chopped — see [`crate::call::VoicePacer`].
    let mut pacer = crate::call::VoicePacer::new();

    // Armed once, for the whole session: the deadline by which the peer must have joined the
    // room. Disarmed by its own `if !connected_sent` guard the moment they do.
    let join_deadline = tokio::time::sleep(media.join_giveup());
    tokio::pin!(join_deadline);
    // Pushed back by every voice frame that opens; armed once the first has
    // ([`PEER_SILENCE_DROP`]).
    let peer_silence = tokio::time::sleep(PEER_SILENCE_DROP);
    tokio::pin!(peer_silence);

    let result: Result<()> = 'session: {
        loop {
            // Biased: voice is the only track with a hard cadence, and a screen share
            // produces cells far faster than 50 Hz. Left to `select!`'s random choice,
            // a busy share wins the coin flip often enough to push the voice tick
            // around — the call itself starts sounding chunky the moment someone shares
            // their screen. Polled in order, the tick is served whenever it is due and
            // video only ever uses what is left.
            tokio::select! {
                biased;

                _ = stop.changed() => break 'session Ok(()),

                // The peer that never joins the room at all.
                //
                // This has to be its **own** arm, and getting that wrong is what left the
                // fault open for a whole round: the check first went inside the tick arm
                // below, which is guarded `if peer_here` — so the test for "the peer never
                // arrived" could only run once the peer had arrived. Unreachable in exactly
                // the case it was written for.
                //
                // With `peer_here` false the tick arm is disabled, so the loop has no live
                // arms left but this one, the wire receiver and the stop signal. That is the
                // hang the tester kept hitting: a media session that started cleanly (54 ms
                // from join to loop, on the phone) and then sat doing nothing at all while
                // the screen said "establishing secure connection…" — for minutes, ending
                // only when they hung up by hand.
                _ = &mut join_deadline, if !connected_sent => {
                    break 'session Err(ClientError::Protocol(match last_joined_peers {
                        Some(peers) => format!(
                            "the peer never joined the call room (the relay put {peers} \
                             member(s) in it)"
                        ),
                        None => "the call room never acknowledged this device's join".into(),
                    }));
                }

                slot = pacer.tick(), if peer_here => {
                    // The callee answered after a ring-out, or this task was starved past
                    // the point where the backlog is worth sending: what the microphone has
                    // queued is from before that, and forwarding it only buys latency.
                    if slot.resync {
                        // Every frame from here on is offset from the ones before; the
                        // peer's account of how late they are no longer compares.
                        if let Ok(mut fb) = feedback.lock() {
                            fb.voice_restarted = true;
                        }
                        audio.drop_stale_capture();
                    }
                    // E-7. Both parties are in the room and not one frame has opened. Voice
                    // is sent at a constant cadence whether or not the peer is muted — a
                    // muted peer sends encoded silence, not nothing — so this is not a quiet
                    // call, it is a broken one: a relay that is not forwarding, or track
                    // keys that disagree, which are direction-derived and therefore fail in
                    // BOTH directions at once. Ending it says so; the alternative is what
                    // the tester saw, a running timer over total silence.
                    if !voice_flowing_sent
                        && peer_here_since
                            .is_some_and(|t| t.elapsed() >= VOICE_SILENCE_GIVEUP)
                    {
                        break 'session Err(ClientError::Protocol(format!(
                            "no voice frame opened after the peer joined \
                             ({voice_frames_seen} voice frames seen, {voice_frames_unopened} \
                             refused to open)"
                        )));
                    }
                    // Voice, exactly as v1: constant cadence, silence when muted.
                    let muted = toggles.muted.load(Ordering::Relaxed);
                    // The first read after ticks that read nothing — the session's first (the
                    // microphone opened as the call was answered, and the room join outlasted
                    // its ring) or the first after an unmute (a muted tick reads nothing; the
                    // shell's capture runs on) — finds the ring full, and read a frame a tick
                    // it stays full: latency for the rest of the call (`tests/call_capture.rs`).
                    if !muted && !reading_mic {
                        audio.drop_stale_capture();
                    }
                    reading_mic = !muted;
                    if muted || !audio.read_frame(&mut capture) {
                        capture = [0i16; SAMPLES_PER_FRAME];
                    }
                    let wire = match voice_enc
                        .encode(&capture, &mut opus_buf)
                        .map_err(ClientError::Crypto)
                        .and_then(|n| voice_keys.seal_frame(&opus_buf[..n]))
                    {
                        Ok(w) => w,
                        Err(e) => break 'session Err(e),
                    };
                    if !lossy.send(wire) {
                        break 'session Ok(());
                    }
                    crate::call::note_sent();
                    until_stats -= 1;
                    if until_stats == 0 {
                        until_stats = crate::call::TRANSPORT_STATS_TICKS;
                        crate::call::publish_transport_stats(media.transport_stats());
                    }
                    // Nothing arrived this tick and the speaker has run dry: conceal
                    // the gap rather than hand playout a hole (clicks at both edges).
                    if conceal.tick(audio.playout_queued())
                        && voice_dec.conceal(&mut playout).is_ok()
                    {
                        crate::call::apply_gain(&mut playout, voice_gain.load(Ordering::Relaxed));
                        audio.write_frame(&playout);
                    }

                    // A peer track whose cells have stopped is off, whatever the control
                    // path did or did not say.
                    for track in [Track::Camera, Track::Screen] {
                        let i = peer_slot(track);
                        let live = peer_seen[i]
                            .is_some_and(|t| t.elapsed() < PEER_TRACK_TIMEOUT);
                        if live != peer_on[i] {
                            peer_on[i] = live;
                            let _ = events.send(MediaEvent::PeerTrack { track, on: live });
                            if !live {
                                let _ = dec_tx.send(DecodeMsg::Reset(track));
                            }
                        }
                    }

                    // Re-evaluate negotiation every tick: the answer's caps can land
                    // after the peer already joined the room.
                    let ready = relay_media2 && peer_media2.load(Ordering::Relaxed);
                    video_active.store(ready && peer_here, Ordering::Relaxed);
                    if video_ready_sent != Some(ready) {
                        video_ready_sent = Some(ready);
                        let _ = events.send(MediaEvent::VideoReady(ready));
                    }

                    let v2 = video_active.load(Ordering::Relaxed);
                    // Edge-triggered track state signaling. The share's own sound is
                    // given up while the link is too small for it: it costs as much as
                    // the voice does, and the voice comes first.
                    let want = [
                        v2 && toggles.camera_on.load(Ordering::Relaxed),
                        v2 && toggles.screen_on.load(Ordering::Relaxed),
                        v2 && toggles.screen_audio_on.load(Ordering::Relaxed)
                            && !audio_shed.load(Ordering::Relaxed),
                    ];
                    // Asking the peer whether it reports is for steering our own video:
                    // with "Adaptive video" off there is nothing to ask it for.
                    let feedback_on = toggles.video_feedback.load(Ordering::Relaxed)
                        && toggles.video_adaptive.load(Ordering::Relaxed);
                    if feedback_on != steering_was {
                        steering_was = feedback_on;
                        if feedback_on && (sent_on[0] || sent_on[1]) {
                            // Switched on with video already running: ask now, as at
                            // the start of a track.
                            probes_left = PROBE_ATTEMPTS;
                            probe_due = Some(std::time::Instant::now());
                        } else if !feedback_on {
                            probes_left = 0;
                            probe_due = None;
                        }
                    }
                    for (i, track) in [Track::Camera, Track::Screen, Track::ScreenAudio].into_iter().enumerate() {
                        if want[i] != sent_on[i] {
                            sent_on[i] = want[i];
                            let msg = if want[i] {
                                ControlMsg::TrackOn { track: track as u8 }
                            } else {
                                ControlMsg::TrackOff { track: track as u8 }
                            };
                            let cell = match msg.seal(&mut ctl_seal) {
                                Ok(c) => c,
                                Err(e) => break 'session Err(e),
                            };
                            // Handed to the reliable-send task, never awaited here: the
                            // voice tick this is running inside must not wait on the wire.
                            let _ = ctrl_tx.send(vec![cell]);
                            // A video track of ours is starting: ask the peer whether it
                            // reports on video. Asked here and not when the call
                            // connects, so that a call which never carries video never
                            // carries a control cell either; and asked again at every
                            // start, because the round trip in the answer is only as
                            // fresh as the question.
                            if want[i] && i < 2 && feedback_on {
                                probes_left = PROBE_ATTEMPTS;
                                probe_due = Some(std::time::Instant::now());
                            }
                        }
                    }
                    if v2 && probe_due.is_some_and(|at| at <= std::time::Instant::now()) {
                        if probes_left == 0 {
                            // The last one went a second ago and nothing came back.
                            probe_due = None;
                            if let Ok(mut fb) = feedback.lock() {
                                fb.unanswered = !fb.peer_reports;
                            }
                        } else {
                            probes_left -= 1;
                            probe_seq = probe_seq.wrapping_add(1);
                            probe_sent = Some((probe_seq, std::time::Instant::now()));
                            probe_due = Some(std::time::Instant::now() + std::time::Duration::from_secs(1));
                            match (ControlMsg::Probe { n: probe_seq }).seal(&mut ctl_seal) {
                                Ok(cell) => {
                                    let _ = ctrl_tx.send(vec![cell]);
                                }
                                Err(e) => break 'session Err(e),
                            }
                        }
                    }
                    // An answer that was held back for spacing.
                    if let Some(n) = probe_owed
                        .filter(|_| probe_answered.is_none_or(|at| at.elapsed() >= PROBE_ANSWER_EVERY))
                    {
                        probe_owed = None;
                        probe_answered = Some(std::time::Instant::now());
                        if let Ok(cell) = (ControlMsg::ProbeAck { n }).seal(&mut ctl_seal) {
                            let _ = ctrl_tx.send(vec![cell]);
                        }
                    }

                    // Tell the peer what has arrived of its video, and how its voice
                    // is arriving. Normally said the moment the decode task reports a
                    // frame (the arm at the bottom of this loop); this is the steady
                    // beat under that, which is what the peer hears when nothing is
                    // arriving at all.
                    report!();

                    // Screen audio rides the voice tick: constant 20 ms cadence while on.
                    if want[2] {
                        if !screen_audio.read_frame(&mut sa_capture) {
                            sa_capture = [0i16; SCREEN_AUDIO_SAMPLES];
                        }
                        let cell = match sa_enc
                            .encode(&sa_capture, &mut opus_buf)
                            .map_err(ClientError::Crypto)
                            .and_then(|n| sa_seal.seal_padded(&opus_buf[..n], SCREEN_AUDIO_PLAINTEXT))
                        {
                            Ok(c) => c,
                            Err(e) => break 'session Err(e),
                        };
                        if !lossy.send(cell) {
                            break 'session Ok(());
                        }
                    }
                }

                ev = media.next_event() => match ev {
                    Err(e) => break 'session Err(e),
                    Ok(ev) => match ev {
                    CallWireEvent::Joined { peers, media: relay_media } => {
                        last_joined_peers = Some(peers);
                        relay_media2 = relay_media >= 2;
                        pacing.split.store(relay_media >= 3, Ordering::Relaxed);
                        let ready = relay_media2 && peer_media2.load(Ordering::Relaxed);
                        if video_ready_sent != Some(ready) {
                            video_ready_sent = Some(ready);
                            let _ = events.send(MediaEvent::VideoReady(ready));
                        }
                        peer_here = peers >= 2;
                        if peer_here && peer_here_since.is_none() {
                            peer_here_since = Some(std::time::Instant::now());
                        }
                        video_active.store(ready && peer_here, Ordering::Relaxed);
                        if peer_here && !connected_sent {
                            connected_sent = true;
                            let _ = events.send(MediaEvent::Connected);
                        }
                    }
                    CallWireEvent::PeerJoined => {
                        peer_here = true;
                        if peer_here_since.is_none() {
                            peer_here_since = Some(std::time::Instant::now());
                        }
                        video_active.store(
                            relay_media2 && peer_media2.load(Ordering::Relaxed),
                            Ordering::Relaxed,
                        );
                        if !connected_sent {
                            connected_sent = true;
                            let _ = events.send(MediaEvent::Connected);
                        }
                    }
                    CallWireEvent::Frame(wire) => match classify(&wire) {
                        Some(WireClass::VoiceV1) => {
                            voice_frames_seen += 1;
                            // Bad frames dropped, not fatal (untrusted relay), as in v1 —
                            // but counted, because "frames arrive and none of them open" is
                            // a key disagreement while "no frames arrive" is the relay or the
                            // room, and silently dropping made those two indistinguishable.
                            let opened = voice_keys.open_frame_seq(&wire);
                            if opened.is_err() {
                                voice_frames_unopened += 1;
                                crate::call::note_unopened();
                            }
                            if let Ok((seq, opus_bytes)) = opened {
                                // How this frame's arrival compares with when a frame
                                // of its number is due: the peer steers its video by
                                // how far that slips (see [`uplink`]).
                                let offset = session_epoch.elapsed().as_millis() as i64 - seq as i64 * 20;
                                let offset = offset.clamp(i32::MIN as i64, i32::MAX as i64) as i32;
                                voice_heard = voice_heard.wrapping_add(1);
                                voice_lo = Some(voice_lo.map_or(offset, |lo| lo.min(offset)));
                                voice_at = Some(std::time::Instant::now());
                                peer_silence
                                    .as_mut()
                                    .reset(tokio::time::Instant::now() + PEER_SILENCE_DROP);
                                // The first frame that actually opened. Everything upstream
                                // of here — the room, the relay, the direction-derived track
                                // keys — has just been proved to agree, which is the only
                                // honest basis for telling the user the call is up (E-7).
                                if !voice_flowing_sent {
                                    voice_flowing_sent = true;
                                    let _ = events.send(MediaEvent::VoiceFlowing);
                                }
                                // Exactly one frame missing before this one: Opus'
                                // in-band FEC carries a copy of it inside this packet, so
                                // the hole is filled with what the peer actually said
                                // rather than with an extrapolation of the frame before.
                                if fec.arrived(seq)
                                    && voice_dec.decode_fec(&opus_bytes, &mut recovered).is_ok()
                                {
                                    crate::call::note_decoded(true);
                                    conceal.on_frame();
                                    crate::call::apply_gain(
                                        &mut recovered,
                                        voice_gain.load(Ordering::Relaxed),
                                    );
                                    audio.write_frame(&recovered);
                                }
                                if voice_dec.decode(&opus_bytes, &mut playout).is_ok() {
                                    crate::call::note_decoded(false);
                                    conceal.on_frame();
                                    crate::call::apply_gain(
                                        &mut playout,
                                        voice_gain.load(Ordering::Relaxed),
                                    );
                                    audio.write_frame(&playout);
                                }
                            }
                        }
                        Some(WireClass::Cell(Track::Camera | Track::Screen)) => {
                            dec_queued.fetch_add(wire.len(), Ordering::Relaxed);
                            let _ = dec_tx.send(DecodeMsg::Cell(wire));
                        }
                        Some(WireClass::Cell(Track::ScreenAudio)) => {
                            // The cell's own sequence, read before opening and
                            // trusted only once it has: the AEAD binds it. A jump in it
                            // is how many packets the network lost, and `sa_rx` stands
                            // in for each of them before decoding this one.
                            let seq = wire
                                .get(1..9)
                                .and_then(|b| b.try_into().ok())
                                .map(u64::from_be_bytes)
                                .unwrap_or(0);
                            if let Ok(Some(opus_bytes)) = sa_open.open_cell(&wire) {
                                // Handed over without waiting for the sink: see
                                // `sharerx::Waiting`.
                                let now = std::time::Instant::now();
                                sa_rx.accept(seq, &opus_bytes, |pcm| sa_waiting.push(pcm, now));
                                match sink.try_lock() {
                                    Ok(mut s) => sa_waiting.drain(now, |pcm| s.screen_audio(pcm)),
                                    Err(std::sync::TryLockError::WouldBlock) => {}
                                    Err(std::sync::TryLockError::Poisoned(_)) => sa_waiting.clear(),
                                }
                            }
                        }
                        Some(WireClass::Cell(Track::Control)) => {
                            // The cell's own sequence, read before opening and trusted
                            // only once it has: the AEAD binds it.
                            let cseq = wire
                                .get(1..9)
                                .and_then(|b| b.try_into().ok())
                                .map(u64::from_be_bytes)
                                .unwrap_or(0);
                            let feedback_on = toggles.video_feedback.load(Ordering::Relaxed);
                            if let Ok(msg) = ControlMsg::open(&mut ctl_open, &wire) {
                                // Is this track on/off newer than the last one applied
                                // for its track? An older one that arrives late is
                                // history, and applying it would undo the present.
                                let mut newest = |track: u8| {
                                    let slot = match Track::from_byte(track) {
                                        Some(Track::Camera) => 0,
                                        Some(Track::Screen) => 1,
                                        Some(Track::ScreenAudio) => 2,
                                        _ => return false,
                                    };
                                    if track_state_seq[slot].is_some_and(|last| cseq <= last) {
                                        return false;
                                    }
                                    track_state_seq[slot] = Some(cseq);
                                    true
                                };
                                match msg {
                                    ControlMsg::TrackOn { track } if !newest(track) => {}
                                    ControlMsg::TrackOff { track } if !newest(track) => {}
                                    ControlMsg::TrackOn { track } => {
                                        if let Some(t) = Track::from_byte(track) {
                                            if t == Track::ScreenAudio {
                                                sa_waiting.clear(); // a new share's sound
                                            }
                                            if matches!(t, Track::Camera | Track::Screen) {
                                                peer_declared[peer_slot(t)] = true;
                                                peer_off_at[peer_slot(t)] = None;
                                            }
                                            let _ = events.send(MediaEvent::PeerTrack { track: t, on: true });
                                        }
                                    }
                                    ControlMsg::TrackOff { track } => {
                                        if let Some(t) = Track::from_byte(track) {
                                            if t == Track::ScreenAudio {
                                                sa_waiting.clear(); // that share's sound is over
                                            }
                                            let _ = events.send(MediaEvent::PeerTrack { track: t, on: false });
                                            if matches!(t, Track::Camera | Track::Screen) {
                                                let slot = peer_slot(t);
                                                peer_declared[slot] = false;
                                                opened[slot] = None;
                                                // Off, as far as the liveness check is
                                                // concerned too — or forty seconds from
                                                // now it would find the track "gone
                                                // quiet" and announce and reset it a
                                                // second time, under whatever share had
                                                // started since.
                                                peer_on[slot] = false;
                                                peer_seen[slot] = None;
                                                peer_off_at[slot] = Some(std::time::Instant::now());
                                                let _ = dec_tx.send(DecodeMsg::Reset(t));
                                            }
                                        }
                                    }
                                    ControlMsg::KeyframeReq { track } => match Track::from_byte(track) {
                                        Some(Track::Camera) => kf_camera.store(true, Ordering::Relaxed),
                                        Some(Track::Screen) => kf_screen.store(true, Ordering::Relaxed),
                                        _ => {}
                                    },
                                    // The peer asking whether we report on video. We
                                    // do; saying so promptly is most of the answer,
                                    // because the time it takes is a measurement — but
                                    // not more often than a peer could need, so a flood
                                    // of questions is not a flood of answers.
                                    ControlMsg::Probe { .. } if !feedback_on => {}
                                    ControlMsg::Probe { n } => {
                                        peer_speaks_feedback = true;
                                        if probe_answered.is_none_or(|at| at.elapsed() >= PROBE_ANSWER_EVERY) {
                                            probe_owed = None;
                                            probe_answered = Some(std::time::Instant::now());
                                            if let Ok(cell) = (ControlMsg::ProbeAck { n }).seal(&mut ctl_seal) {
                                                let _ = ctrl_tx.send(vec![cell]);
                                            }
                                        } else {
                                            probe_owed = Some(n);
                                        }
                                    }
                                    ControlMsg::ProbeAck { .. } | ControlMsg::VideoAck { .. }
                                        if !feedback_on => {}
                                    ControlMsg::ProbeAck { n } => {
                                        // Only the answer to the probe still outstanding
                                        // is a measurement, and only a prompt one; an
                                        // older one arriving late still proves the peer
                                        // answers at all.
                                        let rtt = probe_sent
                                            .take_if(|(sent, _)| *sent == n)
                                            .map(|(_, at)| at.elapsed())
                                            .filter(|rtt| *rtt <= std::time::Duration::from_secs(2));
                                        probes_left = 0;
                                        probe_due = None;
                                        peer_speaks_feedback = true;
                                        if let Ok(mut fb) = feedback.lock() {
                                            fb.peer_reports = true;
                                            fb.unanswered = false;
                                            if rtt.is_some() {
                                                fb.rtt = rtt;
                                            }
                                        }
                                    }
                                    ControlMsg::VideoAck { track, seq, held_ms, voice, lo, gap_ms, decode_queue } => {
                                        if let Some(t @ (Track::Camera | Track::Screen)) =
                                            Track::from_byte(track)
                                        {
                                            if let Ok(mut fb) = feedback.lock() {
                                                // The encode task drains this every
                                                // 10 ms; a peer cannot make it grow.
                                                if fb.reports.len() < 16 {
                                                    fb.reports.push((
                                                        uplink::Report {
                                                            slot: peer_slot(t),
                                                            seq,
                                                            held_ms,
                                                            voice,
                                                            lo,
                                                            gap_ms,
                                                            decode_queue,
                                                        },
                                                        std::time::Instant::now(),
                                                    ));
                                                }
                                            }
                                        }
                                    }
                                    // Group calls' (never sent to a 1:1 peer): ignored,
                                    // as v0.1.69 ignored them unread.
                                    ControlMsg::Want { .. } | ControlMsg::Serving { .. } => {}
                                }
                            }
                        }
                        None => {} // not ours — drop
                    },
                    CallWireEvent::PeerLeft => {
                        let _ = events.send(MediaEvent::PeerLeft);
                        break 'session Ok(());
                    }
                    CallWireEvent::Closed => break 'session Ok(()),
                    },
                },

                // Our decoder lost sync — ask the peer for an IDR. Queued on the reliable
                // path ahead of outbound video: an unanswered request costs the peer a
                // second of broken picture, one late video frame costs 50 ms.
                Some(track) = kfreq_rx.recv() => {
                    let cell = match (ControlMsg::KeyframeReq { track: track as u8 }).seal(&mut ctl_seal) {
                        Ok(c) => c,
                        Err(e) => break 'session Err(e),
                    };
                    let _ = ctrl_tx.send(vec![cell]);
                }

                // The decode task opened a cell of the peer's video. That is what the
                // track's liveness is judged by — cells that authenticated, not frames
                // that merely arrived with the right first byte — and a whole frame is
                // reported at once: the sender is timing how long its frames take to
                // cross, and whatever this adds is read as distance.
                Some((track, seq, at, whole)) = ack_rx.recv() => {
                    let slot = peer_slot(track);
                    // (Not a straggler from a share the peer has just said is over.)
                    if peer_off_at[slot].is_none_or(|off| off.elapsed() >= PEER_OFF_GUARD) {
                        peer_seen[slot] = Some(at);
                    }
                    opened[slot] = Some((seq, at));
                    if whole {
                        report_now = true;
                        report!();
                    }
                }

                // Outbound video is deliberately absent from this loop — it belongs to
                // `send_task`, because putting it here is what made a share stall voice.

                // The peer has been heard and now nothing comes at all — not silence, which
                // still arrives every 20 ms: the path is gone ([`PEER_SILENCE_DROP`]). Last,
                // so frames already waiting are read before this is believed.
                _ = &mut peer_silence, if voice_flowing_sent => {
                    break 'session Err(ClientError::Protocol(format!(
                        "nothing heard from the peer for {} s: the path is gone",
                        PEER_SILENCE_DROP.as_secs()
                    )));
                }
            }
        }
    };

    encode_task.abort();
    send_task.abort();
    drop(dec_tx);
    decode_task.abort();
    media.close().await;
    let _ = events.send(MediaEvent::Ended);
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::call::CallTicket;

    #[test]
    fn buckets_round_up_to_quantum() {
        assert_eq!(bucket(1), CELL_QUANTUM);
        assert_eq!(bucket(CELL_QUANTUM), CELL_QUANTUM);
        assert_eq!(bucket(CELL_QUANTUM + 1), 2 * CELL_QUANTUM);
    }

    #[test]
    fn classify_separates_v1_voice_from_v2_cells() {
        let t = CallTicket::mint();
        let mut voice = CallKeys::derive(&t.key_b64, true).unwrap();
        let w = voice.seal_frame(&[1u8; 60]).unwrap();
        assert_eq!(classify(&w), Some(WireClass::VoiceV1));

        let mut seal = TrackSeal::derive(&t.key_b64, true, Track::Camera).unwrap();
        let cells = seal.seal_cells(&[9u8; 100]).unwrap();
        assert_eq!(classify(&cells[0]), Some(WireClass::Cell(Track::Camera)));

        assert_eq!(classify(&[]), None);
        assert_eq!(classify(&[7u8; 32]), None); // unknown track byte
    }

    #[test]
    fn cells_round_trip_pad_and_fragment() {
        let t = CallTicket::mint();
        let mut seal = TrackSeal::derive(&t.key_b64, true, Track::Screen).unwrap();
        let mut open = TrackOpen::derive(&t.key_b64, false, Track::Screen).unwrap();

        // Small message: one cell, padded to the quantum grid.
        let small = vec![3u8; 100];
        let cells = seal.seal_cells(&small).unwrap();
        assert_eq!(cells.len(), 1);
        assert_eq!(cells[0].len(), 1 + 8 + CELL_QUANTUM + 16);
        assert_eq!(open.open_cell(&cells[0]).unwrap(), Some(small));

        // Two different sizes in the same bucket look identical on the wire.
        let a = seal.seal_cells(&[1u8; 10]).unwrap();
        let b = seal.seal_cells(&vec![2u8; 900]).unwrap();
        assert_eq!(a[0].len(), b[0].len());
        open.open_cell(&a[0]).unwrap();
        open.open_cell(&b[0]).unwrap();

        // Large message fragments and reassembles.
        let big: Vec<u8> = (0..40_000u32).map(|i| (i % 251) as u8).collect();
        let cells = seal.seal_cells(&big).unwrap();
        assert!(cells.len() >= 3);
        for c in &cells {
            assert!(c.len() <= MAX_WIRE_CELL);
        }
        let mut out = None;
        for c in &cells {
            let r = open.open_cell(c).unwrap();
            assert!(out.is_none());
            out = r;
        }
        assert_eq!(out.unwrap(), big);
    }

    #[test]
    fn cells_reject_replay_tamper_cross_track_and_wrong_direction() {
        let t = CallTicket::mint();
        let mut seal = TrackSeal::derive(&t.key_b64, true, Track::Camera).unwrap();
        let mut open = TrackOpen::derive(&t.key_b64, false, Track::Camera).unwrap();

        let cell = seal.seal_cells(&[5u8; 64]).unwrap().remove(0);
        assert!(open.open_cell(&cell).unwrap().is_some());
        // Replay.
        assert!(open.open_cell(&cell).is_err());

        // Tamper.
        let mut cell2 = seal.seal_cells(&[6u8; 64]).unwrap().remove(0);
        let last = cell2.len() - 1;
        cell2[last] ^= 0xff;
        assert!(open.open_cell(&cell2).is_err());

        // Cross-track: a Camera cell does not open as Screen even with Screen keys.
        let cam_cell = seal.seal_cells(&[7u8; 64]).unwrap().remove(0);
        let mut scr_open = TrackOpen::derive(&t.key_b64, false, Track::Screen).unwrap();
        assert!(scr_open.open_cell(&cam_cell).is_err());
        // ...even if the track byte is forged (AEAD covers it).
        let mut forged = cam_cell.clone();
        forged[0] = Track::Screen as u8;
        assert!(scr_open.open_cell(&forged).is_err());

        // Wrong direction: our own seals don't open with our own open-side keys.
        let mut same_dir = TrackOpen::derive(&t.key_b64, true, Track::Camera).unwrap();
        let cell3 = seal.seal_cells(&[8u8; 64]).unwrap().remove(0);
        assert!(same_dir.open_cell(&cell3).is_err());
    }

    /// A sender whose link collapses mid-frame abandons the rest of it, and the next
    /// thing sent is a fresh frame. The receiver must not glue that frame onto the
    /// stump of the abandoned one.
    #[test]
    fn a_gap_in_the_sequence_discards_the_frame_being_assembled() {
        let t = CallTicket::mint();
        let mut seal = TrackSeal::derive(&t.key_b64, false, Track::Screen).unwrap();
        let mut open = TrackOpen::derive(&t.key_b64, true, Track::Screen).unwrap();
        let abandoned = vec![1u8; 5000];
        let fresh = vec![2u8; 3000];
        let first = seal.seal_cells_sized(&abandoned, 1024).unwrap();
        assert!(first.len() >= 5);
        let second = seal.seal_cells_sized(&fresh, 1024).unwrap();
        // Two cells of the first frame arrive; the rest never do.
        assert_eq!(open.open_cell(&first[0]).unwrap(), None);
        assert_eq!(open.open_cell(&first[1]).unwrap(), None);
        let mut out = None;
        for cell in &second {
            out = open.open_cell(cell).unwrap();
        }
        assert_eq!(out, Some(fresh));
    }

    #[test]
    fn interrupted_fragment_sequence_is_discarded() {
        let t = CallTicket::mint();
        let mut seal = TrackSeal::derive(&t.key_b64, true, Track::Screen).unwrap();
        let mut open = TrackOpen::derive(&t.key_b64, false, Track::Screen).unwrap();

        let big: Vec<u8> = vec![1u8; 3 * MAX_CELL_PLAINTEXT];
        let cells = seal.seal_cells(&big).unwrap();
        assert!(open.open_cell(&cells[0]).unwrap().is_none());
        // A replayed/garbage cell mid-stream clears the partial buffer.
        assert!(open.open_cell(&cells[0]).is_err());
        // The rest of the message no longer reassembles into the original.
        let mut tail = None;
        for c in &cells[1..] {
            tail = open.open_cell(c).unwrap();
        }
        assert_ne!(tail, Some(big));
    }

    #[test]
    fn control_messages_round_trip_constant_size() {
        let t = CallTicket::mint();
        let mut seal = TrackSeal::derive(&t.key_b64, false, Track::Control).unwrap();
        let mut open = TrackOpen::derive(&t.key_b64, true, Track::Control).unwrap();

        let on = ControlMsg::TrackOn {
            track: Track::Camera as u8,
        };
        let kf = ControlMsg::KeyframeReq {
            track: Track::Screen as u8,
        };
        let w1 = on.seal(&mut seal).unwrap();
        let w2 = kf.seal(&mut seal).unwrap();
        assert_eq!(w1.len(), w2.len()); // constant wire size
        assert_eq!(ControlMsg::open(&mut open, &w1).unwrap(), on);
        assert_eq!(ControlMsg::open(&mut open, &w2).unwrap(), kf);
    }

    #[test]
    fn screen_audio_cell_is_constant_size_and_fits() {
        let t = CallTicket::mint();
        let mut enc = codec::Encoder::audio_stereo_cbr(SAMPLE_RATE, SCREEN_AUDIO_BITRATE).unwrap();
        let mut seal = TrackSeal::derive(&t.key_b64, true, Track::ScreenAudio).unwrap();
        let mut out = [0u8; crate::call::PADDED_PLAINTEXT];

        let loud: Vec<i16> = (0..SCREEN_AUDIO_SAMPLES)
            .map(|i| (((i * 5417) % 65536) as i32 - 32768) as i16)
            .collect();
        let n_loud = enc.encode(&loud, &mut out).unwrap();
        let w1 = seal
            .seal_padded(&out[..n_loud], SCREEN_AUDIO_PLAINTEXT)
            .unwrap();

        let silent = [0i16; SCREEN_AUDIO_SAMPLES];
        let n_silent = enc.encode(&silent, &mut out).unwrap();
        let w2 = seal
            .seal_padded(&out[..n_silent], SCREEN_AUDIO_PLAINTEXT)
            .unwrap();

        assert_eq!(w1.len(), w2.len());
        assert!(n_loud + CELL_HEADER <= SCREEN_AUDIO_PLAINTEXT, "{n_loud}B");
    }

    #[test]
    fn video_codec_round_trips_and_screen_mode_works() {
        for content in [video::Content::Camera, video::Content::Screen] {
            let mut enc = video::Encoder::realtime(content).unwrap();
            let mut dec = video::Decoder::new().unwrap();
            let (w, h) = (320usize, 240usize);
            let mut decoded = 0;
            for i in 0..12u32 {
                let mut i420 = vec![128u8; w * h * 3 / 2];
                for y in 0..h {
                    for x in 0..w {
                        i420[y * w + x] = ((x + y) as u32 + i * 16) as u8;
                    }
                }
                let frame = video::Frame {
                    width: w,
                    height: h,
                    i420,
                };
                let encoded = enc.encode(&frame).unwrap();
                if encoded.is_empty() {
                    continue;
                }
                if let Some(out) = dec.decode(&encoded).unwrap() {
                    assert_eq!((out.width, out.height), (w, h));
                    decoded += 1;
                }
            }
            assert!(decoded >= 8, "{content:?}: only {decoded} frames decoded");
        }
    }

    #[test]
    fn encoder_rejects_malformed_frames() {
        let mut enc = video::Encoder::realtime(video::Content::Camera).unwrap();
        // Odd dimensions.
        assert!(enc
            .encode(&video::Frame {
                width: 321,
                height: 240,
                i420: vec![0; 321 * 240 * 3 / 2],
            })
            .is_err());
        // Wrong buffer size.
        assert!(enc
            .encode(&video::Frame {
                width: 320,
                height: 240,
                i420: vec![0; 100],
            })
            .is_err());
    }

    #[test]
    fn forced_keyframes_decode_on_a_fresh_decoder() {
        let mut enc = video::Encoder::realtime(video::Content::Camera).unwrap();
        let (w, h) = (320usize, 240usize);
        let frame = |seed: u8| video::Frame {
            width: w,
            height: h,
            i420: vec![seed; w * h * 3 / 2],
        };
        // Warm the encoder past its initial IDR.
        for i in 0..5 {
            let _ = enc.encode(&frame(i * 30)).unwrap();
        }
        // A fresh decoder can't join mid-stream…
        let mut late = video::Decoder::new().unwrap();
        let delta = enc.encode(&frame(200)).unwrap();
        let got = late.decode(&delta).unwrap_or(None);
        assert!(got.is_none(), "delta frame must not decode from cold");
        // …until the sender forces an IDR (what KeyframeReq triggers).
        enc.force_keyframe();
        let idr = enc.encode(&frame(210)).unwrap();
        assert!(late.decode(&idr).unwrap().is_some());
    }
}
