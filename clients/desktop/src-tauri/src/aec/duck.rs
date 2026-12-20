//! Turning the share's sound down while nothing vouches for it.
//!
//! The canceller removes the far end's voice from the shared audio by subtracting a
//! reference it has aligned to the capture — and until it has aligned it, it subtracts
//! nothing: an unlocked hop is a pass-through. That was the design, and it had no floor
//! under it. For the first second of every share, for a moment after every re-seat,
//! for as long as a wide scan takes to find an echo outside the search range, and for
//! good on any machine where the lock never comes, the far end's voice went back to
//! them at full level. Every failure of the canceller was the fault it exists to
//! prevent.
//!
//! So this stands behind it. While the canceller has no lock *and* the far end has been
//! audible recently enough for its echo to be in what is being captured, the share's
//! audio goes out 20 dB down. Not muted — the far end can still tell there is sound —
//! and not for long, normally: the lock arrives in under a second and the level comes
//! straight back. On a machine where it never arrives, the person sharing loses the
//! share's sound whenever the other person speaks, which is a degraded share; the
//! alternative was a call in which that person hears themselves.

use client_core::call::SAMPLES_PER_FRAME;
use client_core::media::SCREEN_AUDIO_SAMPLES;

/// What the share is turned down to: −20 dB.
const FLOOR: f32 = 0.1;
/// How much the gain may come back per 20 ms frame. Down is immediate (within the
/// frame); up takes about a fifth of a second, so a lock that flickers does not pump.
const RELEASE: f32 = 0.1;
/// Reference level (RMS, full scale = 1) over which the far end counts as audible:
/// about −54 dBFS, under any speech and over the dither a silent decoder emits.
const AUDIBLE: f32 = 0.002;

/// See the module docs.
pub struct Duck {
    gain: f32,
    /// Frames since the reference was last audible.
    quiet: usize,
    /// Frames ducked since the last [`Duck::take_ducked`], for the diagnostics.
    ducked: u32,
}

impl Default for Duck {
    fn default() -> Self {
        Duck::new()
    }
}

impl Duck {
    pub fn new() -> Duck {
        Duck {
            gain: 1.0,
            quiet: usize::MAX / 2,
            ducked: 0,
        }
    }

    /// Apply to one 20 ms interleaved-stereo frame, after the canceller.
    ///
    /// `reference` is the playout this frame was matched against. `vouched`: the
    /// canceller has a lock, so what it passes has had the far end taken out. `reach`:
    /// how many frames after the reference goes quiet its echo may still be arriving —
    /// the canceller's search range once the reader is seated, the whole of the wide
    /// scan's before that.
    pub fn apply(
        &mut self,
        frame: &mut [i16; SCREEN_AUDIO_SAMPLES],
        reference: &[f32; SAMPLES_PER_FRAME],
        vouched: bool,
        reach: usize,
    ) {
        let energy: f32 = reference.iter().map(|s| s * s).sum::<f32>() / reference.len() as f32;
        self.quiet = if energy.sqrt() > AUDIBLE {
            0
        } else {
            self.quiet.saturating_add(1)
        };
        let target = if !vouched && self.quiet <= reach {
            FLOOR
        } else {
            1.0
        };
        let to = if target < self.gain {
            target
        } else {
            (self.gain + RELEASE).min(target)
        };
        if to >= 1.0 && self.gain >= 1.0 {
            return; // the ordinary case: nothing to do, and nothing done to the samples
        }
        if to < 1.0 {
            self.ducked += 1;
        }
        // Ramp across the frame, so the change of level is not a click.
        let pairs = (frame.len() / 2) as f32;
        for (i, pair) in frame.chunks_exact_mut(2).enumerate() {
            let g = self.gain + (to - self.gain) * (i as f32 + 1.0) / pairs;
            for s in pair {
                *s = (*s as f32 * g) as i16;
            }
        }
        self.gain = to;
    }

    /// Frames turned down since this was last asked.
    pub fn take_ducked(&mut self) -> u32 {
        std::mem::take(&mut self.ducked)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rms(frame: &[i16; SCREEN_AUDIO_SAMPLES]) -> f32 {
        (frame.iter().map(|s| (*s as f32).powi(2)).sum::<f32>() / frame.len() as f32).sqrt()
    }

    const LOUD: [i16; SCREEN_AUDIO_SAMPLES] = [8000; SCREEN_AUDIO_SAMPLES];
    const TALK: [f32; SAMPLES_PER_FRAME] = [0.1; SAMPLES_PER_FRAME];
    const HUSH: [f32; SAMPLES_PER_FRAME] = [0.0; SAMPLES_PER_FRAME];

    #[test]
    fn a_vouched_for_share_is_not_touched() {
        let mut duck = Duck::new();
        for reference in [&TALK, &HUSH, &TALK] {
            let mut frame = LOUD;
            duck.apply(&mut frame, reference, true, 30);
            assert_eq!(frame, LOUD);
        }
        assert_eq!(duck.take_ducked(), 0);
    }

    #[test]
    fn an_unvouched_share_goes_down_while_the_far_end_is_audible_and_comes_back_after() {
        let mut duck = Duck::new();
        // Far end silent, no lock: nothing of theirs to leak, nothing turned down.
        let mut frame = LOUD;
        duck.apply(&mut frame, &HUSH, false, 30);
        assert_eq!(frame, LOUD);
        // They speak: down by 20 dB within the frame, and held there.
        let mut frame = LOUD;
        duck.apply(&mut frame, &TALK, false, 30);
        let mut frame = LOUD;
        duck.apply(&mut frame, &TALK, false, 30);
        assert!(
            (rms(&frame) / 8000.0 - FLOOR).abs() < 0.01,
            "{}",
            rms(&frame)
        );
        // They stop: still down for as long as their echo may be arriving...
        for _ in 0..30 {
            let mut frame = LOUD;
            duck.apply(&mut frame, &HUSH, false, 30);
            assert!(rms(&frame) < 8000.0 * 0.2);
        }
        // ... and then back up, over a few frames rather than at once.
        let mut levels = Vec::new();
        for _ in 0..12 {
            let mut frame = LOUD;
            duck.apply(&mut frame, &HUSH, false, 30);
            levels.push(rms(&frame));
        }
        assert!(levels.windows(2).all(|w| w[1] >= w[0]), "{levels:?}");
        assert!(
            levels[0] < 8000.0 * 0.5 && levels[11] > 7900.0,
            "{levels:?}"
        );
        assert!(duck.take_ducked() > 30);
    }

    #[test]
    fn a_lock_arriving_releases_the_share_at_once() {
        let mut duck = Duck::new();
        for _ in 0..5 {
            let mut frame = LOUD;
            duck.apply(&mut frame, &TALK, false, 30);
        }
        let mut last = 0.0;
        for _ in 0..12 {
            let mut frame = LOUD;
            duck.apply(&mut frame, &TALK, true, 30);
            last = rms(&frame);
        }
        assert!(last > 7900.0, "{last}");
    }
}
