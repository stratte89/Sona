//! Several captures, one outgoing stream.
//!
//! A share that sends chosen applications rather than the whole machine has one capture
//! per application (often several: a browser opens a stream per tab), each delivering in
//! periods of its own choosing, and one consumer — the call engine — that takes exactly
//! one 20 ms frame per tick of a clock that is none of theirs. Each capture gets a
//! [`Feed`]; the [`Mixer`] sums whatever the feeds have ready.
//!
//! Three things can go wrong between a capture and a tick, and each has an answer here
//! rather than a hole in the audio:
//!
//! * **The tick lands before the next period does.** Two clocks at the same nominal rate
//!   are never in phase. A feed joins the mix only once it holds [`PRIME`] frames, so an
//!   early tick finds a cushion rather than nothing.
//! * **The application stops.** A paused video simply stops producing packets. What is
//!   left over is sent, faded out, and the feed re-primes when the sound comes back —
//!   faded in. Neither edge is a step, and a step is what a click is.
//! * **The capture runs fast.** A capture clocked a little faster than the engine fills
//!   its feed a frame every few minutes. Past [`HIGH`] the surplus is removed by
//!   cross-fading over it, so latency does not creep and nothing is cut mid-waveform.
//!
//! Everything is 48 kHz stereo, interleaved `i16` — the format the share is encoded
//! from, so a backend that asks its platform for exactly that pays for no conversion.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use client_core::media::SCREEN_AUDIO_SAMPLES;

/// One 20 ms frame: interleaved stereo samples.
const FRAME: usize = SCREEN_AUDIO_SAMPLES;

/// Frames a feed must hold before it joins the mix (60 ms).
///
/// Not lower: the engine reads on a wall clock and a capture delivers on a sound card's
/// period, and after a late scheduler pass the engine reads twice in a row. A cushion
/// of one frame turns each of those into a gap.
pub(crate) const PRIME: usize = 3;
/// Queued frames past which a feed is ahead of the engine's clock (160 ms)...
pub(crate) const HIGH: usize = 8;
/// ...and what it is brought back to (80 ms).
pub(crate) const SETTLE: usize = 4;
/// What a feed may hold while nobody is reading it at all (half a second). A capture
/// starts before the engine's first poll, and must not hand over a backlog when it comes.
const CAP: usize = 25;
/// Stereo sample *pairs* an edge is faded over (2 ms).
const FADE: usize = 96;

#[derive(Default)]
struct State {
    buf: VecDeque<i16>,
    /// Holding at least [`PRIME`] frames at some point since it last ran dry.
    primed: bool,
    /// The next frame out is the first after a silence: fade it in.
    fade_in: bool,
    /// The next audio pushed follows a seam (see [`Feed::seam`]): fade it in.
    after_seam: bool,
}

/// One capture's audio on its way to the mix.
#[derive(Default)]
pub(crate) struct Feed {
    state: Mutex<State>,
    /// The capture behind this feed has ended; it leaves the mix once drained.
    closed: AtomicBool,
}

impl Feed {
    /// Append captured audio: interleaved 48 kHz stereo. Called from capture threads.
    pub(crate) fn push(&self, samples: &[i16]) {
        let Ok(mut s) = self.state.lock() else {
            return;
        };
        // Whole stereo pairs only — a stray odd sample would swap the channels of
        // everything after it.
        let from = s.buf.len();
        s.buf.extend(&samples[..samples.len() & !1]);
        if std::mem::take(&mut s.after_seam) {
            let fade = FADE.min((s.buf.len() - from) / 2);
            for k in 0..fade {
                let w = k as f32 / fade as f32;
                let i = from + 2 * k;
                s.buf[i] = (s.buf[i] as f32 * w) as i16;
                s.buf[i + 1] = (s.buf[i + 1] as f32 * w) as i16;
            }
        }
        if s.buf.len() > CAP * FRAME {
            let surplus = s.buf.len() - SETTLE * FRAME;
            s.buf.drain(..surplus - surplus % 2);
            crate::audio::probe::APP_SKIP.add((surplus / FRAME) as u64);
        }
    }

    /// The capture behind this feed is being replaced mid-stream (Windows re-creates its
    /// streams; see `windows_capture.rs`): what is pushed next does not continue what is
    /// queued — a few milliseconds are missing between them. The end of what is queued
    /// is faded out and the start of what comes next faded in, so the join is a dip of a
    /// few milliseconds rather than a step, which is a click.
    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    pub(crate) fn seam(&self) {
        let Ok(mut s) = self.state.lock() else {
            return;
        };
        let pairs = s.buf.len() / 2;
        let fade = FADE.min(pairs);
        for k in 0..fade {
            let w = (fade - 1 - k) as f32 / fade as f32;
            let i = (pairs - fade + k) * 2;
            s.buf[i] = (s.buf[i] as f32 * w) as i16;
            s.buf[i + 1] = (s.buf[i + 1] as f32 * w) as i16;
        }
        s.after_seam = true;
    }

    /// Has the capture behind this feed been declared gone?
    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    pub(crate) fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Relaxed)
    }

    /// The capture is gone. What it already delivered is still played.
    pub(crate) fn close(&self) {
        self.closed.store(true, Ordering::Relaxed);
    }

    /// The capture is gone **and what it delivered is not to be trusted**: discard
    /// everything not yet mixed. For a capture found to be recording the wrong thing.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(crate) fn purge(&self) {
        self.closed.store(true, Ordering::Relaxed);
        if let Ok(mut s) = self.state.lock() {
            s.buf.clear();
        }
    }

    fn finished(&self) -> bool {
        self.closed.load(Ordering::Relaxed)
            && self.state.lock().map(|s| s.buf.is_empty()).unwrap_or(true)
    }

    /// Add this feed's next 20 ms into `acc`. False when it contributed nothing.
    fn take(&self, acc: &mut [i32; FRAME]) -> bool {
        let Ok(mut s) = self.state.lock() else {
            return false;
        };
        let frames = s.buf.len() / FRAME;
        let closed = self.closed.load(Ordering::Relaxed);
        if !s.primed {
            // A closed feed will never reach the cushion; let what it has out.
            let last_of_it = closed && !s.buf.is_empty();
            if frames < PRIME && !last_of_it {
                return false;
            }
            s.primed = true;
            s.fade_in = true;
        }
        let mut out = [0i16; FRAME];
        if frames > HIGH {
            // Running ahead of the engine: remove the surplus by fading from the frame
            // at the front into the one that will be at the front afterwards.
            let skip = (frames - SETTLE) * FRAME;
            for (i, o) in out.iter_mut().enumerate() {
                let w = (i / 2) as f32 / (FRAME / 2) as f32;
                *o = (s.buf[i] as f32 * (1.0 - w) + s.buf[skip + i] as f32 * w) as i16;
            }
            s.buf.drain(..skip + FRAME);
            crate::audio::probe::APP_SKIP.add((skip / FRAME) as u64);
        } else if frames >= 1 {
            for (o, v) in out.iter_mut().zip(s.buf.drain(..FRAME)) {
                *o = v;
            }
        } else {
            // Dry. Send what is left with its end faded out, and wait for a new cushion.
            let left = s.buf.len();
            s.primed = false;
            if left == 0 {
                return false;
            }
            for (o, v) in out.iter_mut().zip(s.buf.drain(..)) {
                *o = v;
            }
            let pairs = left / 2;
            let fade = FADE.min(pairs);
            for k in 0..fade {
                let w = (fade - 1 - k) as f32 / fade as f32;
                let i = (pairs - fade + k) * 2;
                out[i] = (out[i] as f32 * w) as i16;
                out[i + 1] = (out[i + 1] as f32 * w) as i16;
            }
            crate::audio::probe::APP_DRY.bump();
        }
        if std::mem::take(&mut s.fade_in) {
            for k in 0..FADE {
                let w = k as f32 / FADE as f32;
                out[2 * k] = (out[2 * k] as f32 * w) as i16;
                out[2 * k + 1] = (out[2 * k + 1] as f32 * w) as i16;
            }
        }
        for (a, v) in acc.iter_mut().zip(out) {
            *a += v as i32;
        }
        true
    }
}

/// The sum of every live [`Feed`].
#[derive(Default)]
pub(crate) struct Mixer {
    feeds: Mutex<Vec<Arc<Feed>>>,
}

impl Mixer {
    /// A new feed, already part of the mix.
    pub(crate) fn add(&self) -> Arc<Feed> {
        let feed = Arc::new(Feed::default());
        if let Ok(mut f) = self.feeds.lock() {
            f.push(feed.clone());
        }
        feed
    }

    /// Drop every feed at once — the share's audio has stopped.
    pub(crate) fn clear(&self) {
        if let Ok(mut f) = self.feeds.lock() {
            f.clear();
        }
    }

    /// The next 20 ms of everything. False when no feed had anything, and `out` is then
    /// untouched: the engine sends its own silence.
    pub(crate) fn mix(&self, out: &mut [i16; FRAME]) -> bool {
        let Ok(mut feeds) = self.feeds.lock() else {
            return false;
        };
        feeds.retain(|f| !f.finished());
        let mut acc = [0i32; FRAME];
        let mut any = false;
        for f in feeds.iter() {
            any |= f.take(&mut acc);
        }
        if any {
            // Applications are each mixed for full scale on their own; two of them
            // together can exceed it. Saturate rather than wrap.
            for (o, a) in out.iter_mut().zip(acc) {
                *o = a.clamp(i16::MIN as i32, i16::MAX as i32) as i16;
            }
        }
        any
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A stereo sine, `frames` 20 ms frames long, starting at sample `from`.
    fn tone(freq: f32, from: usize, frames: usize) -> Vec<i16> {
        (from..from + frames * FRAME / 2)
            .flat_map(|n| {
                let v =
                    (8000.0 * (std::f32::consts::TAU * freq * n as f32 / 48_000.0).sin()) as i16;
                [v, v]
            })
            .collect()
    }

    /// The largest jump between consecutive samples of one channel.
    fn worst_step(pcm: &[i16]) -> i32 {
        pcm.chunks(2)
            .map(|p| p[0] as i32)
            .collect::<Vec<_>>()
            .windows(2)
            .map(|w| (w[1] - w[0]).abs())
            .max()
            .unwrap_or(0)
    }

    /// 440 Hz at amplitude 8000 moves at most ~461 per sample; anything well past that
    /// is an edge the mixer put there.
    const SMOOTH: i32 = 700;

    #[test]
    fn a_feed_waits_for_its_cushion_then_delivers_every_sample_in_order() {
        let m = Mixer::default();
        let f = m.add();
        let mut out = [0i16; FRAME];
        f.push(&tone(440.0, 0, PRIME - 1));
        assert!(!m.mix(&mut out), "one frame short of the cushion");
        f.push(&tone(440.0, (PRIME - 1) * FRAME / 2, 3));
        let mut got = Vec::new();
        while m.mix(&mut out) {
            got.extend_from_slice(&out);
        }
        // Everything pushed comes out, and after the 2 ms fade-in it is bit-exact.
        let want = tone(440.0, 0, PRIME + 2);
        assert_eq!(got.len(), want.len());
        assert_eq!(got[FADE * 2..], want[FADE * 2..]);
        assert_eq!(
            got[0], 0,
            "the first sample after a silence starts from zero"
        );
    }

    #[test]
    fn a_source_that_stops_is_faded_out_and_one_that_resumes_is_faded_in() {
        let m = Mixer::default();
        let f = m.add();
        let mut out = [0i16; FRAME];
        // Three and a half frames, starting at a phase where the sine is at its peak
        // so that an unfaded stop or start would be a full-scale step.
        f.push(&tone(440.0, 27, PRIME));
        f.push(&tone(440.0, 27 + PRIME * FRAME / 2, 1)[..FRAME / 2]);
        let mut played = Vec::new();
        for _ in 0..PRIME + 3 {
            let mut frame = [0i16; FRAME];
            if m.mix(&mut out) {
                frame = out;
            }
            played.extend_from_slice(&frame);
        }
        assert!(
            worst_step(&played) < SMOOTH,
            "stopping left an edge of {}",
            worst_step(&played)
        );
        // The half frame was sent rather than held back for whenever the sound resumes.
        assert!(played[PRIME * FRAME..PRIME * FRAME + 100]
            .iter()
            .any(|v| *v != 0));

        // It comes back: a new cushion, then audio that starts from nothing.
        f.push(&tone(440.0, 27, PRIME));
        let mut resumed = vec![0i16; 2];
        while m.mix(&mut out) {
            resumed.extend_from_slice(&out);
        }
        assert!(resumed.len() > FRAME, "resumed audio was never played");
        assert!(worst_step(&resumed) < SMOOTH, "resuming left an edge");
    }

    /// A capture a little faster than the engine must not turn into latency that grows
    /// for the whole share — and removing the surplus must not be audible as a cut.
    #[test]
    fn a_feed_that_runs_ahead_is_brought_back_without_a_cut() {
        let m = Mixer::default();
        let f = m.add();
        let mut out = [0i16; FRAME];
        f.push(&tone(440.0, 0, HIGH + 3));
        let mut played = Vec::new();
        while m.mix(&mut out) {
            played.extend_from_slice(&out);
        }
        // HIGH + 3 went in; everything ahead of the last SETTLE frames was folded into
        // the first of them by the cross-fade.
        assert_eq!(played.len() / FRAME, SETTLE);
        assert!(
            worst_step(&played[FADE * 2..]) < SMOOTH * 2,
            "the skip left an edge of {}",
            worst_step(&played[FADE * 2..])
        );
    }

    #[test]
    fn a_feed_nobody_reads_does_not_hand_over_a_backlog() {
        let m = Mixer::default();
        let f = m.add();
        for _ in 0..10 {
            f.push(&tone(440.0, 0, CAP));
        }
        let mut out = [0i16; FRAME];
        let mut n = 0;
        while m.mix(&mut out) {
            n += 1;
        }
        assert!(n <= CAP, "{n} frames of backlog were kept");
    }

    #[test]
    fn two_applications_are_summed_and_a_loud_pair_saturates_instead_of_wrapping() {
        let m = Mixer::default();
        let (a, b) = (m.add(), m.add());
        let loud = vec![30_000i16; PRIME * FRAME];
        a.push(&loud);
        b.push(&loud);
        let mut out = [0i16; FRAME];
        assert!(m.mix(&mut out)); // first frame carries the fade-in
        assert!(m.mix(&mut out));
        assert!(out.iter().all(|v| *v == i16::MAX), "wrapped: {}", out[0]);
    }

    #[test]
    fn a_closed_feed_plays_out_what_it_has_and_then_leaves_the_mix() {
        let m = Mixer::default();
        let f = m.add();
        // Less than a cushion, and the capture ends: it still has to be heard.
        f.push(&tone(440.0, 0, 1));
        f.close();
        let mut out = [0i16; FRAME];
        assert!(m.mix(&mut out), "a closed feed's last audio was dropped");
        assert!(!m.mix(&mut out));
        assert_eq!(
            m.feeds.lock().unwrap().len(),
            0,
            "the feed was never pruned"
        );
    }

    /// A capture replaced mid-stream loses a few milliseconds at the join; faded at the
    /// seam, the far end hears no step there.
    #[test]
    fn a_seam_between_two_streams_is_faded_not_stepped() {
        let m = Mixer::default();
        let f = m.add();
        let mut out = [0i16; FRAME];
        // The old stream ends at the sine's peak; the new one starts 17 ms on, at the
        // trough: unfaded, a full-scale step.
        f.push(&tone(440.0, 27, PRIME + 1));
        f.seam();
        f.push(&tone(440.0, 27 + (PRIME + 1) * FRAME / 2 + 816, 2));
        let mut played = vec![0i16; 2];
        while m.mix(&mut out) {
            played.extend_from_slice(&out);
        }
        assert!(played.len() > (PRIME + 2) * FRAME, "audio went missing");
        assert!(
            worst_step(&played) < SMOOTH,
            "the seam left an edge of {}",
            worst_step(&played)
        );
    }

    #[test]
    fn an_odd_sample_does_not_swap_the_channels() {
        let m = Mixer::default();
        let f = m.add();
        // Left is always 100, right always -100.
        let pcm: Vec<i16> = (0..PRIME * FRAME)
            .map(|i| if i % 2 == 0 { 100 } else { -100 })
            .collect();
        f.push(&pcm[..FRAME + 1]); // a torn packet
        f.push(&pcm[..PRIME * FRAME]);
        let mut out = [0i16; FRAME];
        assert!(m.mix(&mut out));
        assert!(m.mix(&mut out));
        assert!(out.chunks(2).all(|p| p[0] > 0 && p[1] < 0));
    }
}
