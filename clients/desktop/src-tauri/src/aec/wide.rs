//! Looking for the echo where the canceller does not look.
//!
//! The suppressor searches half a second ([`super::suppress::MAX_LAG_SAMPLES`]) for the
//! delay between what the call played and where that shows up in the captured system
//! audio. On every machine measured that is ample. It is also a cliff: an echo that
//! arrives from outside the range does not read as a long delay, it reads as *no echo at
//! all* — two unrelated signals — and "no echo" is the canceller's healthy idle state, so
//! it passes everything through and says nothing. That is exactly how a capture stream
//! opened with a two-second server-chosen buffer went six releases with the far end
//! hearing themselves and every instrument reporting that nothing was wrong (see
//! `docs/CALL_AUDIO.md`).
//!
//! That one cause is fixed and guarded. This is the guard on the *class*. A sound card
//! with a deep render buffer, a Bluetooth endpoint, a driver nobody has measured, a
//! sound server that decides something new: whatever puts the echo outside the range
//! next time, it will again look like silence from inside the suppressor. So when the
//! suppressor has been without a lock for a while, this looks much further back — three
//! seconds — on a decimated copy of the same two signals, slowly and off the fast path.
//! If the echo is out there, the reference reader is moved back by the difference
//! ([`super::RefReader::shift_back`]) so that it lands inside the range the suppressor
//! *does* search, and the unchanged suppressor locks on to it as it would on any other
//! machine.
//!
//! It never acts on one look. A correlation maximum always exists, noise included; a
//! real echo is the one that is still at the same delay two seconds later.

use std::collections::VecDeque;

use super::delay;
use super::Reference;
use client_core::call::SAMPLES_PER_FRAME;
use client_core::media::SCREEN_AUDIO_SAMPLES;

/// Both signals are averaged down by this before correlating (48 kHz → 6 kHz). The
/// question is "which tenth of a second", not "which sample" — the suppressor's own
/// estimator does the fine work once the echo is in range — and an echo of speech keeps
/// nearly all of its energy below 3 kHz.
const DECIMATE: usize = 8;
/// Capture examined per look: two seconds. Long, because the echo may be far quieter
/// than the audio being shared around it, and what separates a real correlation peak
/// from the best that chance produces is the number of independent samples behind it.
const WINDOW: usize = 2 * 48_000;
/// How far back the echo is looked for.
pub(crate) const RANGE: usize = 3 * 48_000;
/// The transform that covers a window plus the range, decimated.
const FFT_N: usize = 65_536;
/// How far the winning delay must stand above the best competing one to be considered.
const DOMINANCE: f32 = 1.5;
/// Two looks agree if their delays are within this (20 ms).
const AGREE: usize = 960;

const _: () = {
    assert!((WINDOW + RANGE) / DECIMATE <= FFT_N);
    assert!(WINDOW + RANGE <= super::RING);
    assert!(SCREEN_AUDIO_SAMPLES == 2 * SAMPLES_PER_FRAME);
    assert!(SAMPLES_PER_FRAME.is_multiple_of(DECIMATE));
};

/// Keeps the last two seconds of captured audio, decimated, and searches the reference
/// for it on request.
pub struct WideScan {
    /// Mono capture at 48 kHz / [`DECIMATE`], newest last.
    capture: VecDeque<f32>,
    fft: delay::Fft,
    /// A delay found by the previous look, waiting to be found again.
    candidate: Option<usize>,
}

impl Default for WideScan {
    fn default() -> Self {
        Self::new()
    }
}

impl WideScan {
    pub fn new() -> WideScan {
        WideScan {
            capture: VecDeque::with_capacity(WINDOW / DECIMATE),
            fft: delay::Fft::new(FFT_N),
            candidate: None,
        }
    }

    /// Remember one captured frame (before the suppressor has touched it). Cheap enough
    /// to do for every frame: 120 averages.
    pub fn push(&mut self, frame: &[i16; SCREEN_AUDIO_SAMPLES]) {
        for block in frame.chunks_exact(2 * DECIMATE) {
            let sum: i32 = block.iter().map(|s| *s as i32).sum();
            if self.capture.len() == WINDOW / DECIMATE {
                self.capture.pop_front();
            }
            self.capture
                .push_back(sum as f32 / (2 * DECIMATE) as f32 / 32768.0);
        }
    }

    /// Forget the pending candidate: the timeline it was measured on has moved.
    pub fn restart(&mut self) {
        self.candidate = None;
    }

    /// Look for the echo of `reference` in the captured audio.
    ///
    /// `position` is the reference index the reader has reached — the index that lines
    /// up with the newest captured sample. Returns a delay in samples only when this
    /// look and the one before it found the same one; `None` otherwise, including the
    /// first time a real echo is seen.
    pub fn look(&mut self, reference: &Reference, position: u64) -> Option<usize> {
        let window = WINDOW / DECIMATE;
        if self.capture.len() < window {
            return None;
        }
        let span = WINDOW + RANGE;
        // Not enough reference history yet to cover the range honestly.
        let from = position.checked_sub(span as u64)?;
        let mut raw = vec![0.0f32; span];
        reference.read(from, &mut raw);
        let reference: Vec<f32> = raw
            .chunks_exact(DECIMATE)
            .map(|c| c.iter().sum::<f32>() / DECIMATE as f32)
            .collect();
        let capture: Vec<f32> = self.capture.iter().copied().collect();
        let found = delay::estimate(&self.fft, &capture, &reference, RANGE / DECIMATE)
            .filter(|e| e.dominance >= DOMINANCE)
            .map(|e| e.lag * DECIMATE);
        let confirmed = match (self.candidate, found) {
            (Some(before), Some(now)) if before.abs_diff(now) <= AGREE => Some(now),
            _ => None,
        };
        self.candidate = if confirmed.is_some() { None } else { found };
        confirmed
    }
}

#[cfg(test)]
mod tests {
    use super::super::{EchoSuppressor, RefReader, MAX_LAG_SAMPLES};
    use super::*;

    struct Noise(u32);
    impl Noise {
        fn next(&mut self) -> f32 {
            self.0 = self.0.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (self.0 >> 8) as f32 / 8_388_608.0 - 1.0
        }
    }

    /// Band-limited noise in bursts: roughly what a voice does to a correlation.
    fn voice(seed: u32, n: usize) -> Vec<f32> {
        let mut noise = Noise(seed);
        let (mut lo, mut lower) = (0.0f32, 0.0f32);
        (0..n)
            .map(|i| {
                let t = i as f32 / 48_000.0;
                let envelope = ((t * 2.3).sin().max(0.0) * (t * 0.9).sin().abs()).sqrt();
                lo += 0.2 * (noise.next() - lo);
                lower += 0.02 * (lo - lower);
                (lo - lower) * envelope
            })
            .collect()
    }

    fn level_db(x: impl Iterator<Item = f32>) -> f32 {
        let (mut power, mut n) = (0.0f64, 0u64);
        for v in x {
            power += (v as f64) * (v as f64);
            n += 1;
        }
        10.0 * ((power / n.max(1) as f64) + 1e-12).log10() as f32
    }

    /// Run the capture loop the way `media_shell::sysaudio` does — one reference block
    /// pulled per captured frame, the wide scan consulted every two seconds while the
    /// suppressor has no lock — and return what was left of the echo, in dB below what
    /// went in, over the last few seconds.
    fn cancel(echo_delay: usize, shared_level: f32, wide: bool) -> f32 {
        let secs = 26;
        let n = 48_000 * secs;
        // White noise, as in the suppressor's own tests: what is under test here is
        // whether the reader ends up where the suppressor can work, not how well the
        // suppressor's estimator copes with a band-limited probe.
        let mut source = Noise(11);
        let far: Vec<f32> = (0..n).map(|_| source.next() * 0.5).collect();
        let mut shared = Noise(5);
        let reference = Reference::detached();
        let token = reference.claim();
        let mut reader = RefReader::default();
        let mut suppressor = EchoSuppressor::new();
        let mut scan = WideScan::new();
        let mut block = [0.0f32; SAMPLES_PER_FRAME];
        let (mut echo_in, mut echo_out) = (Vec::new(), Vec::new());
        for f in 0..n / SAMPLES_PER_FRAME {
            let at = f * SAMPLES_PER_FRAME;
            reference.publish(token, &far[at..at + SAMPLES_PER_FRAME]);
            let mut frame = [0i16; SCREEN_AUDIO_SAMPLES];
            let mut clean = [0.0f32; SAMPLES_PER_FRAME];
            for i in 0..SAMPLES_PER_FRAME {
                let echo = if at + i >= echo_delay {
                    0.5 * far[at + i - echo_delay]
                } else {
                    0.0
                };
                clean[i] = echo;
                let s = ((echo + shared.next() * shared_level) * 32767.0) as i16;
                frame[2 * i] = s;
                frame[2 * i + 1] = s;
            }
            if !matches!(
                reader.pull_detail(&reference, &mut block),
                super::super::Pull::Aligned
            ) {
                suppressor.reset_alignment();
                scan.restart();
            }
            scan.push(&frame);
            suppressor.process(&mut frame, &block);
            if wide && f % 100 == 99 && !suppressor.locked() {
                if let Some(lag) = scan.look(&reference, reader.position()) {
                    if lag + 4800 > MAX_LAG_SAMPLES {
                        reader.shift_back((lag - 4800) as u64);
                        suppressor.reset_alignment();
                        scan.restart();
                    }
                }
            }
            if f >= (secs - 6) * 50 {
                echo_in.extend_from_slice(&clean);
                echo_out.extend(frame.iter().step_by(2).map(|s| *s as f32 / 32767.0));
            }
        }
        // With no shared audio the output *is* the residual echo, so the two compare
        // directly (the suppressor's own few milliseconds of delay do not move a level).
        level_db(echo_in.into_iter()) - level_db(echo_out.into_iter())
    }

    /// The failure this file exists for: an echo two seconds out, four times past the
    /// end of the suppressor's search. Without the wide scan nothing is removed, and
    /// nothing says so. With it, the reader is moved and the ordinary suppressor does
    /// the rest.
    #[test]
    fn an_echo_far_outside_the_search_range_is_found_and_cancelled() {
        let delay = 2 * 48_000 + 576; // the 2.012 s that went six releases unnoticed
        let without = cancel(delay, 0.0, false);
        assert!(
            without.abs() < 1.0,
            "the suppressor alone should not be able to touch a 2 s echo, removed {without:.1} dB"
        );
        let with = cancel(delay, 0.0, true);
        assert!(
            with > 20.0,
            "a 2 s echo was found but only {with:.1} dB of it was removed"
        );
    }

    /// An echo already inside the range is none of this module's business: the reader
    /// must not be moved, and the suppressor must do exactly as well as it did before.
    #[test]
    fn an_echo_already_in_range_is_left_to_the_suppressor() {
        let delay = 200 * 48;
        let (plain, scanned) = (cancel(delay, 0.0, false), cancel(delay, 0.0, true));
        assert!(plain > 20.0, "baseline: only {plain:.1} dB removed");
        assert!(
            (plain - scanned).abs() < 1.0,
            "the wide scan changed an in-range result: {plain:.1} dB without, {scanned:.1} dB with"
        );
    }

    /// One look is never believed, and noise is never an echo: with a reference that has
    /// nothing to do with the capture there is always *a* maximum, and it must move the
    /// reader nowhere.
    #[test]
    fn unrelated_signals_are_not_mistaken_for_a_distant_echo() {
        let n = 48_000 * 12;
        let far = voice(11, n);
        let mut other = Noise(99);
        let reference = Reference::detached();
        let token = reference.claim();
        let mut scan = WideScan::new();
        let mut found = 0;
        for f in 0..n / SAMPLES_PER_FRAME {
            let at = f * SAMPLES_PER_FRAME;
            reference.publish(token, &far[at..at + SAMPLES_PER_FRAME]);
            let mut frame = [0i16; SCREEN_AUDIO_SAMPLES];
            for s in frame.iter_mut() {
                *s = (other.next() * 8000.0) as i16;
            }
            scan.push(&frame);
            if f % 100 == 99 && scan.look(&reference, reference.wpos()).is_some() {
                found += 1;
            }
        }
        assert_eq!(found, 0, "a delay was 'found' between unrelated signals");
    }

    /// The echo is usually the quiet part of the capture — a game or a film is playing
    /// over it. It still has to be found.
    #[test]
    fn a_distant_echo_under_loud_shared_audio_is_still_found() {
        let n = 48_000 * 14;
        let far = voice(11, n);
        let delay = 2 * 48_000 + 576;
        let mut shared = Noise(5);
        let reference = Reference::detached();
        let token = reference.claim();
        let mut scan = WideScan::new();
        let mut found = None;
        for f in 0..n / SAMPLES_PER_FRAME {
            let at = f * SAMPLES_PER_FRAME;
            reference.publish(token, &far[at..at + SAMPLES_PER_FRAME]);
            let mut frame = [0i16; SCREEN_AUDIO_SAMPLES];
            for i in 0..SAMPLES_PER_FRAME {
                let echo = if at + i >= delay {
                    0.25 * far[at + i - delay]
                } else {
                    0.0
                };
                // Shared audio several times the level of the echo.
                let s = ((echo + shared.next() * 0.2) * 32767.0) as i16;
                frame[2 * i] = s;
                frame[2 * i + 1] = s;
            }
            scan.push(&frame);
            if f % 100 == 99 {
                if let Some(lag) = scan.look(&reference, reference.wpos()) {
                    found = Some(lag);
                }
            }
        }
        let lag = found.expect("the echo was never found");
        assert!(
            lag.abs_diff(delay) <= 2 * DECIMATE,
            "found {lag}, the echo is at {delay}"
        );
    }
}
