//! A sound device that has gone quiet without saying so, noticed and reopened.
//!
//! cpal waits on a device with no timeout. A device that stops asking for audio (or
//! stops delivering it) *without raising an error* therefore leaves the call deaf (or
//! mute) for the rest of its life: nothing fails and nothing is logged — the callback
//! simply never comes again, and the far end's audio piles up and is evicted unheard.
//!
//! This is not hypothetical. PipeWire's ALSA plugin, which is what ALSA's `default`
//! is on most Linux desktops, keeps a flag for "the application has been woken" beside
//! the eventfd that wakes it, and up to its 1.0 series updates the two from two threads
//! with no lock: the server's data thread after every cycle, the application's thread
//! after every wake-up. When the two interleave badly the flag says "woken" while the
//! eventfd is empty — the application sleeps in `poll()` and the plugin, which only
//! writes the eventfd when the flag changes, never wakes it again. Upstream fixed it in
//! 1.2; Ubuntu 24.04 ships 1.0.5. The window is a few instructions wide, so it takes a
//! busy machine — a call sharing its screen to several people is one — and then it is
//! permanent: the sharer of a group call heard nobody for the remaining minutes of it.
//!
//! So the call's audio thread watches both directions by their own counters (playout
//! callbacks, microphone frames). One that has not moved for [`QUIET`] gets both streams
//! reopened, exactly as a device switch reopens them. A reopening that does not bring a
//! direction back is spaced out from the next ([`FIRST_GAP`], doubling to [`MAX_GAP`]),
//! and a direction still dead after [`GIVE_UP`] of them in a row is left alone: a
//! microphone that never delivers anything must not cost the speaker a gap every half
//! minute for the rest of the call.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use client_core::call::SAMPLES_PER_FRAME;
use client_core::media::SCREEN_AUDIO_SAMPLES;

use super::{open_streams, probe, FrameRing};

/// How long a direction may go without a single callback before it is taken for dead.
///
/// Every desktop host calls back at least every few tens of milliseconds (the Pulse
/// fallback is asked for 20 ms: see `host_config`), so this is dozens of missed periods,
/// not a slow one — and short enough that a stalled device costs a sentence, not the call.
pub(crate) const QUIET: Duration = Duration::from_millis(1500);
/// The wait after a reopening before the next one, doubling each time up to
/// [`MAX_GAP`]; back to this once both directions have run for [`HEALED`].
const FIRST_GAP: Duration = Duration::from_secs(2);
const MAX_GAP: Duration = Duration::from_secs(30);
const HEALED: Duration = Duration::from_secs(60);
/// Reopenings in a row a direction may stay dead through before it is left as it is.
const GIVE_UP: u32 = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Direction {
    Playout,
    Capture,
}

/// A direction that has stopped.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Stall {
    pub(crate) dir: Direction,
    pub(crate) quiet: Duration,
    /// This is the last reopening it gets.
    pub(crate) last_try: bool,
}

impl std::fmt::Display for Stall {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let ms = self.quiet.as_millis();
        match self.dir {
            Direction::Playout => write!(
                f,
                "the sound device has not asked for audio in {ms} ms (no playout callback, and no error)"
            )?,
            Direction::Capture => write!(
                f,
                "the microphone has delivered nothing in {ms} ms (no capture callback, and no error)"
            )?,
        }
        f.write_str(" — reopening both devices")?;
        if self.last_try {
            f.write_str(" (the last try: if it stays quiet it is left as it is)")?;
        }
        Ok(())
    }
}

/// One direction's counter, and when it last moved.
#[derive(Debug)]
struct Watch {
    count: u64,
    moved: Instant,
    /// Reopenings in a row this direction was dead for, and stayed dead after.
    futile: u32,
}

/// Both directions of the call's audio, watched. See the module docs.
#[derive(Debug)]
pub(crate) struct Liveness {
    watch: [Watch; 2],
    /// When this watchdog last reopened the streams.
    reopened: Option<Instant>,
    gap: Duration,
    next: Instant,
}

/// The two counters, in [`Direction`] order.
pub(crate) fn counts() -> [u64; 2] {
    [probe::PLAYOUT_CB.get(), probe::CAP_PUSH.get()]
}

impl Liveness {
    pub(crate) fn new(now: Instant, counts: [u64; 2]) -> Liveness {
        let watch = |count| Watch {
            count,
            moved: now,
            futile: 0,
        };
        Liveness {
            watch: [watch(counts[0]), watch(counts[1])],
            reopened: None,
            gap: FIRST_GAP,
            next: now,
        }
    }

    /// The streams were (re)built at `now`: each direction's quiet is counted from here.
    pub(crate) fn restart(&mut self, now: Instant, counts: [u64; 2]) {
        for (w, c) in self.watch.iter_mut().zip(counts) {
            w.count = c;
            w.moved = now;
        }
    }

    /// One look. `Some` when a direction has been quiet for [`QUIET`] and may be reopened
    /// now; the caller reopens, calling [`Liveness::reopening`] first and
    /// [`Liveness::restart`] after.
    pub(crate) fn check(&mut self, now: Instant, counts: [u64; 2]) -> Option<Stall> {
        for (w, c) in self.watch.iter_mut().zip(counts) {
            if c != w.count {
                w.count = c;
                w.moved = now;
                w.futile = 0; // it came back
            }
        }
        let dead = [Direction::Playout, Direction::Capture]
            .into_iter()
            .zip(self.watch.iter())
            .find(|(_, w)| now.duration_since(w.moved) >= QUIET && w.futile < GIVE_UP);
        let Some((dir, w)) = dead else {
            if self
                .reopened
                .is_some_and(|at| now.duration_since(at) >= HEALED)
            {
                self.gap = FIRST_GAP;
            }
            return None;
        };
        if now < self.next {
            return None;
        }
        Some(Stall {
            dir,
            quiet: now.duration_since(w.moved),
            last_try: w.futile + 1 == GIVE_UP,
        })
    }

    /// The streams are about to be reopened because of a [`Stall`]: count it against
    /// every direction that is dead now, and space out the next one.
    pub(crate) fn reopening(&mut self, now: Instant) {
        for w in &mut self.watch {
            if now.duration_since(w.moved) >= QUIET {
                w.futile += 1;
            }
        }
        self.reopened = Some(now);
        self.next = now + self.gap;
        self.gap = (self.gap * 2).min(MAX_GAP);
    }
}

/// Drop both streams and build them again — the devices changed, or one of them
/// stopped answering. On failure the call stays without streams (silent rather than
/// ended), and the next change or check tries again.
pub(super) fn reopen(
    streams: &mut Option<(cpal::Stream, cpal::Stream)>,
    cap: &Arc<FrameRing<[i16; SAMPLES_PER_FRAME]>>,
    play: &Arc<FrameRing<[i16; SAMPLES_PER_FRAME]>>,
    aux: &Arc<FrameRing<[i16; SCREEN_AUDIO_SAMPLES]>>,
    starving: &Arc<AtomicBool>,
    stop: &Arc<AtomicBool>,
) -> Result<(), String> {
    // Release the old devices FIRST: many backends refuse to open a device that is still
    // held, and "pin the device I am already on" must not fail. Dropping a cpal stream
    // wakes its worker through a pipe of cpal's own, so this returns even when the
    // device has stopped waking it.
    drop(streams.take());
    // A rebuilt stream starts with an empty device buffer and no cushion.
    starving.store(true, Ordering::Relaxed);
    *streams = Some(open_streams(cap, play, aux, starving, stop)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const TICK: Duration = Duration::from_millis(100);

    /// A watchdog started at `t0` with both counters at zero.
    fn fresh() -> (Liveness, Instant) {
        let t0 = Instant::now();
        (Liveness::new(t0, [0, 0]), t0)
    }

    #[test]
    fn a_running_call_is_never_reopened() {
        let (mut l, t0) = fresh();
        for k in 1..=600u64 {
            // A device period every tick at most: both counters move.
            assert_eq!(l.check(t0 + TICK * k as u32, [k * 5, k * 5]), None);
        }
    }

    #[test]
    fn a_playout_that_stops_is_reopened_after_the_quiet() {
        let (mut l, t0) = fresh();
        assert_eq!(l.check(t0 + TICK, [5, 5]), None);
        // From here the playout callback never comes again; the microphone runs on.
        let mut k = 2u32;
        let stall = loop {
            let now = t0 + TICK * k;
            if let Some(s) = l.check(now, [5, 5 * k as u64]) {
                break (s, now);
            }
            k += 1;
            assert!(k < 100, "never noticed");
        };
        assert_eq!(stall.0.dir, Direction::Playout);
        assert!(stall.0.quiet >= QUIET);
        assert!(stall.1.duration_since(t0 + TICK) < QUIET + TICK * 2);
        assert!(!stall.0.last_try);
    }

    #[test]
    fn a_microphone_that_stops_is_reopened_too() {
        let (mut l, t0) = fresh();
        let now = t0 + QUIET + TICK;
        let s = l
            .check(now, [400, 0])
            .expect("a dead microphone is noticed");
        assert_eq!(s.dir, Direction::Capture);
    }

    #[test]
    fn a_reopening_that_brings_it_back_starts_the_watch_afresh() {
        let (mut l, t0) = fresh();
        let mut now = t0 + QUIET;
        let s = l.check(now, [0, 75]).expect("dead playout");
        assert_eq!(s.dir, Direction::Playout);
        l.reopening(now);
        l.restart(now, [0, 75]);
        // The new stream runs: the playout counter moves again.
        now += TICK;
        assert_eq!(l.check(now, [3, 80]), None);
        // ...for a minute, then the same fault hits again: reopened again, at once
        // (the gap has healed), and not as a last try.
        for k in 1..=650u64 {
            now += TICK;
            assert_eq!(l.check(now, [3 + k, 80 + k]), None);
        }
        let mut again = None;
        for k in 651..=680u64 {
            now += TICK;
            again = l.check(now, [653, 80 + k]);
            if again.is_some() {
                break;
            }
        }
        let again = again.expect("noticed the second time too");
        assert_eq!(again.dir, Direction::Playout);
        assert!(!again.last_try);
    }

    #[test]
    fn reopenings_are_spaced_out_and_end_for_a_direction_that_stays_dead() {
        let (mut l, t0) = fresh();
        let mut now = t0;
        let mut at = Vec::new();
        let mut last = Vec::new();
        // The microphone never delivers anything; the playout runs throughout.
        for k in 1..=2000u64 {
            now += TICK;
            if let Some(s) = l.check(now, [k * 5, 0]) {
                assert_eq!(s.dir, Direction::Capture);
                at.push(now);
                last.push(s.last_try);
                l.reopening(now);
                l.restart(now, [k * 5, 0]);
            }
        }
        assert_eq!(at.len(), GIVE_UP as usize, "reopened {} times", at.len());
        assert_eq!(last.last(), Some(&true));
        assert!(last[..last.len() - 1].iter().all(|l| !l));
        // Each wait is longer than the one before it.
        let waits: Vec<Duration> = at.windows(2).map(|w| w[1] - w[0]).collect();
        assert!(waits.windows(2).all(|w| w[1] > w[0]), "{waits:?}");
    }

    #[test]
    fn a_device_switch_is_not_counted_against_a_direction() {
        let (mut l, t0) = fresh();
        let mut now = t0;
        // Three device switches, each leaving the playout quiet for a moment.
        for _ in 0..3 {
            now += QUIET / 2;
            assert_eq!(l.check(now, [0, 0]), None);
            l.restart(now, [0, 0]);
        }
        // Then the playout really does stop: it is reopened, and not as a last try.
        now += QUIET;
        let s = l.check(now, [0, 0]).expect("noticed");
        assert!(!s.last_try);
    }

    #[test]
    fn the_report_names_the_direction() {
        let s = Stall {
            dir: Direction::Playout,
            quiet: Duration::from_millis(1600),
            last_try: false,
        };
        let line = s.to_string();
        assert!(
            line.contains("1600 ms") && line.contains("playout"),
            "{line}"
        );
    }
}
