//! Voice on a group leg: `groupcall::run_group_call`'s, leg for leg — the same keys, the
//! same v1 frames, the same jitter queue and mix — plus what a capable peer's share is
//! steered by: how late our voice arrives at it is its report's business, and how late
//! its voice arrives here is ours (`ControlMsg::VideoAck`'s `voice`, `lo`, `gap`).
//!
//! A leg whose peer never showed `gshare1` gets exactly what `run_group_call` sends it: one
//! sealed v1 frame per tick while its peer is in the room, nothing else
//! (`media::group::engine`). The mix is the voice-only engine's — a short jitter queue per
//! leg with a three-frame cushion, one frame popped per leg per tick, summed with each
//! member's gain and saturated — with one difference: **a queue keeps what the link has
//! lately needed and gives the rest back** ([`jitter`]).
//!
//! `run_group_call`'s queue keeps whatever depth it settled at: frames arrive at fifty a
//! second and leave at fifty, so a burst — every frame of a moment's delay arriving at once
//! — fills it, and it stays full, up to its cap of 200 ms, for the rest of the call. In a
//! voice-only call bursts are rare (`group_share.rs`'s baseline: a pair's lateness hardly
//! moves, p50 ≈ max). A share makes them routine: a refused trial, a keyframe, a size
//! change each put a moment's queue in the sharer's uplink, its voice to every viewer
//! arrives in a clump, and every viewer then heard the sharer 120 ms later than before for
//! good (measured, the smoke test's first run: sharer → viewers p50 = p90 = max = 222 ms
//! against 102 ms with nobody sharing, its uplink's queue back at p95 24 ms).
//!
//! So a frame is given back — the two at the front played as one with a crossfade (20 ms
//! shorter, no click), never across a transient (one of the two much louder than the other:
//! a word's onset, a click) — whenever the queue has held more than its cushion at every
//! tick of 200 ms ([`jitter::DRAIN_EVERY`]). The first version's cushion was always the
//! three frames it starts with; a link that stalls ~100 ms every few seconds and hands the
//! backlog over in a burst (Wi-Fi, mobile) was drained to it within a second after each
//! stall and dropped out at the next — every stall, all call (`jitter/measure.rs`: 27–30
//! dropouts in 100 s, where `run_group_call`'s queue has none after its first). Now
//! ([`jitter`]) a queue that has run dry 4 times within 15 s is on a link that stalls again
//! and again: if the queue can hold what the worst stall of the last 15 s needs, it gives
//! nothing back (as `run_group_call`'s) and, having run dry, plays again only once it holds
//! that; 10 s without a frame later than the starting cushion rides out, and it is the
//! first version's queue again. (Stalls longer than the queue holds are not ridden out at
//! any depth: keeping it for them only added delay — the most-watched sharer on WebSocket
//! with three shares, p90 at the cap.) A share's clumps (a few within seconds, then none
//! for ten) and a one-off do not drain it that often: the first version's queue exactly.
//! (Measured on the real engine, not the model: an attempt that kept a clump's depth
//! 20 s once it had been seen twice put the sharer's voice at p90 221 ms in the smoke test,
//! against 102 ms, with as many dropouts — a share's clumps are rare enough that holding
//! their depth costs most of the window and buys nothing.)

use crate::call::{codec, CallKeys, SAMPLES_PER_FRAME, SAMPLE_RATE};
use crate::groupcall::PeerGains;
use crate::{ClientError, Result};

mod jitter;

use jitter::Jitter;

/// One leg's voice, both ways.
pub(super) struct LegVoice {
    keys: CallKeys,
    decoder: codec::Decoder,
    /// Decoded frames waiting for the mix.
    pub(super) queue: Jitter,
    /// When the last voice frame opened. A leg heard and then silent for
    /// [`crate::media::PEER_SILENCE_DROP`] is dead (muted members send encoded silence).
    pub(super) heard_at: Option<tokio::time::Instant>,
    /// The peer was reported connected (its first frame decoded).
    pub(super) connected: bool,
    /// What a report says of the peer's voice: frames opened (wrapping), the least
    /// `arrival − nominal send time` since the last report, when the last one opened.
    /// Timed against this leg's own start: only differences count.
    pub(super) heard: u32,
    pub(super) lo: Option<i32>,
    pub(super) at: Option<std::time::Instant>,
    epoch: std::time::Instant,
    buf: [i16; SAMPLES_PER_FRAME],
}

impl LegVoice {
    pub(super) fn new(key_b64: &str, caller: bool, epoch: std::time::Instant) -> Result<LegVoice> {
        Ok(LegVoice {
            keys: CallKeys::derive(key_b64, caller)?,
            decoder: codec::Decoder::mono(SAMPLE_RATE).map_err(ClientError::Crypto)?,
            queue: Jitter::new(),
            heard_at: None,
            connected: false,
            heard: 0,
            lo: None,
            at: None,
            epoch,
            buf: [0; SAMPLES_PER_FRAME],
        })
    }

    /// Seal this tick's frame for the leg (its own key, its own sequence).
    pub(super) fn seal(&mut self, opus: &[u8]) -> Result<Vec<u8>> {
        self.keys.seal_frame(opus)
    }

    /// A v1 frame from the peer. Bad frames are dropped, never fatal (the relay is
    /// untrusted). `true` if it opened and decoded into the leg's queue.
    pub(super) fn arrived(&mut self, wire: &[u8]) -> bool {
        let Ok((seq, opus)) = self.keys.open_frame_seq(wire) else {
            crate::call::note_unopened();
            return false;
        };
        self.heard_at = Some(tokio::time::Instant::now());
        // How this frame's arrival compares with when a frame of its number is due: the
        // peer steers its share by how far that slips (`media::uplink`).
        let now_ms = self.epoch.elapsed().as_millis() as u64;
        let offset = now_ms as i64 - seq as i64 * 20;
        let offset = offset.clamp(i32::MIN as i64, i32::MAX as i64) as i32;
        self.heard = self.heard.wrapping_add(1);
        self.lo = Some(self.lo.map_or(offset, |lo| lo.min(offset)));
        self.at = Some(std::time::Instant::now());
        if self.decoder.decode(&opus, &mut self.buf).is_err() {
            return false;
        }
        crate::call::note_decoded(false);
        // (And the queue sizes its cushion by how that slips: see `jitter`.)
        self.queue.push(self.buf, offset, now_ms);
        true
    }
}

/// One playout frame from every leg's queue, each at its member's gain, summed and
/// saturated into `out`. `false` if no leg had anything (nothing to play).
pub(super) fn mix<'a>(
    legs: impl Iterator<Item = (&'a str, &'a mut LegVoice)>,
    gains: &PeerGains,
    out: &mut [i16; SAMPLES_PER_FRAME],
) -> bool {
    let mut sum = [0i32; SAMPLES_PER_FRAME];
    let mut any = false;
    for (peer_key, voice) in legs {
        if let Some(mut frame) = voice.queue.pop() {
            crate::call::apply_gain(&mut frame, gains.get(peer_key));
            any = true;
            for (m, s) in sum.iter_mut().zip(frame.iter()) {
                *m += *s as i32;
            }
        }
    }
    if any {
        for (o, m) in out.iter_mut().zip(sum.iter()) {
            *o = (*m).clamp(i16::MIN as i32, i16::MAX as i32) as i16;
        }
    }
    any
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::call::CallTicket;

    /// A leg is mixed only once it holds its cushion, and re-cushions when it runs dry —
    /// `run_group_call`'s queue exactly.
    #[test]
    fn a_leg_is_mixed_after_its_cushion_and_cushions_again_when_dry() {
        let t = CallTicket::mint();
        let epoch = std::time::Instant::now();
        let mut tx = LegVoice::new(&t.key_b64, true, epoch).unwrap();
        let mut rx = LegVoice::new(&t.key_b64, false, epoch).unwrap();
        let mut enc =
            codec::Encoder::voip_mono_cbr(SAMPLE_RATE, crate::call::OPUS_BITRATE).expect("encoder");
        let mut opus = [0u8; crate::call::PADDED_PLAINTEXT];
        let mut send = |rx: &mut LegVoice| {
            let n = enc.encode(&[0; SAMPLES_PER_FRAME], &mut opus).unwrap();
            assert!(rx.arrived(&tx.seal(&opus[..n]).unwrap()));
        };
        let gains = PeerGains::default();
        let mut out = [0; SAMPLES_PER_FRAME];
        send(&mut rx);
        send(&mut rx);
        assert!(!mix([("p", &mut rx)].into_iter(), &gains, &mut out));
        send(&mut rx);
        for _ in 0..3 {
            assert!(mix([("p", &mut rx)].into_iter(), &gains, &mut out));
        }
        // Dry: it waits for a new cushion.
        assert!(!mix([("p", &mut rx)].into_iter(), &gains, &mut out));
        send(&mut rx);
        assert!(!mix([("p", &mut rx)].into_iter(), &gains, &mut out));
        assert_eq!(rx.heard, 4);
        assert!(rx.connected || rx.heard_at.is_some());
    }

    /// Never across a transient: a loud frame beside a quiet one waits for a smoother pair.
    #[test]
    fn a_frame_is_not_given_back_across_a_transient() {
        let quiet = [100i16; SAMPLES_PER_FRAME];
        let loud = [4000i16; SAMPLES_PER_FRAME];
        assert!(jitter::smooth(&quiet, &quiet) && jitter::smooth(&loud, &loud));
        assert!(!jitter::smooth(&quiet, &loud) && !jitter::smooth(&loud, &quiet));
        assert!(jitter::smooth(
            &[0; SAMPLES_PER_FRAME],
            &[200; SAMPLES_PER_FRAME]
        ));
    }

    /// The frame given back is crossfaded, not cut: the join is continuous.
    #[test]
    fn a_frame_given_back_is_crossfaded() {
        let a = [1000i16; SAMPLES_PER_FRAME];
        let mut b = [-1000i16; SAMPLES_PER_FRAME];
        jitter::crossfade(&a, &mut b);
        assert_eq!(b[0], 1000);
        assert!(b[SAMPLES_PER_FRAME - 1] < -990);
        assert!(b.windows(2).all(|w| (w[0] as i32 - w[1] as i32).abs() <= 3));
    }
}
