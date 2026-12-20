//! Receiving the peer's shared audio: decode, and conceal what the network lost.
//!
//! Shared audio rides datagrams, and a datagram that is lost is simply never seen. The
//! decoder used to be handed only what arrived, which is two faults at once for every
//! lost packet: twenty milliseconds of the sound are missing, and the frame after the
//! gap is decoded against state that describes the frame before it. On a link that
//! loses a few percent that is a click several times a second — the crackle under
//! every shared video on a bad connection.
//!
//! Cells on one track are numbered consecutively, so a jump in the number says exactly
//! how many are missing. For each one the decoder is asked to *conceal* — libopus
//! extrapolates from its own state and fades over a few frames — and only then given
//! the packet that did arrive. The listener gets a slightly soft stretch in place of a
//! hole, the decoder stays continuous, and the stream keeps its length, which is what
//! lets the receive buffer downstream ride through the loss without noticing.
//!
//! Voice has had the same treatment since its own concealment landed
//! ([`crate::call::Conceal`]), plus in-band FEC; shared audio is music-grade CELT,
//! where Opus has no FEC to offer, so concealment is all there is on the receiving
//! end.

use std::sync::atomic::{AtomicU64, Ordering};

use crate::call::codec;
use crate::call::SAMPLE_RATE;
use crate::{ClientError, Result};

use super::SCREEN_AUDIO_SAMPLES;

/// Frames of the peer's shared audio decoded from packets that arrived, and frames
/// synthesised for packets that did not. Running totals for the shell's diagnostics:
/// `concealed / (decoded + concealed)` is the loss this end actually saw.
pub static SHARE_AUDIO_DECODED: AtomicU64 = AtomicU64::new(0);
pub static SHARE_AUDIO_CONCEALED: AtomicU64 = AtomicU64::new(0);

/// The longest run of lost frames that is concealed (100 ms).
///
/// libopus fades its extrapolation to nothing over about this long, so frames past it
/// would be silence with a decoder call attached. A longer outage is not papered over:
/// the receive buffer runs dry, fades out, and comes back when the audio does.
pub const CONCEAL_MAX: u64 = 5;

/// Decoder for one peer's shared-audio track.
pub struct ShareAudioRx {
    dec: codec::Decoder,
    /// Sequence number of the last packet decoded.
    last: Option<u64>,
    pcm: [i16; SCREEN_AUDIO_SAMPLES],
}

impl ShareAudioRx {
    pub fn new() -> Result<ShareAudioRx> {
        Ok(ShareAudioRx {
            dec: codec::Decoder::stereo(SAMPLE_RATE).map_err(ClientError::Crypto)?,
            last: None,
            pcm: [0; SCREEN_AUDIO_SAMPLES],
        })
    }

    /// One packet that opened, with the sequence number of its cell. `play` is called
    /// once per 20 ms frame to hand on, in order: concealment for whatever was lost
    /// before this packet, then the packet itself.
    ///
    /// Packets must be offered in increasing sequence order, which the track's opener
    /// already guarantees (it refuses anything not ahead of the last cell it took).
    pub fn accept(
        &mut self,
        seq: u64,
        opus: &[u8],
        mut play: impl FnMut(&[i16; SCREEN_AUDIO_SAMPLES]),
    ) {
        if let Some(last) = self.last {
            let lost = seq.saturating_sub(last).saturating_sub(1);
            for _ in 0..lost.min(CONCEAL_MAX) {
                if self.dec.conceal(&mut self.pcm).is_ok() {
                    SHARE_AUDIO_CONCEALED.fetch_add(1, Ordering::Relaxed);
                    play(&self.pcm);
                }
            }
        }
        // Remembered whether or not it decodes: a packet that arrived and was garbage
        // was still not *lost*, and concealing for it on the next one would lengthen
        // the stream.
        self.last = Some(seq);
        if self.dec.decode(opus, &mut self.pcm).is_ok() {
            SHARE_AUDIO_DECODED.fetch_add(1, Ordering::Relaxed);
            play(&self.pcm);
        }
    }
}

/// The peer's shared audio, decoded and not yet handed to the sink because the sink was
/// busy — the decode thread holds it while the shell scales and hands over a frame, and
/// the loop that receives this audio carries the voice tick, which must not wait for that.
/// What is here goes with the next packet, 20 ms on.
///
/// Never for long, and never into another share: what has waited past [`Waiting::STALE`]
/// is dropped rather than played late, and the peer's share audio switching off or on
/// empties it ([`Waiting::clear`]) — kept, it would start the next share with up to
/// [`Waiting::MAX`] frames of the last one's sound.
pub(crate) struct Waiting {
    frames: std::collections::VecDeque<(std::time::Instant, [i16; SCREEN_AUDIO_SAMPLES])>,
}

impl Waiting {
    /// Frames held at most (160 ms); the oldest goes first.
    pub(crate) const MAX: usize = 8;
    /// The longest a frame may have waited and still be played.
    pub(crate) const STALE: std::time::Duration = std::time::Duration::from_millis(100);

    pub(crate) fn new() -> Waiting {
        Waiting {
            frames: std::collections::VecDeque::with_capacity(Waiting::MAX),
        }
    }

    pub(crate) fn push(&mut self, pcm: &[i16; SCREEN_AUDIO_SAMPLES], now: std::time::Instant) {
        if self.frames.len() >= Waiting::MAX {
            self.frames.pop_front();
        }
        self.frames.push_back((now, *pcm));
    }

    /// Hand `play` every frame still fresh enough, in order; drop the rest.
    pub(crate) fn drain(
        &mut self,
        now: std::time::Instant,
        mut play: impl FnMut(&[i16; SCREEN_AUDIO_SAMPLES]),
    ) {
        for (at, pcm) in self.frames.drain(..) {
            if now.saturating_duration_since(at) <= Waiting::STALE {
                play(&pcm);
            }
        }
    }

    pub(crate) fn clear(&mut self) {
        self.frames.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::SCREEN_AUDIO_BITRATE;

    #[test]
    fn waiting_audio_is_bounded_and_never_played_stale() {
        let t0 = std::time::Instant::now();
        let frame = |n: i16| [n; SCREEN_AUDIO_SAMPLES];
        let ms = |n: u64| t0 + std::time::Duration::from_millis(n);
        let mut w = Waiting::new();
        for n in 0..10 {
            w.push(&frame(n), ms(20 * n as u64));
        }
        // Eight at most, the newest kept (from 40 ms); at 200 ms those from 40, 60 and 80
        // ms are past `STALE` and go unplayed.
        let mut played = Vec::new();
        w.drain(ms(200), |pcm| played.push(pcm[0]));
        assert_eq!(played, vec![5, 6, 7, 8, 9]);
        // Emptied by draining, and by `clear` (a share switching off or on).
        w.drain(ms(200), |_| panic!("played twice"));
        w.push(&frame(1), ms(300));
        w.clear();
        w.drain(ms(300), |_| panic!("a cleared frame played"));
    }

    fn tone_frame(n: usize) -> [i16; SCREEN_AUDIO_SAMPLES] {
        let mut f = [0i16; SCREEN_AUDIO_SAMPLES];
        for i in 0..SCREEN_AUDIO_SAMPLES / 2 {
            let t = (n * SCREEN_AUDIO_SAMPLES / 2 + i) as f32;
            let v = (9000.0 * (std::f32::consts::TAU * 440.0 * t / 48_000.0).sin()) as i16;
            f[2 * i] = v;
            f[2 * i + 1] = v;
        }
        f
    }

    /// How far from a clean tone the worst 20 ms of `pcm` is: the share of a window's
    /// energy that is *not* the 440 Hz it should be, for the worst window.
    ///
    /// A sample-to-sample step does not measure this. libopus overlaps every frame it
    /// decodes with the one before, so even a stream with packets simply missing has no
    /// hard edges in it — the worst step is the slope of the sine either way. What a
    /// closed-up gap does have is a phase jump, which is a burst of energy everywhere
    /// except at the tone: precisely what is heard as a click.
    fn roughness(pcm: &[i16]) -> f32 {
        let n = SCREEN_AUDIO_SAMPLES / 2;
        let left: Vec<f32> = pcm.chunks(2).map(|p| p[0] as f32).collect();
        let mut worst = 0f32;
        // Half-overlapped, so a splice is never hidden on a window boundary.
        for start in (0..left.len().saturating_sub(n)).step_by(n / 2) {
            let (mut cc, mut ss, mut cs, mut xc, mut xs, mut total) =
                (0f32, 0f32, 0f32, 0f32, 0f32, 0f32);
            for i in 0..n {
                let w = 0.5 - 0.5 * (std::f32::consts::TAU * i as f32 / n as f32).cos();
                let a = std::f32::consts::TAU * 440.0 * (start + i) as f32 / 48_000.0;
                let (c, s, x) = (w * a.cos(), w * a.sin(), w * left[start + i]);
                cc += c * c;
                ss += s * s;
                cs += c * s;
                xc += x * c;
                xs += x * s;
                total += x * x;
            }
            // Least-squares fit of the window to one sinusoid; what it explains is tone.
            let det = cc * ss - cs * cs;
            let (a, b) = ((xc * ss - xs * cs) / det, (xs * cc - xc * cs) / det);
            let explained = a * xc + b * xs;
            if total > 1.0 {
                worst = worst.max(((total - explained) / total).max(0.0));
            }
        }
        worst
    }

    fn run(drop: impl Fn(u64) -> bool, conceal: bool) -> (Vec<i16>, usize) {
        let mut enc = codec::Encoder::audio_stereo_cbr(SAMPLE_RATE, SCREEN_AUDIO_BITRATE).unwrap();
        let mut rx = ShareAudioRx::new().unwrap();
        let mut plain = codec::Decoder::stereo(SAMPLE_RATE).unwrap();
        let (mut out, mut frames) = (Vec::new(), 0usize);
        let mut buf = [0u8; 512];
        for seq in 0..100u64 {
            let n = enc.encode(&tone_frame(seq as usize), &mut buf).unwrap();
            if drop(seq) {
                continue;
            }
            if conceal {
                rx.accept(seq, &buf[..n], |pcm| {
                    out.extend_from_slice(pcm);
                    frames += 1;
                });
            } else {
                // What the receiver did before: decode what arrives, nothing else.
                let mut pcm = [0i16; SCREEN_AUDIO_SAMPLES];
                plain.decode(&buf[..n], &mut pcm).unwrap();
                out.extend_from_slice(&pcm);
                frames += 1;
            }
        }
        (out, frames)
    }

    #[test]
    fn a_lost_packet_is_concealed_and_the_stream_keeps_its_length() {
        let lossy = |seq: u64| seq % 10 == 7; // one in ten
        let (clean, clean_frames) = run(|_| false, true);
        let (healed, healed_frames) = run(lossy, true);
        let (holed, holed_frames) = run(lossy, false);
        assert_eq!(clean_frames, 100);
        assert_eq!(healed_frames, 100, "every lost frame must be stood in for");
        assert_eq!(holed_frames, 90);

        // The point of it: a tone with a tenth of its packets missing stays a tone once
        // concealed, and does not when the gaps are simply closed up.
        let skip = SCREEN_AUDIO_SAMPLES * 5; // the encoder's own start-up
        let (clean, healed, holed) = (
            roughness(&clean[skip..]),
            roughness(&healed[skip..]),
            roughness(&holed[skip..]),
        );
        eprintln!(
            "share of the worst window that is not the tone — clean {clean:.4}, concealed {healed:.4}, unconcealed {holed:.4}"
        );
        assert!(
            healed < 0.02,
            "concealment left an audible splice: {healed:.4} of the worst window is not tone"
        );
        assert!(
            holed > healed * 5.0,
            "the unconcealed stream was expected to click ({holed:.4} vs {healed:.4}) — if it no longer does, this test has stopped measuring anything"
        );
    }

    #[test]
    fn a_long_outage_is_not_filled_with_seconds_of_synthetic_audio() {
        let (_, frames) = run(|seq| (20..80).contains(&seq), true);
        // 40 arrived; of the 60 lost only the first CONCEAL_MAX are stood in for.
        assert_eq!(frames, 40 + CONCEAL_MAX as usize);
    }

    #[test]
    fn nothing_is_concealed_before_the_first_packet() {
        // The first packet of a share has whatever number the sender had reached.
        let mut enc = codec::Encoder::audio_stereo_cbr(SAMPLE_RATE, SCREEN_AUDIO_BITRATE).unwrap();
        let mut rx = ShareAudioRx::new().unwrap();
        let mut buf = [0u8; 512];
        let n = enc.encode(&tone_frame(0), &mut buf).unwrap();
        let mut frames = 0;
        rx.accept(9_000, &buf[..n], |_| frames += 1);
        assert_eq!(frames, 1);
    }
}
