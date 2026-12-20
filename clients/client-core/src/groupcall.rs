//! Group-call engine: a full mesh of the 1:1 call's blind relay rooms.
//!
//! Design (why a mesh and not a server mixer/SFU):
//!
//! * **Zero relay changes, zero new crypto.** Every participant pair runs one ordinary
//!   two-member blind room ([`crate::call`]) with its own random id + key, minted by the
//!   pair's *owner* (the lexicographically smaller identity key — see
//!   the v2 group-call offer) and carried only inside that pair's Double Ratchet
//!   session. Each leg therefore inherits the 1:1 call's security wholesale: E2E
//!   XChaCha20-Poly1305 under per-direction HKDF keys, strictly-increasing AEAD-bound
//!   sequence numbers, constant-size CBR frames at constant cadence, and a relay that
//!   never learns identities. An N-member relay room would have needed sender-tagged
//!   frames, per-sender key distribution, and fan-out logic on the server — all new
//!   attack surface; the mesh needs none of it.
//! * **Latency: one relay hop**, identical to a 1:1 call. Audio is encoded **once** per
//!   20 ms tick and sealed per leg (an XChaCha seal is ~µs; the Opus encode dominates).
//! * **Cost is client upload**: N-1 constant-rate voice streams (~112 kb/s each with
//!   padding). Fine for voice at the group sizes Sona targets. This module is the
//!   voice-only engine (group screen sharing off, and the engine an older member runs);
//!   screen shares in a group call are the group media engine's (`media::group`), still
//!   over this mesh: each share encoded once, sent in full only to the members who have
//!   it on their stage and as a ~1 fps thumbnail to the rest. No camera: a camera mesh
//!   would multiply megabit streams by every member.
//! * **Membership changes are free.** A joiner mints/receives fresh pair tickets; a
//!   leaver's legs simply die. No shared group key to rotate, so there is nothing a
//!   removed member can keep decrypting.
//!
//! Mixing: each leg gets its own Opus decoder and a short jitter queue; every tick the
//! engine pops at most one frame per leg, sums into i32, saturates to i16, and plays out.
//! A leg with an empty queue contributes silence for that tick (same as 1:1 packet loss).

use std::collections::HashMap;

use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};

use crate::call::{
    codec, AudioIo, CallKeys, CallMedia, CallWireEvent, OPUS_BITRATE, PADDED_PLAINTEXT,
    SAMPLES_PER_FRAME, SAMPLE_RATE,
};
use crate::{ClientError, Result};

/// Max buffered playout frames per leg (200 ms): enough to ride out a real network
/// hiccup, small enough that a slow leg can't build audible lag before frames are
/// dropped. Was 60 ms, which is under one round of ordinary internet jitter — the leg
/// ran dry, and a leg that runs dry contributes silence to the mix.
const JITTER_FRAMES: usize = 10;

/// Frames a leg must hold before it is mixed at all, and again after it runs dry (60 ms).
///
/// Without a cushion a leg alternates one-frame-then-nothing forever: the mix pops
/// everything it has on the tick it arrives, finds nothing on the next, and the peer is
/// heard as a chop on every syllable. The same cushion the 1:1 shells keep in front of
/// the sound card, applied where the group mix does its own popping.
const JITTER_PREFILL: usize = 3;

/// One pair leg handed to the engine: an already-joined room plus the pair's ticket
/// material. `caller` = we minted the ticket (we are the pair's owner) and picks the
/// HKDF direction labels, exactly as in a 1:1 call.
pub struct GroupLeg {
    /// The peer's ratchet-authenticated identity key (who this leg reaches).
    pub peer_key: String,
    pub media: CallMedia,
    pub key_b64: String,
    pub caller: bool,
}

/// Session events surfaced to the shell/UI, per peer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GroupCallEvent {
    /// This peer's leg is up and audio is flowing both ways.
    PeerConnected { peer_key: String },
    /// This peer's leg ended (hangup, drop, or room dissolved).
    PeerLeft { peer_key: String },
    /// The engine exited (stop signal or fatal local error).
    Ended,
}

/// Per-leg engine state. The socket itself lives in a pump task; the engine owns only
/// what the tick loop needs.
struct LegState {
    peer_key: String,
    keys: CallKeys,
    decoder: codec::Decoder,
    /// Sealed-frame writer toward the pump task (unbounded: a stalled socket must never
    /// block the 20 ms capture tick for everyone else).
    out_tx: UnboundedSender<Vec<u8>>,
    /// Decoded frames awaiting playout (jitter queue, capped at [`JITTER_FRAMES`]).
    playout: std::collections::VecDeque<[i16; SAMPLES_PER_FRAME]>,
    /// Whether this leg's queue has built its [`JITTER_PREFILL`] cushion. False until it
    /// has, and again from the moment it runs dry.
    playing: bool,
    /// The peer's socket is in the room (stream only then — same rule as 1:1).
    peer_here: bool,
    connected_reported: bool,
    /// When this leg's last voice frame opened. A leg that has been heard and then hears
    /// nothing for [`crate::media::PEER_SILENCE_DROP`] is dead, as in a 1:1 call: muted
    /// members still send encoded silence on every leg.
    heard_at: Option<tokio::time::Instant>,
}

/// Drive one leg's socket: forward sealed frames out, room events in. Owns the
/// `CallMedia`; exits (and closes the socket) when the engine drops the leg or the
/// room dies.
fn spawn_leg_pump(
    mut media: CallMedia,
    leg_id: u64,
    in_tx: UnboundedSender<(u64, CallWireEvent)>,
    mut out_rx: UnboundedReceiver<Vec<u8>>,
) {
    tokio::spawn(async move {
        loop {
            tokio::select! {
                out = out_rx.recv() => match out {
                    Some(wire) => {
                        if media.send_lossy(wire).await.is_err() {
                            let _ = in_tx.send((leg_id, CallWireEvent::Closed));
                            break;
                        }
                    }
                    None => break, // engine dropped the leg
                },
                ev = media.next_event() => {
                    let ev = ev.unwrap_or(CallWireEvent::Closed);
                    let done = matches!(ev, CallWireEvent::Closed | CallWireEvent::PeerLeft);
                    if in_tx.send((leg_id, ev)).is_err() || done {
                        break;
                    }
                }
            }
        }
        media.close().await;
    });
}

/// Per-peer playout gain for a group call, in percent, keyed by peer identity key.
///
/// Shared with the shell, which owns the durable copy (a listener's volume for someone
/// is remembered between calls) and writes through to this while a call is running. A
/// peer with no entry plays at [`crate::call::GAIN_UNITY`], so an empty map is exactly
/// "everyone as sent" and the common case allocates nothing.
///
/// Keyed by identity key rather than username: a leg exists before its username has
/// been resolved out of history, and the key is what both ends of that lookup agree on.
#[derive(Clone, Default)]
pub struct PeerGains(std::sync::Arc<std::sync::Mutex<HashMap<String, u32>>>);

impl PeerGains {
    /// Gain for one peer, defaulting to unity. Never panics on a poisoned lock — a
    /// volume control is not worth taking a call down for.
    pub fn get(&self, peer_key: &str) -> u32 {
        self.0
            .lock()
            .ok()
            .and_then(|m| m.get(peer_key).copied())
            .unwrap_or(crate::call::GAIN_UNITY)
    }

    /// Set one peer's gain. Unity is stored rather than removed: the map is tiny, and a
    /// present-and-unity entry is how "this was explicitly set back to normal" stays
    /// distinguishable from "never touched" for anything that later iterates it.
    pub fn set(&self, peer_key: &str, percent: u32) {
        if let Ok(mut m) = self.0.lock() {
            m.insert(peer_key.to_string(), percent.min(crate::call::GAIN_MAX));
        }
    }
}

/// Run a group call until hangup: encode local audio once per tick, seal + send per
/// leg, decode + mix inbound legs. Legs arrive dynamically on `legs_rx` (people join
/// mid-call); the channel closing does **not** end the call — only `stop` (local
/// hangup / lock) does, because a participant may sit alone waiting for others.
pub async fn run_group_call(
    mut legs_rx: UnboundedReceiver<GroupLeg>,
    mut audio: impl AudioIo,
    mut stop: tokio::sync::watch::Receiver<bool>,
    muted: std::sync::Arc<std::sync::atomic::AtomicBool>,
    gains: PeerGains,
    events: UnboundedSender<GroupCallEvent>,
) -> Result<()> {
    let mut enc =
        codec::Encoder::voip_mono_cbr(SAMPLE_RATE, OPUS_BITRATE).map_err(ClientError::Crypto)?;

    let (in_tx, mut in_rx) = unbounded_channel::<(u64, CallWireEvent)>();
    let mut legs: HashMap<u64, LegState> = HashMap::new();
    let mut next_leg_id: u64 = 0;
    let mut legs_open = true;

    let mut capture = [0i16; SAMPLES_PER_FRAME];
    let mut opus_buf = [0u8; PADDED_PLAINTEXT];
    let mut playout = [0i16; SAMPLES_PER_FRAME];
    let mut decode_buf = [0i16; SAMPLES_PER_FRAME];

    // Absolute-deadline send clock, as in 1:1 — and it matters more here, not less: one
    // slipped cadence chops every leg of the mesh at once. See [`crate::call::VoicePacer`].
    let mut pacer = crate::call::VoicePacer::new();
    // The last tick read the microphone (some leg's peer was here, and we were not muted).
    let mut reading_mic = false;

    loop {
        tokio::select! {
            _ = stop.changed() => break,

            leg = legs_rx.recv(), if legs_open => match leg {
                Some(leg) => {
                    // A newer room for a peer this engine already has a leg to: the pair is
                    // moving (the shell moves a pair only while its peer has never been
                    // heard on the current room — `group_legs`, `group_recover`). The old
                    // leg goes, its socket with it, and no `PeerLeft`: the pair is not
                    // gone, it moved. A leg the peer has been heard on stays, and the
                    // newcomer is dropped: the pair works where it is.
                    if let Some((&old, current)) =
                        legs.iter().find(|(_, l)| l.peer_key == leg.peer_key)
                    {
                        if current.heard_at.is_some() {
                            continue;
                        }
                        legs.remove(&old);
                    }
                    let keys = CallKeys::derive(&leg.key_b64, leg.caller)?;
                    let decoder = codec::Decoder::mono(SAMPLE_RATE).map_err(ClientError::Crypto)?;
                    let (out_tx, out_rx) = unbounded_channel();
                    let id = next_leg_id;
                    next_leg_id += 1;
                    spawn_leg_pump(leg.media, id, in_tx.clone(), out_rx);
                    legs.insert(id, LegState {
                        peer_key: leg.peer_key,
                        keys,
                        decoder,
                        out_tx,
                        playout: std::collections::VecDeque::new(),
                        playing: false,
                        peer_here: false,
                        connected_reported: false,
                        heard_at: None,
                    });
                }
                None => legs_open = false, // shell dropped the sender; call runs on
            },

            Some((id, ev)) = in_rx.recv() => {
                let Some(leg) = legs.get_mut(&id) else { continue };
                match ev {
                    CallWireEvent::Joined { peers, .. } => leg.peer_here = peers >= 2,
                    CallWireEvent::PeerJoined => leg.peer_here = true,
                    CallWireEvent::Frame(wire) => {
                        // Bad frames are dropped, never fatal: the relay is untrusted
                        // and must not be able to kill a call by injecting garbage.
                        if let Ok(opus_bytes) = leg.keys.open_frame(&wire) {
                            leg.heard_at = Some(tokio::time::Instant::now());
                            if leg.decoder.decode(&opus_bytes, &mut decode_buf).is_ok() {
                                if !leg.connected_reported {
                                    leg.connected_reported = true;
                                    let _ = events.send(GroupCallEvent::PeerConnected {
                                        peer_key: leg.peer_key.clone(),
                                    });
                                }
                                if leg.playout.len() >= JITTER_FRAMES {
                                    leg.playout.pop_front();
                                }
                                leg.playout.push_back(decode_buf);
                            }
                        }
                    }
                    CallWireEvent::PeerLeft | CallWireEvent::Closed => {
                        let leg = legs.remove(&id).expect("checked above");
                        let _ = events.send(GroupCallEvent::PeerLeft { peer_key: leg.peer_key });
                    }
                }
            }

            slot = pacer.tick() => {
                // ── Legs whose path died silently: gone, as if the relay had said so (the
                //    shell's owner re-offers a fresh room for a leg that drops). Dropping one
                //    closes its socket. ──
                let silent: Vec<u64> = legs
                    .iter()
                    .filter(|(_, l)| {
                        l.heard_at
                            .is_some_and(|at| at.elapsed() >= crate::media::PEER_SILENCE_DROP)
                    })
                    .map(|(id, _)| *id)
                    .collect();
                for id in silent {
                    if let Some(leg) = legs.remove(&id) {
                        crate::media::note_process_wide(format!(
                            "group leg to {} let go: nothing heard from the peer for {} s",
                            leg.peer_key.get(..8).unwrap_or(&leg.peer_key),
                            crate::media::PEER_SILENCE_DROP.as_secs()
                        ));
                        let _ = events.send(GroupCallEvent::PeerLeft { peer_key: leg.peer_key });
                    }
                }
                // ── Capture → encode once → seal per live leg. ──
                let here = legs.values().any(|l| l.peer_here);
                let is_muted = muted.load(std::sync::atomic::Ordering::Relaxed);
                let was_reading = std::mem::replace(&mut reading_mic, here && !is_muted);
                if here {
                    // Queued from before the gap the resync just closed (a starved task), or
                    // while the microphone was not read — nobody here (the ring before the
                    // first answer; every leg dropped) or muted, while the shell's capture ran
                    // on: latency, not audio. This loop ticks throughout (it mixes), so no
                    // resync comes to trim it, and read a frame a tick the ring stays full
                    // for the rest of the call (as in `media::group::engine`).
                    if slot.resync || (!is_muted && !was_reading) {
                        audio.drop_stale_capture();
                    }
                    if is_muted || !audio.read_frame(&mut capture) {
                        capture = [0i16; SAMPLES_PER_FRAME];
                    }
                    let n = enc.encode(&capture, &mut opus_buf).map_err(ClientError::Crypto)?;
                    for leg in legs.values_mut().filter(|l| l.peer_here) {
                        // Sealing is per-leg (own key, own sequence); a failed send just
                        // means the pump died — its Closed event will reap the leg.
                        let _ = leg.out_tx.send(leg.keys.seal_frame(&opus_buf[..n])?);
                    }
                }
                // ── Mix one playout frame per leg with buffered audio. ──
                let mut mix = [0i32; SAMPLES_PER_FRAME];
                let mut any = false;
                for leg in legs.values_mut() {
                    if !leg.playing {
                        leg.playing = leg.playout.len() >= JITTER_PREFILL;
                    }
                    if !leg.playing {
                        continue; // still building its cushion — silence, briefly, once
                    }
                    if leg.playout.is_empty() {
                        leg.playing = false; // ran dry: re-cushion rather than stutter
                    }
                    if let Some(mut frame) = leg.playout.pop_front() {
                        // Per-peer volume *before* the sum, which is the only place it
                        // can go: once legs are mixed there is no separating them again.
                        crate::call::apply_gain(&mut frame, gains.get(&leg.peer_key));
                        any = true;
                        for (m, s) in mix.iter_mut().zip(frame.iter()) {
                            *m += *s as i32;
                        }
                    }
                }
                if any {
                    for (out, m) in playout.iter_mut().zip(mix.iter()) {
                        *out = (*m).clamp(i16::MIN as i32, i16::MAX as i32) as i16;
                    }
                    audio.write_frame(&playout);
                }
            }
        }
    }

    // Dropping the leg states closes every out_tx; each pump task exits and closes its
    // socket. Keys zeroize on drop (CallKeys).
    drop(legs);
    let _ = events.send(GroupCallEvent::Ended);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::call::CallTicket;

    /// Mixing math: sum + saturate, silence for empty queues.
    #[test]
    fn mix_sums_and_saturates() {
        let a = [i16::MAX; 4];
        let b = [1000i16; 4];
        let mut mix = [0i32; 4];
        for s in [&a[..], &b[..]] {
            for (m, v) in mix.iter_mut().zip(s.iter()) {
                *m += *v as i32;
            }
        }
        let out: Vec<i16> = mix
            .iter()
            .map(|m| (*m).clamp(i16::MIN as i32, i16::MAX as i32) as i16)
            .collect();
        assert_eq!(out, vec![i16::MAX; 4]); // saturated, no wraparound
    }

    /// One peer turned down does not touch anybody else in the mix.
    #[test]
    fn per_peer_gain_applies_only_to_that_peer() {
        let gains = PeerGains::default();
        gains.set("loud-peer", 50);
        assert_eq!(gains.get("loud-peer"), 50);
        assert_eq!(gains.get("someone-else"), crate::call::GAIN_UNITY);

        // The mix, as the engine does it: gain per leg, then sum.
        let mut mix = [0i32; SAMPLES_PER_FRAME];
        for (key, level) in [("loud-peer", 1000i16), ("someone-else", 1000i16)] {
            let mut frame = [level; SAMPLES_PER_FRAME];
            crate::call::apply_gain(&mut frame, gains.get(key));
            for (m, s) in mix.iter_mut().zip(frame.iter()) {
                *m += *s as i32;
            }
        }
        assert_eq!(
            mix[0],
            250 + 1000,
            "turning one peer down must not move the other"
        );
    }

    /// A muted peer contributes nothing, and the rest of the call carries on.
    #[test]
    fn a_muted_peer_leaves_the_mix_untouched() {
        let gains = PeerGains::default();
        gains.set("muted", 0);
        let mut frame = [12_345i16; SAMPLES_PER_FRAME];
        crate::call::apply_gain(&mut frame, gains.get("muted"));
        assert!(frame.iter().all(|&s| s == 0));
    }

    /// Every pair leg is keyed independently: a frame sealed for one leg neither opens
    /// on another leg nor replays on its own leg.
    #[test]
    fn legs_are_cryptographically_independent() {
        let t_ab = CallTicket::mint();
        let t_ac = CallTicket::mint();
        // A is the owner (caller=true) on both of its legs.
        let mut a_to_b = CallKeys::derive(&t_ab.key_b64, true).unwrap();
        let mut b_from_a = CallKeys::derive(&t_ab.key_b64, false).unwrap();
        let mut c_from_a = CallKeys::derive(&t_ac.key_b64, false).unwrap();

        let wire = a_to_b.seal_frame(&[9u8; 40]).unwrap();
        // C cannot open B's leg even though both frames carry A's voice.
        assert!(c_from_a.open_frame(&wire).is_err());
        // B opens it once; a relayed replay is rejected.
        assert_eq!(b_from_a.open_frame(&wire).unwrap(), vec![9u8; 40]);
        assert!(b_from_a.open_frame(&wire).is_err());
    }

    /// The wire format on a group leg is byte-compatible with a 1:1 voice call
    /// (constant size, lossy-classified) — the relay cannot tell them apart.
    #[test]
    fn group_leg_frames_look_like_v1_voice() {
        let t = CallTicket::mint();
        let mut k = CallKeys::derive(&t.key_b64, true).unwrap();
        let wire = k.seal_frame(&[5u8; 60]).unwrap();
        assert_eq!(wire.len(), crate::call::WIRE_FRAME);
        assert!(protocol_types::quicwire::lossy_ok(&wire));
    }
}
