//! Whether the screen's source can feed the rungs above [`super::SCREEN_UNSTEERED`].
//!
//! Those rungs are thirty frames a second, and what they buy is motion: more bits per
//! second spread over more frames. A source that hands over fewer frames than that gets
//! nothing from them but larger frames — Android's projection (about ten a second, 1280
//! wide) would be sent as 6 Mb/s of the same ten frames, a machine whose capture cannot
//! keep up as frames it never had. So they are open only to a source that has been seen
//! to hand frames over at their rate — measured as they come, not taken on a platform's
//! word — and the share is asked for that rate at the rung below them so that a source
//! able to keep up can show it (`Path::cadence`).
//!
//! *While it is handing them over.* A capture of changes (a Windows monitor, Android)
//! hands over nothing while the screen is still; that is a pause, not a slow source, and
//! says nothing either way. Counted as frames in a window, as this first did, every pause
//! closed the rungs within a second and every movement opened them again — 100 crossings
//! of the 3 Mb/s rung in five minutes of a screen moving three seconds in six, each one,
//! on an encoder that restarts to change rate, a keyframe of the whole screen. So what is
//! judged is the gap between one new frame and the next, and a gap longer than [`PAUSE`]
//! is not counted at all: a still screen leaves the verdict where it was.
//!
//! And never in a share's first [`OPENING`]: the opening of a share — how fast the first
//! picture comes, the rate it starts at, what it costs the voice while the link is found
//! out — is what it was before there were rungs above, on every link. On a link that
//! cannot carry them, trying them is a late moment for the voice; that moment is not
//! allowed to land in the seconds the share is being opened.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// No rung above [`super::SCREEN_UNSTEERED`] in a share's first this long.
pub(super) const OPENING: Duration = Duration::from_secs(10);
/// A gap between two new frames longer than this is the picture standing still, not the
/// source being slow, and is not counted. Longer than any gap a source that is delivering
/// leaves — Android's 90–110 ms, a capture of twenty a second's 50 — so those are still
/// judged as the slow sources they are.
const PAUSE: Duration = Duration::from_millis(150);
/// Frames a second, over the last [`OPEN_GAPS`] counted gaps, for the rungs above to be
/// open: four in five of the thirty asked for (a capture that runs at thirty loses one
/// now and then to the engine looking at its mailbox a moment late; one that runs at
/// twenty never gets here) ...
const OPEN_FPS: f64 = 24.0;
const OPEN_GAPS: usize = 24;
/// ... and under which, over the last [`CLOSE_GAPS`], they close again: under eighteen a
/// second, short of even the rungs below them, for about two seconds of delivering. The
/// gap between the two is what keeps a source hovering about the line from opening and
/// closing them by turns.
const CLOSE_FPS: f64 = 18.0;
const CLOSE_GAPS: usize = 40;
/// A source is only judged on frames it was asked to hand over at about that rate: at the
/// rung's own twenty, a capture able to do thirty hands over twenty, and that is not held
/// against it.
const ASKED: f32 = 24.0;

pub(super) struct Source {
    /// When the share began; `None` before one has.
    began: Option<Instant>,
    /// When the last new frame was handed over, while one was being asked for at the
    /// rungs' rate.
    last: Option<Instant>,
    /// The latest gaps between new frames, pauses left out; the newest last.
    gaps: VecDeque<Duration>,
    /// What those gaps have shown: a source that keeps up with the rungs above.
    proven: bool,
    /// The encoder can take frames at that rate, at this size, within its share of the
    /// machine (the engine's governor says; see `Path::encoder_keeps_up`).
    pub(super) encoder: bool,
}

impl Source {
    pub(super) fn new(began: Option<Instant>) -> Source {
        Source {
            began,
            last: None,
            gaps: VecDeque::new(),
            proven: false,
            encoder: true,
        }
    }

    /// The source handed over a new frame, having been asked for `asked` a second.
    pub(super) fn fresh(&mut self, asked: f32, now: Instant) {
        if asked < ASKED {
            // Not asked for the rungs' rate: nothing to learn, and no gap is measured
            // across the change.
            self.last = None;
            return;
        }
        if let Some(gap) = self
            .last
            .map(|at| now.saturating_duration_since(at))
            .filter(|gap| *gap <= PAUSE)
        {
            self.gaps.push_back(gap);
            while self.gaps.len() > CLOSE_GAPS {
                self.gaps.pop_front();
            }
        }
        self.last = Some(now);
        let rate = |n: usize| {
            let recent = self.gaps.iter().rev().take(n);
            let total: Duration = recent.sum();
            n as f64 / total.as_secs_f64().max(1e-6)
        };
        if !self.proven && self.gaps.len() >= OPEN_GAPS && rate(OPEN_GAPS) >= OPEN_FPS {
            self.proven = true;
        } else if self.proven && self.gaps.len() >= CLOSE_GAPS && rate(CLOSE_GAPS) < CLOSE_FPS {
            self.proven = false;
        }
    }

    /// Are the rungs above [`super::SCREEN_UNSTEERED`] this source's to climb, now?
    pub(super) fn fast(&self, now: Instant) -> bool {
        let opened = self
            .began
            .is_some_and(|at| now.saturating_duration_since(at) >= OPENING);
        opened && self.encoder && self.proven
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Frames at `fps` from `from_ms` to `to_ms`, asked for thirty.
    fn feed(s: &mut Source, t0: Instant, from_ms: u64, to_ms: u64, fps: u64) {
        let mut at = from_ms;
        while at < to_ms {
            s.fresh(30.0, t0 + Duration::from_millis(at));
            at += 1000 / fps;
        }
    }

    #[test]
    fn only_a_source_that_keeps_up_and_only_after_the_opening() {
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        // Thirty a second from the start: not in the opening, then open.
        let mut s = Source::new(Some(t0));
        feed(&mut s, t0, 0, 12_000, 30);
        assert!(!s.fast(at(9_990)), "open in the opening");
        assert!(s.fast(at(12_000)));
        // Ten a second (Android) or twenty (a capture that cannot do more): never.
        for fps in [10, 20] {
            let mut s = Source::new(Some(t0));
            feed(&mut s, t0, 0, 30_000, fps);
            assert!(!s.fast(at(30_000)), "{fps} fps");
        }
        // No share yet: nothing.
        let mut s = Source::new(None);
        feed(&mut s, t0, 0, 12_000, 30);
        assert!(!s.fast(at(12_000)));
    }

    #[test]
    fn a_pause_is_not_a_slow_source() {
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        // A capture of changes: thirty a second while the picture moves, then nothing for
        // seconds, then one frame a second (a cursor), then moving again — open throughout.
        let mut s = Source::new(Some(t0));
        feed(&mut s, t0, 0, 12_000, 30);
        assert!(s.fast(at(12_000)));
        assert!(s.fast(at(20_000)), "closed by a still screen");
        feed(&mut s, t0, 20_000, 30_000, 1);
        assert!(s.fast(at(30_000)), "closed by a cursor blinking");
        feed(&mut s, t0, 30_000, 31_000, 30);
        assert!(s.fast(at(31_000)));
        // ... and one that has not yet shown it can keep up is not shown so by a pause.
        let mut s = Source::new(Some(t0));
        feed(&mut s, t0, 0, 12_000, 1);
        assert!(!s.fast(at(12_000)));
        // It shows it within a second of moving.
        feed(&mut s, t0, 12_000, 13_000, 30);
        assert!(s.fast(at(13_000)));
    }

    #[test]
    fn a_source_that_slows_while_delivering_closes_within_two_seconds() {
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let mut s = Source::new(Some(t0));
        feed(&mut s, t0, 0, 12_000, 30);
        assert!(s.fast(at(12_000)));
        feed(&mut s, t0, 12_000, 14_000, 15);
        assert!(
            !s.fast(at(14_000)),
            "still open after two seconds at fifteen"
        );
        // Hovering about the line, between eighteen and twenty-four: whichever it was.
        let mut s = Source::new(Some(t0));
        feed(&mut s, t0, 0, 12_000, 30);
        feed(&mut s, t0, 12_000, 20_000, 20);
        assert!(s.fast(at(20_000)), "closed at twenty a second once open");
        let mut s = Source::new(Some(t0));
        feed(&mut s, t0, 0, 20_000, 20);
        assert!(!s.fast(at(20_000)), "opened at twenty a second");
    }

    #[test]
    fn frames_not_asked_for_at_the_rungs_rate_say_nothing() {
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let mut s = Source::new(Some(t0));
        feed(&mut s, t0, 0, 12_000, 30);
        assert!(s.fast(at(12_000)));
        // Asked for twenty (a rung below, or an encoder that cannot keep up): it hands
        // over twenty, and that is not held against it.
        let mut ms = 12_000;
        while ms < 20_000 {
            s.fresh(20.0, at(ms));
            ms += 50;
        }
        assert!(s.fast(at(20_000)));
        // A machine that cannot encode them: closed at once, open again once it can.
        s.encoder = false;
        assert!(!s.fast(at(20_000)));
        s.encoder = true;
        assert!(s.fast(at(20_000)));
    }
}
