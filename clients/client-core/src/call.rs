//! Voice-call engine: end-to-end encrypted, relay-routed, traffic-analysis-resistant.
//!
//! Design (why it looks like this):
//!
//! * **Relay-routed, never peer-to-peer.** P2P (ICE/STUN) hands each party the other's
//!   IP address and adds a large unauthenticated network surface. Sona's posture is
//!   metadata-minimal, so media flows through the self-hosted relay's blind call rooms
//!   (`/v1/call/{id}`): the relay pairs two anonymous sockets by a random id and forwards
//!   opaque frames. Latency cost is one relay hop.
//! * **Signaling rides the Double Ratchet.** The v2 offer (logical IDs plus a random
//!   128-bit media-room id and random 32-byte call key) travels inside the existing E2E
//!   session — authenticated,
//!   forward-secret, invisible to the server. Whoever can decrypt the offer *is* the
//!   callee; the relay never learns identities (joining a room takes only the id, which
//!   is a capability token).
//! * **Per-direction frame keys.** HKDF-SHA256 over the call key with distinct labels for
//!   caller→callee and callee→caller, so the two streams can never collide nonces. Keys
//!   live only in call memory and die on hangup — compromise later reveals nothing.
//! * **Frames.** 20 ms of 48 kHz mono Opus, **CBR** (VBR would leak speech patterns in
//!   frame sizes), padded to a constant [`PADDED_PLAINTEXT`] bytes, sealed with
//!   XChaCha20-Poly1305 under a counter nonce. The wire shows a constant-size frame at a
//!   constant cadence — silence and mute included — so the relay/network learns "a call
//!   is happening" and nothing else. Sequence numbers are AEAD-bound, and each is
//!   accepted at most once — enforced by a sliding [`REPLAY_WINDOW`] rather than by
//!   demanding they arrive in order, because voice rides QUIC unreliable datagrams and
//!   reordering there is the network working normally, not an attack.

use base64::{engine::general_purpose::STANDARD_NO_PAD, Engine as _};
use chacha20poly1305::{
    aead::{Aead, KeyInit},
    XChaCha20Poly1305, XNonce,
};
use hkdf::Hkdf;
use rand::RngCore;
use sha2::Sha256;
use zeroize::{Zeroize, Zeroizing};

use crate::{ClientError, Result};

// The transport lives next door (see `crate::callmedia`), re-exported here so
// `call::CallMedia` stays the one public path to it.
pub use crate::callmedia::{CallMedia, CallWireEvent, CellSender, LossySender};

/// Minimal safe wrapper over libopus (`opusic-sys` — maintained bindings; the previous
/// ecosystem wrapper crates sit on an unmaintained `-sys`). Only what the engine needs:
/// a mono VoIP encoder pinned to CBR, and a mono decoder. All `unsafe` for calls lives
/// in these ~60 lines so it can be audited in one sitting.
pub mod codec;

/// Audio format: one frame = 20 ms of 48 kHz mono.
pub const SAMPLE_RATE: u32 = 48_000;
pub const CHANNELS: u16 = 1;
pub const SAMPLES_PER_FRAME: usize = 960; // 48_000 * 0.020
/// Opus bitrate. CBR: a 20 ms frame is a constant size regardless of content.
///
/// 32 kbit/s, and the increase from 24 is **free**. Every frame is padded to
/// [`PADDED_PLAINTEXT`] before sealing, so 24 kbit/s and 32 kbit/s put exactly the same
/// number of bytes on the wire — 254 bytes of payload room is over 100 kbit/s, and the
/// codec was using a quarter of it. The extra bits buy headroom for the in-band FEC
/// enabled in [`codec::Encoder::voip_mono_cbr`] and better speech besides.
pub const OPUS_BITRATE: i32 = 32_000;

/// Packet loss, in percent, the encoder is told to protect against.
///
/// Opus spends bits on FEC in proportion to this; at zero (the libopus default) enabling
/// in-band FEC is a no-op. Measured on a real pair of machines 2026-08-02: one direction
/// delivered 226–242 frames of every 250 while the other delivered 251 of 251 — call it
/// 4–10 % one-way loss, which is entirely ordinary on a home uplink and exactly what this
/// exists for.
///
/// A fixed figure rather than the peer's measured rate: the encoder would need the *far*
/// end's loss to adapt, which means a control cell and a protocol round. Ten percent
/// costs a little quality on a clean link and covers a bad one; the wire is unchanged
/// either way.
const EXPECT_PACKET_LOSS: i32 = 10;
/// Playout gain, in percent, that means "exactly what was sent". Volume controls are
/// carried as percentages end to end: they come from a slider, they are shown to
/// someone as a number, and an integer that reads the same in the UI, the wire of a
/// Tauri command and the vault cannot drift the way a rounded float would.
pub const GAIN_UNITY: u32 = 100;
/// The loudest a listener may make someone. Past roughly this, a normalised voice
/// clips instead of getting louder, so the slider stops where the benefit does.
pub const GAIN_MAX: u32 = 200;

/// The amplitude multiplier a slider percentage means.
///
/// **Not linear.** A percentage that multiplies amplitude directly is a poor volume
/// control: loudness is roughly logarithmic, so a linear slider does almost nothing
/// across its top half and everything in a narrow band near the bottom, and "200 %"
/// is only +6 dB — much less than the word suggests. Squaring the ratio spreads the
/// same numbers over twice the decibel range, so the slider moves the sound about
/// evenly along its length and the ends mean something:
///
/// ```text
///     0 %  →  silence          50 %  →  0.25x  (-12 dB)
///    25 %  →  0.06x (-24 dB)  100 %  →  1.00x  (unchanged, exactly)
///                             200 %  →  4.00x  (+12 dB)
/// ```
///
/// The percentage stays the thing shown, stored and sent — it is what a person
/// reasons about — and this is the only place it becomes a number to multiply by.
pub fn gain_factor(percent: u32) -> f32 {
    let r = percent.min(GAIN_MAX) as f32 / GAIN_UNITY as f32;
    r * r
}

/// Scale 20 ms of playout in place. `GAIN_UNITY` is a no-op and costs nothing.
///
/// Saturating, in `i32`: a boosted loud frame *will* reach the rails, and wrapping
/// there turns a peak into a full-scale sign flip — which is not "a bit distorted",
/// it is a click on every peak.
pub fn apply_gain(frame: &mut [i16; SAMPLES_PER_FRAME], percent: u32) {
    if percent == GAIN_UNITY {
        return;
    }
    if percent == 0 {
        frame.fill(0);
        return;
    }
    let g = gain_factor(percent);
    for s in frame.iter_mut() {
        *s = (*s as f32 * g).clamp(i16::MIN as f32, i16::MAX as f32) as i16;
    }
}

/// Every plaintext frame is padded to exactly this many bytes before sealing, so the
/// ciphertext (and the wire frame) is constant-size. Leaves codec headroom.
pub const PADDED_PLAINTEXT: usize = 256;
/// Wire frame: `seq(8) || ciphertext(PADDED_PLAINTEXT + 16 tag)`.
pub const WIRE_FRAME: usize = 8 + PADDED_PLAINTEXT + 16;

/// How far behind the highest accepted sequence a frame may still be opened
/// ([`CallKeys::open_frame`]). 64 frames = 1.28 s, one `u64` of history.
///
/// Generous next to any reordering a network produces, and it costs nothing to be:
/// anything this late is past the jitter buffer's deepest setting and would be discarded
/// on arrival anyway. The bound exists so the history stays one machine word, not
/// because 1.28 s of reordering is expected.
pub const REPLAY_WINDOW: u64 = 64;

/// The secret material minted by the caller and sent inside the ratchet.
pub struct CallTicket {
    /// 128-bit random room id, hex — the capability to join the relay room.
    pub call_id: String,
    /// 32-byte random call key, base64 — the root of both directions' frame keys.
    pub key_b64: String,
}

impl CallTicket {
    /// Mint a fresh call: random id + random key from OS entropy.
    pub fn mint() -> CallTicket {
        let mut id = [0u8; 16];
        rand::rngs::OsRng.fill_bytes(&mut id);
        let mut key = [0u8; 32];
        rand::rngs::OsRng.fill_bytes(&mut key);
        let ticket = CallTicket {
            call_id: id.iter().map(|b| format!("{b:02x}")).collect(),
            key_b64: STANDARD_NO_PAD.encode(key),
        };
        key.zeroize();
        ticket
    }

    /// Strictly validate an untrusted media capability before it can create a ring or
    /// be interpolated into a relay URL.
    pub fn valid(call_id: &str, key_b64: &str) -> bool {
        if !crate::callstate::valid_call_id(call_id) || key_b64.len() != 43 {
            return false;
        }
        let Ok(mut key) = STANDARD_NO_PAD.decode(key_b64) else {
            return false;
        };
        let valid = key.len() == 32 && STANDARD_NO_PAD.encode(&key) == key_b64;
        key.zeroize();
        valid
    }
}

/// Per-direction AEAD keys derived from the call key. `caller: true` on the side that
/// minted the offer. Zeroized on drop.
pub struct CallKeys {
    seal_key: [u8; 32],
    open_key: [u8; 32],
    send_seq: u64,
    /// Highest sequence accepted from the peer. `None` until the first frame opens.
    recv_last: Option<u64>,
    /// Which of the [`REPLAY_WINDOW`] sequences below `recv_last` have already been
    /// accepted — bit *i* is `recv_last - 1 - i`. See [`CallKeys::open_frame`].
    recv_seen: u64,
}

impl Drop for CallKeys {
    fn drop(&mut self) {
        self.seal_key.zeroize();
        self.open_key.zeroize();
    }
}

const INFO_CALLER: &[u8] = b"sona-call-v1 caller->callee";
const INFO_CALLEE: &[u8] = b"sona-call-v1 callee->caller";

impl CallKeys {
    pub fn derive(key_b64: &str, caller: bool) -> Result<CallKeys> {
        let raw = Zeroizing::new(
            STANDARD_NO_PAD
                .decode(key_b64)
                .map_err(|_| ClientError::Crypto("bad call key".into()))?,
        );
        if raw.len() != 32 {
            return Err(ClientError::Crypto("bad call key length".into()));
        }
        let hk = Hkdf::<Sha256>::new(None, &raw);
        let mut a = [0u8; 32];
        let mut b = [0u8; 32];
        hk.expand(INFO_CALLER, &mut a)
            .map_err(|e| ClientError::Crypto(e.to_string()))?;
        hk.expand(INFO_CALLEE, &mut b)
            .map_err(|e| ClientError::Crypto(e.to_string()))?;
        let (seal_key, open_key) = if caller { (a, b) } else { (b, a) };
        Ok(CallKeys {
            seal_key,
            open_key,
            send_seq: 0,
            recv_last: None,
            recv_seen: 0,
        })
    }

    /// Nonce for a sequence number: 16 zero bytes + the counter, big-endian. Directions
    /// use distinct keys, so identical counters can never collide.
    fn nonce(seq: u64) -> [u8; 24] {
        let mut n = [0u8; 24];
        n[16..].copy_from_slice(&seq.to_be_bytes());
        n
    }

    /// Seal one encoded audio frame into a constant-size wire frame.
    pub fn seal_frame(&mut self, opus: &[u8]) -> Result<Vec<u8>> {
        if opus.len() > PADDED_PLAINTEXT - 2 {
            return Err(ClientError::Crypto("audio frame too large".into()));
        }
        let seq = self.send_seq;
        self.send_seq += 1;
        // Constant-size plaintext: len(2, BE) || opus || zero padding.
        let mut plain = Zeroizing::new(vec![0u8; PADDED_PLAINTEXT]);
        plain[..2].copy_from_slice(&(opus.len() as u16).to_be_bytes());
        plain[2..2 + opus.len()].copy_from_slice(opus);

        let cipher = XChaCha20Poly1305::new((&self.seal_key).into());
        let ct = cipher
            .encrypt(
                XNonce::from_slice(&Self::nonce(seq)),
                chacha20poly1305::aead::Payload {
                    msg: &plain,
                    aad: &seq.to_be_bytes(),
                },
            )
            .map_err(|_| ClientError::Crypto("seal failed".into()))?;

        let mut wire = Vec::with_capacity(WIRE_FRAME);
        wire.extend_from_slice(&seq.to_be_bytes());
        wire.extend_from_slice(&ct);
        Ok(wire)
    }

    /// Open a wire frame from the peer: authenticate, reject replays, return the Opus
    /// payload.
    ///
    /// Anti-replay is a sliding **window**, not a high-water mark. It used to be the
    /// latter — "sequence numbers must strictly increase; TCP ordering makes any
    /// regression an attack or a bug, not reordering" — and that was true of the
    /// WebSocket transport it was written for. Voice has since moved to QUIC
    /// **unreliable datagrams** (see [`crate::quicmedia`]), where reordering is ordinary
    /// network behaviour, and against a high-water mark it is not merely tolerated badly,
    /// it is amplified: one datagram arriving early advances the mark, and then every
    /// frame still in flight behind it is rejected as a replay. A reorder of depth five
    /// costs 100 ms of audio in one stroke — which is exactly the size of gap that drains
    /// a jitter buffer and is heard as a chop.
    ///
    /// The window is the standard construction (RFC 3711 / RFC 4303): accept anything
    /// ahead of the mark, accept anything within [`REPLAY_WINDOW`] behind it that has not
    /// been seen, reject everything else. A genuine replay is still rejected — the
    /// property that matters is "each sequence is accepted at most once", and ordering
    /// was never what enforced it. The AEAD binds `seq`, so a frame cannot be moved
    /// within the window by anyone who does not hold the key.
    pub fn open_frame(&mut self, wire: &[u8]) -> Result<Vec<u8>> {
        self.open_frame_seq(wire).map(|(_, opus)| opus)
    }

    /// As [`CallKeys::open_frame`], but also returning the frame's sequence number.
    ///
    /// The receiver needs it to see *which* frames are missing, which is what drives
    /// FEC recovery ([`codec::Decoder::decode_fec`]): a gap of exactly one, with the
    /// frame after it in hand, is recoverable from the copy that frame carries.
    pub fn open_frame_seq(&mut self, wire: &[u8]) -> Result<(u64, Vec<u8>)> {
        if wire.len() != WIRE_FRAME {
            return Err(ClientError::Crypto("bad frame size".into()));
        }
        let seq = u64::from_be_bytes(wire[..8].try_into().expect("8 bytes"));
        if let Some(last) = self.recv_last {
            if seq <= last {
                let back = last - seq;
                if back >= REPLAY_WINDOW {
                    return Err(ClientError::Crypto(
                        "call frame outside replay window".into(),
                    ));
                }
                // `back == 0` is `last` itself, which is always already seen.
                if back == 0 || self.recv_seen & (1 << (back - 1)) != 0 {
                    return Err(ClientError::Crypto("replayed call frame".into()));
                }
            }
        }
        let cipher = XChaCha20Poly1305::new((&self.open_key).into());
        let plain = Zeroizing::new(
            cipher
                .decrypt(
                    XNonce::from_slice(&Self::nonce(seq)),
                    chacha20poly1305::aead::Payload {
                        msg: &wire[8..],
                        aad: &seq.to_be_bytes(),
                    },
                )
                .map_err(|_| ClientError::Crypto("frame authentication failed".into()))?,
        );
        let len = u16::from_be_bytes(plain[..2].try_into().expect("2 bytes")) as usize;
        if len > PADDED_PLAINTEXT - 2 {
            return Err(ClientError::Crypto("bad frame length".into()));
        }
        self.mark_seen(seq);
        Ok((seq, plain[2..2 + len].to_vec()))
    }

    /// Record `seq` as accepted, sliding the window forward when it is ahead of the mark.
    fn mark_seen(&mut self, seq: u64) {
        match self.recv_last {
            // Ahead of the mark: shift the history down by the jump and set the bit for
            // the old mark, which is now `jump` places behind the new one. A jump of a
            // whole window (a long freeze, or the first frame) clears the history — every
            // sequence behind it is out of the window anyway.
            Some(last) if seq > last => {
                let jump = seq - last;
                self.recv_seen = if jump >= REPLAY_WINDOW {
                    0
                } else {
                    (self.recv_seen << jump) | (1 << (jump - 1))
                };
                self.recv_last = Some(seq);
            }
            // Behind the mark and previously unseen (open_frame checked): fill it in.
            Some(last) => self.recv_seen |= 1 << (last - seq - 1),
            None => {
                self.recv_seen = 0;
                self.recv_last = Some(seq);
            }
        }
    }
}

/// Platform audio hookup. The engine pulls capture frames and pushes playout frames;
/// the shell backs this with real devices (cpal), tests with buffers. Runs on the call
/// task — implementations must not block (use ring buffers to the audio callbacks).
pub trait AudioIo: Send + 'static {
    /// Fill `buf` with the next 20 ms of captured audio. Return `false` when no capture
    /// is available (device warming up, muted at the source) — the engine sends encoded
    /// silence so the wire cadence never changes.
    fn read_frame(&mut self, buf: &mut [i16; SAMPLES_PER_FRAME]) -> bool;
    /// Hand 20 ms of decoded peer audio to the playout path.
    fn write_frame(&mut self, frame: &[i16; SAMPLES_PER_FRAME]);
    /// Frames still queued toward the speaker, when the implementation knows.
    ///
    /// Drives packet-loss concealment: the engine only synthesises a replacement frame
    /// once playout has genuinely run dry, so a burst that arrives late (rather than
    /// never) is played as sent instead of being padded into a longer, drifting stream.
    /// `None` — the default, and what the test doubles report — means "unknown", and
    /// concealment stays off.
    fn playout_queued(&self) -> Option<usize> {
        None
    }

    /// Throw away capture that queued up while nothing was reading it.
    ///
    /// The microphone is opened when the call is *placed*, not when it is answered, so a
    /// caller's capture ring spends the whole ring-out full to the brim of audio from
    /// before anyone was listening. Sending that at the moment the callee answers does
    /// not lose it — it welds a ring's worth of latency (120 ms on the desktop shell)
    /// onto every word for the rest of the call. Same reasoning after a
    /// [`VoicePacer`] resync: what is queued is from before the gap.
    ///
    /// Default no-op — a shell with no queue to speak of has nothing stale to drop.
    fn drop_stale_capture(&mut self) {}
}

/// The 20 ms send clock, shared by every session loop that owns a voice cadence.
///
/// A call has exactly one hard real-time obligation: put fifty 20 ms frames on the wire
/// every second, for as long as it lasts. The microphone produces exactly that many —
/// its rate is a crystal, not a preference — and the peer's speaker consumes exactly
/// that many. Miss the rate by even a percent and both ends of that sentence break at
/// once: the capture ring backs up and starts evicting the speaker's own words, and the
/// peer's playout runs dry and pads the difference with silence.
///
/// `tokio::time::interval` cannot hold that rate, and this is the bug the loops shipped
/// with. `MissedTickBehavior::Delay` re-bases the schedule on the tick that was *late*,
/// so time lost to a stall is subtracted from the cadence and never given back: one
/// 200 ms hitch while the callee's phone is answering — Telecom, the foreground service,
/// the UI waking — permanently costs ten frames a second's worth of phase for the rest
/// of the call, and the loop settles at a hair under 50 fps forever after. Measured from
/// the outside that is exactly the reported fault: choppy but intelligible, worse on the
/// leg that was busier at answer time (usually the callee, hence "the caller hears the
/// recipient chopping"), and different on every call because the stall that caused it is.
///
/// `MissedTickBehavior::Burst` holds the rate but has no ceiling: a device that suspends
/// for thirty seconds wakes owing 1 500 frames and sends them as fast as it can encode.
///
/// So: absolute deadlines advanced by exactly one period, a bounded catch-up
/// ([`VoicePacer::MAX_CATCHUP`]) so a real stall is worked off frame by frame, and a
/// resync past that so a suspend costs one gap instead of a flood.
pub(crate) struct VoicePacer {
    /// Reset in place rather than re-created per tick: this is polled on every pass of a
    /// `select!` that also carries video cells, and a fresh timer registration per poll
    /// is a cost the 20 ms budget does not have to pay.
    sleep: std::pin::Pin<Box<tokio::time::Sleep>>,
    next: tokio::time::Instant,
    resyncs: u64,
}

/// What one [`VoicePacer::tick`] says about the schedule it just served.
pub(crate) struct PacerTick {
    /// The schedule was too far behind to work off and was re-based on now. Whatever the
    /// capture path has queued is from before the gap.
    pub(crate) resync: bool,
}

impl VoicePacer {
    pub(crate) const PERIOD: std::time::Duration = std::time::Duration::from_millis(20);
    /// 160 ms. Beyond this the loop was not "late", it was not running: give up on the
    /// backlog rather than machine-gun it onto the wire.
    const MAX_CATCHUP: u32 = 8;

    pub(crate) fn new() -> VoicePacer {
        // Due immediately: the first frame should not cost the call a period.
        let next = tokio::time::Instant::now();
        VoicePacer {
            sleep: Box::pin(tokio::time::sleep_until(next)),
            next,
            resyncs: 0,
        }
    }

    /// Wait for the next frame slot.
    ///
    /// Cancel-safe, which is not optional — this is a `select!` arm that loses the race
    /// to every incoming frame. A dropped future leaves both the deadline and the timer
    /// exactly as they were, so nothing about the schedule depends on who won.
    pub(crate) async fn tick(&mut self) -> PacerTick {
        (&mut self.sleep).await;
        let now = tokio::time::Instant::now();
        // Advance from the deadline that was due, never from now: that is the whole
        // difference between holding 50 fps and drifting below it.
        self.next += Self::PERIOD;
        let resync = self.next + Self::PERIOD * Self::MAX_CATCHUP < now;
        if resync {
            self.next = now + Self::PERIOD;
            self.resyncs += 1;
        }
        self.sleep.as_mut().reset(self.next);
        PacerTick { resync }
    }

    /// How many times the schedule has been abandoned rather than caught up. Non-zero
    /// means this device stopped running its call for longer than a sixth of a second.
    #[cfg(test)]
    pub(crate) fn resyncs(&self) -> u64 {
        self.resyncs
    }
}

/// Tracks which sequence numbers have arrived, so a one-frame hole can be filled from
/// the FEC copy inside the frame that follows it.
///
/// This is the receive-side half of in-band FEC, and without it the encoder's LBRR bits
/// are paid for and thrown away. Opus carries a copy of the *previous* frame only, so
/// exactly one thing is recoverable: a gap of one, discovered when its successor lands.
/// Longer gaps fall through to concealment ([`Conceal`]), which is what they had before.
#[derive(Default)]
pub(crate) struct FecGap {
    /// The sequence the next in-order frame would carry.
    next: Option<u64>,
}

impl FecGap {
    /// Note an arrival. `true` when exactly one frame is missing immediately before
    /// `seq`, so the caller should run [`codec::Decoder::decode_fec`] on this frame's
    /// payload *before* decoding it normally.
    ///
    /// Reordering is not a gap: a frame that arrives behind the mark (the replay window
    /// admits those now) leaves the expectation alone rather than pretending the stream
    /// jumped backwards.
    pub(crate) fn arrived(&mut self, seq: u64) -> bool {
        let recover = match self.next {
            Some(next) => seq == next + 1,
            None => false, // first frame of the call: nothing is missing before it
        };
        if self.next.is_none_or(|next| seq >= next) {
            self.next = Some(seq + 1);
        }
        recover
    }
}

/// Voice frames the peer sent that this device decoded — real audio, not concealment.
///
/// Separate from the shell's `play.push`, which counts everything handed to the speaker
/// and therefore includes the engine's own concealed frames. That conflation made the
/// five-second report read high by exactly the amount the call was struggling, which is
/// the worst possible direction for it to be wrong in.
pub static FRAMES_DECODED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// …of which were rebuilt from the FEC copy in the following frame rather than received.
pub static FRAMES_RECOVERED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Voice frames this device sealed and handed to the transport.
///
/// The other end of the comparison: with both logs side by side, "we sent 250 and they
/// decoded 230" is loss on the wire, and "we sent 230" is loss in here. Nothing before
/// this could tell those apart, and a whole round was spent reasoning around the gap.
///
/// In a group call on the group media engine (`media::group`) this and the counts above
/// are per leg: one frame sent to each member, one decoded from each — about 250 × the
/// members heard or spoken to, every five seconds. (`run_group_call`, the engine with the
/// group-share flag off, counts nothing here.)
pub static FRAMES_SENT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

// These four are **monotonic for the life of the process** and must stay that way. The
// shell reports them as differences against a baseline it snapshots when a call's audio
// starts, so a counter that goes backwards does not produce a small number, it produces
// `u64::MAX` minus one. There was briefly a `reset_frame_counters()` here, called as each
// session began, to stop a re-dial's first window inheriting the previous call's tail;
// it reset them *after* the shell had already taken its baseline, and the next log read
// `sent 18446744073709550462`. The overlap it was solving is worth one slightly high
// window; this is not the way to solve it.

/// Voice ticks between transport reports — five seconds, matching the shell's own voice
/// line so the two halves of a call's diagnosis line up in the log.
pub const TRANSPORT_STATS_TICKS: u32 = 250;

/// The transport's own account of the live leg, for the shell to print. `None` on
/// transports that keep no such thing (WebSocket).
///
/// A global for the same reason the frame counters are: the numbers are produced deep in
/// the session loop and consumed by the audio thread's periodic report, and threading a
/// logger through the engine to carry one diagnostic string would be a worse trade than
/// this is.
pub static TRANSPORT_STATS: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// Publish the transport's latest self-report (see [`TRANSPORT_STATS`]).
pub(crate) fn publish_transport_stats(line: Option<String>) {
    if let Ok(mut slot) = TRANSPORT_STATS.lock() {
        *slot = line;
    }
}

/// Take the transport's latest self-report, clearing it so a dead leg stops reprinting a
/// stale line.
pub fn take_transport_stats() -> Option<String> {
    TRANSPORT_STATS.lock().ok().and_then(|mut s| s.take())
}

/// Voice frames that arrived from the peer and could not be opened, process-wide.
///
/// Diagnostics only, and deliberately a global: the shell's audio thread prints the
/// five-second voice report and this is the one number in it that only the engine can
/// see. "Nothing arrives" and "everything arrives and is rejected" are different faults
/// with identical symptoms, and until now only the give-up path (E-7) ever told them
/// apart — a call that limped along instead of failing outright never reported it at all.
pub static FRAMES_UNOPENED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Note one frame the peer sent that did not open.
pub(crate) fn note_unopened() {
    FRAMES_UNOPENED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

/// Note one frame decoded from the peer, and whether FEC had to rebuild it.
pub(crate) fn note_decoded(recovered: bool) {
    FRAMES_DECODED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    if recovered {
        FRAMES_RECOVERED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Note one frame sealed and handed to the transport.
pub(crate) fn note_sent() {
    FRAMES_SENT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

/// Playout-gap tracking shared by the v1 and v2 session loops.
///
/// One tick of the session loop is one 20 ms frame of playout. When a tick passes with
/// no voice frame from the peer *and* the shell's playout queue has run dry, the gap is
/// real (not a late burst) and gets a concealed frame instead of a hole — see
/// [`codec::Decoder::conceal`].
#[derive(Default)]
pub(crate) struct Conceal {
    /// A voice frame arrived since the previous tick.
    got_frame: bool,
    /// Nothing is concealed before the first real frame: a call that has not started
    /// carrying audio yet must stay quiet, not hum.
    seen_any: bool,
    /// Consecutive concealed frames, so a peer that has gone away for good does not
    /// generate an endless synthesised stream.
    run: u16,
}

impl Conceal {
    /// 300 ms. Past that this is not jitter and libopus has faded to silence anyway.
    const MAX_RUN: u16 = 15;

    pub(crate) fn on_frame(&mut self) {
        self.got_frame = true;
        self.seen_any = true;
        self.run = 0;
    }

    /// Call once per tick: `true` when playout wants a concealed frame.
    pub(crate) fn tick(&mut self, playout_queued: Option<usize>) -> bool {
        if std::mem::take(&mut self.got_frame) || !self.seen_any || self.run >= Self::MAX_RUN {
            return false;
        }
        if playout_queued != Some(0) {
            return false; // still frames in flight toward the speaker (or unknown)
        }
        self.run += 1;
        true
    }
}

/// Session-level events surfaced to the shell/UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CallEvent {
    /// Both parties are in the room; audio is flowing.
    Connected,
    /// The peer hung up (or its connection died).
    PeerLeft,
    /// The session ended (stop signal, socket close, or fatal error).
    Ended,
}

/// Live-session controls shared with the shell: flip `muted` any time (the wire keeps
/// its cadence — mute is invisible on the network); send `true` on `stop` to hang up.
pub struct CallControls {
    pub muted: std::sync::Arc<std::sync::atomic::AtomicBool>,
    pub stop: tokio::sync::watch::Sender<bool>,
}

/// Run a full-duplex call over a joined room until hangup/peer-loss. Owns the codec
/// state; emits [`CallEvent`]s. `caller` picks the key direction and must match the
/// offer side.
pub async fn run_call(
    mut media: CallMedia,
    key_b64: &str,
    caller: bool,
    mut audio: impl AudioIo,
    mut stop: tokio::sync::watch::Receiver<bool>,
    muted: std::sync::Arc<std::sync::atomic::AtomicBool>,
    events: tokio::sync::mpsc::UnboundedSender<CallEvent>,
) -> Result<()> {
    let mut keys = CallKeys::derive(key_b64, caller)?;
    let mut enc =
        codec::Encoder::voip_mono_cbr(SAMPLE_RATE, OPUS_BITRATE).map_err(ClientError::Crypto)?;
    let mut dec = codec::Decoder::mono(SAMPLE_RATE).map_err(ClientError::Crypto)?;

    let mut capture = [0i16; SAMPLES_PER_FRAME];
    let mut playout = [0i16; SAMPLES_PER_FRAME];
    let mut opus_buf = [0u8; PADDED_PLAINTEXT];
    // Stream only once the peer is present (frames sent into an empty room are dropped
    // by the relay anyway — this just avoids burning CPU while ringing).
    let mut peer_here = false;
    let mut connected_sent = false;
    let mut conceal = Conceal::default();
    let mut fec = FecGap::default();
    let mut recovered = [0i16; SAMPLES_PER_FRAME];

    // The wire, off the cadence. See [`CallMedia::lossy_sender`]: on the WebSocket
    // transport a send is a TCP write *and* flush behind a mutex the reliable path also
    // takes, and awaiting that here is 20 ms of budget spent on the network's schedule
    // instead of the microphone's.
    let lossy = media.lossy_sender();
    let mut pacer = VoicePacer::new();

    loop {
        tokio::select! {
            // Biased for the same reason the v2 loop is (see `crate::media`): voice is
            // the only thing here on a hard cadence, and left to `select!`'s coin flip a
            // busy peer wins often enough to push the tick around.
            biased;

            _ = stop.changed() => break,
            slot = pacer.tick(), if peer_here => {
                // The peer answered after a ring-out, or this task was starved: what the
                // microphone has queued is from before that and is pure latency now.
                if slot.resync {
                    audio.drop_stale_capture();
                }
                // Capture (zeros when muted or unavailable) → Opus CBR → seal → wire.
                if muted.load(std::sync::atomic::Ordering::Relaxed)
                    || !audio.read_frame(&mut capture)
                {
                    capture = [0i16; SAMPLES_PER_FRAME];
                }
                let n = enc
                    .encode(&capture, &mut opus_buf)
                    .map_err(ClientError::Crypto)?;
                let wire = keys.seal_frame(&opus_buf[..n])?;
                if !lossy.send(wire) {
                    let _ = events.send(CallEvent::Ended);
                    return Ok(());
                }
                note_sent();
                // Nothing arrived this tick and the speaker has run dry: conceal.
                if conceal.tick(audio.playout_queued()) && dec.conceal(&mut playout).is_ok() {
                    audio.write_frame(&playout);
                }
            }
            ev = media.next_event() => match ev? {
                CallWireEvent::Joined { peers, .. } => {
                    peer_here = peers >= 2;
                    if peer_here && !connected_sent {
                        connected_sent = true;
                        let _ = events.send(CallEvent::Connected);
                    }
                }
                CallWireEvent::PeerJoined => {
                    peer_here = true;
                    if !connected_sent {
                        connected_sent = true;
                        let _ = events.send(CallEvent::Connected);
                    }
                }
                CallWireEvent::Frame(wire) => {
                    // A frame that fails to authenticate/replay-check is dropped, not
                    // fatal: the relay is untrusted and must not be able to kill a call
                    // by injecting garbage. Counted, though — see `FRAMES_UNOPENED`.
                    let opened = keys.open_frame_seq(&wire);
                    if opened.is_err() {
                        note_unopened();
                    }
                    if let Ok((seq, opus_bytes)) = opened {
                        // Exactly one frame missing before this one: the copy inside it
                        // rebuilds the hole, and it goes to the speaker first.
                        if fec.arrived(seq) && dec.decode_fec(&opus_bytes, &mut recovered).is_ok() {
                            note_decoded(true);
                            conceal.on_frame();
                            audio.write_frame(&recovered);
                        }
                        if dec.decode(&opus_bytes, &mut playout).is_ok() {
                            note_decoded(false);
                            conceal.on_frame();
                            audio.write_frame(&playout);
                        }
                    }
                }
                CallWireEvent::PeerLeft => {
                    let _ = events.send(CallEvent::PeerLeft);
                    break;
                }
                CallWireEvent::Closed => break,
            },
        }
    }
    media.close().await;
    let _ = events.send(CallEvent::Ended);
    Ok(())
}

#[cfg(test)]
mod tests;
