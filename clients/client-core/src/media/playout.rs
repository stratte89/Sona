//! Showing video at an even pace when it does not arrive at one.
//!
//! Frames used to go to the screen the instant they were decoded. On a steady link that
//! is ideal. On an unsteady one — and the reliable transports video rides are unsteady in
//! a particular way: a single lost packet holds back everything behind it, then releases
//! it all at once — the picture freezes, then lurches through whatever piled up. The
//! voice next to it has always had a jitter buffer for exactly this; video had nothing.
//!
//! This is the small buffer that fixes it. Each frame carries the time it was captured
//! ([`super::stamp`]), so the gaps between frames *as captured* are known, and a frame is
//! shown that long after its predecessor rather than whenever the network happened to
//! deliver it. The cost is a short, deliberate delay — [`FLOOR`] on a clean link, more on
//! one that has shown it needs more, never past [`CEILING`] — which is the same trade the
//! audio already makes, and brings the picture closer to the sound rather than further.
//!
//! What it must not do is turn a buffer back into a backlog. So:
//!
//! * **Stale frames are skipped, not played.** When several frames are due at once —
//!   which is what the end of a stall looks like — only the newest is shown. Playing the
//!   others "to catch up" is how a live picture becomes a recording of one.
//! * **The queue is short and bounded.** A frame that would not fit pushes the oldest out.
//! * **No stamp, no buffer.** A sender from before stamps existed is shown exactly as it
//!   always was, frame by frame on arrival.
//!
//! Like [`super::uplink`], this is arithmetic on times handed in by the caller — the
//! decode task owns the clock and the timer — so it can be tested against an arrival
//! pattern rather than against a network.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// The delay on a link with no jitter worth the name. Under a tenth of a second: not
/// something anyone perceives in a shared screen, and enough to absorb the ordinary
/// unevenness of frames crossing two hops and a relay.
pub(crate) const FLOOR: Duration = Duration::from_millis(80);
/// The most delay jitter is ever allowed to buy. Past this the picture is late enough
/// that pointing at something while talking about it stops working, and a link this
/// uneven is better served by the occasional visible skip.
pub(crate) const CEILING: Duration = Duration::from_millis(250);
/// Added to the measured jitter, so that a frame exactly as late as the worst one seen
/// recently still makes its slot.
const MARGIN: Duration = Duration::from_millis(25);
/// How quickly measured jitter is forgotten: it halves this often. Slow on purpose — a
/// link that stalled once will stall again, and re-learning the depth costs a freeze.
const HALF_LIFE: Duration = Duration::from_secs(8);
/// How far one late frame moves the estimate towards its own lateness.
///
/// Not all the way. One frame arriving very late is usually a keyframe — several times
/// the size of its neighbours, and on a slow link that much longer in transit — and
/// holding every frame back for the next quarter of a minute because of it would spend
/// the delay on the one frame that could not have been helped. A link that is
/// *routinely* late gets there in a handful of frames.
const ATTACK: f64 = 0.3;
/// Window over which the fastest transit is tracked. Short enough to follow the two
/// clocks drifting apart, long enough to always contain a frame that was not delayed.
const TRANSIT_WINDOW: Duration = Duration::from_secs(15);
/// Frames held at most. At 20 fps this is well past [`CEILING`]; it is a memory bound
/// (a 1080p frame is 3 MB), not a tuning knob.
const MAX_HELD: usize = 10;
/// A transit time this far from anything seen means the sender's clock restarted, not
/// that the network did something extraordinary. Start over.
const DISCONTINUITY: i64 = 5_000;

struct Held<F> {
    due: Instant,
    frame: F,
}

/// De-jitters one video track. Generic over the frame so the tests need not build
/// megabyte buffers.
pub(crate) struct Dejitter<F> {
    /// The first arrival; every time below is milliseconds since it.
    epoch: Option<Instant>,
    /// `(arrival ms, arrival ms − stamp)` — a sliding-window minimum, kept monotonic so
    /// the front is always the fastest transit still inside the window.
    fastest: VecDeque<(i64, i64)>,
    /// Lateness beyond the fastest transit: pulled up by late frames, decaying between.
    jitter_ms: f64,
    jitter_at: Option<Instant>,
    held: VecDeque<Held<F>>,
    /// Frames that may be held right now; see [`Dejitter::room`].
    room: usize,
    /// Frames skipped because a newer one was already due. For diagnostics.
    skipped: u64,
}

impl<F> Dejitter<F> {
    pub(crate) fn new() -> Dejitter<F> {
        Dejitter {
            epoch: None,
            fastest: VecDeque::new(),
            jitter_ms: 0.0,
            jitter_at: None,
            held: VecDeque::new(),
            room: MAX_HELD,
            skipped: 0,
        }
    }

    /// Forget everything: the track stopped, or its timeline restarted.
    pub(crate) fn reset(&mut self) {
        *self = Dejitter::new();
    }

    /// The delay currently being applied.
    pub(crate) fn hold(&self, now: Instant) -> Duration {
        (Duration::from_secs_f64(self.jitter(now) / 1000.0) + MARGIN).clamp(FLOOR, CEILING)
    }

    #[cfg(test)]
    pub(crate) fn skipped(&self) -> u64 {
        self.skipped
    }

    fn jitter(&self, now: Instant) -> f64 {
        let Some(at) = self.jitter_at else {
            return 0.0;
        };
        let halves = now.saturating_duration_since(at).as_secs_f64() / HALF_LIFE.as_secs_f64();
        self.jitter_ms * 0.5f64.powf(halves)
    }

    /// Take a decoded frame. `stamp` is the sender's capture time in milliseconds, if the
    /// frame carried one.
    pub(crate) fn push(&mut self, stamp: Option<u32>, frame: F, now: Instant) {
        let Some(stamp) = stamp else {
            // An unstamped frame cannot be timed, so it is not delayed either — and
            // nothing timed may be left queued behind it to show up out of order.
            self.reset();
            self.held.push_back(Held { due: now, frame });
            return;
        };
        let epoch = *self.epoch.get_or_insert(now);
        let arrived = now.saturating_duration_since(epoch).as_millis() as i64;
        let mut transit = arrived - stamp as i64;

        if let Some(&(_, best)) = self.fastest.front() {
            if (transit - best).abs() > DISCONTINUITY {
                let pending = std::mem::take(&mut self.held);
                self.reset();
                self.held = pending;
                self.epoch = Some(now);
                transit = -(stamp as i64);
            }
        }
        let arrived = if self.fastest.is_empty() { 0 } else { arrived };

        // Sliding-window minimum of transit.
        while self.fastest.back().is_some_and(|&(_, t)| t >= transit) {
            self.fastest.pop_back();
        }
        self.fastest.push_back((arrived, transit));
        while self
            .fastest
            .front()
            .is_some_and(|&(at, _)| arrived - at > TRANSIT_WINDOW.as_millis() as i64)
        {
            self.fastest.pop_front();
        }
        let best = self.fastest.front().map_or(transit, |&(_, t)| t);

        // How much later than the fastest frame this one was: the jitter to cover.
        // Capped where the hold is: lateness past the ceiling buys no more delay, and
        // remembering it in full would only make the delay slower to come back down.
        let late = ((transit - best).max(0) as f64).min(CEILING.as_millis() as f64);
        let current = self.jitter(now);
        if late > current {
            self.jitter_ms = current + (late - current) * ATTACK;
            self.jitter_at = Some(now);
        }

        // Shown `hold` after the moment a frame with this stamp would have arrived had
        // it travelled as fast as the fastest one.
        let ideal = Duration::from_millis((stamp as i64 + best).max(0) as u64);
        let epoch = self.epoch.unwrap_or(now);
        let due = epoch + ideal + self.hold(now);

        while self.held.len() >= self.room.clamp(1, MAX_HELD) {
            self.held.pop_front();
            self.skipped += 1;
        }
        self.held.push_back(Held { due, frame });
    }

    /// Hold at most this many frames from now on (never more than [`MAX_HELD`]).
    ///
    /// The count alone is a bound on time, not on memory: a decoded frame is as large
    /// as the peer's stream says it is, up to 4096×4096, and ten of those is a quarter
    /// of a gigabyte a call peer could make this end allocate. The caller knows how
    /// large its frames are and says how many of them it will pay for.
    pub(crate) fn room(&mut self, frames: usize) {
        self.room = frames;
    }

    /// When the next frame becomes due, if any is held.
    pub(crate) fn next_due(&self) -> Option<Instant> {
        self.held.front().map(|h| h.due)
    }

    /// The frame to show now, if one is due.
    ///
    /// The **newest** due frame: anything older that is also due has been overtaken and
    /// is dropped. Frames reach here in capture order, so the queue is in due order too
    /// apart from the hold changing between two pushes — which is why this checks each
    /// frame rather than assuming.
    pub(crate) fn pop_due(&mut self, now: Instant) -> Option<F> {
        let mut show = None;
        while self.held.front().is_some_and(|h| h.due <= now) {
            if show.is_some() {
                self.skipped += 1;
            }
            show = self.held.pop_front().map(|h| h.frame);
        }
        show
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Feed `(stamp ms, arrival ms)` pairs and collect `(frame id, shown at ms)`.
    fn play(arrivals: &[(u32, u64)]) -> (Vec<(usize, u64)>, Dejitter<usize>) {
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let mut dj = Dejitter::new();
        let mut shown = Vec::new();
        let mut next = 0usize;
        let end = arrivals.last().map_or(0, |a| a.1) + 1000;
        for now in 0..end {
            while next < arrivals.len() && arrivals[next].1 <= now {
                dj.push(Some(arrivals[next].0), next, at(now));
                next += 1;
            }
            if let Some(id) = dj.pop_due(at(now)) {
                shown.push((id, now));
            }
        }
        (shown, dj)
    }

    fn gaps(shown: &[(usize, u64)]) -> Vec<u64> {
        shown.windows(2).map(|w| w[1].1 - w[0].1).collect()
    }

    #[test]
    fn a_steady_stream_is_shown_steadily_one_floor_late() {
        let arrivals: Vec<(u32, u64)> = (0..100).map(|i| (i * 50, 500 + i as u64 * 50)).collect();
        let (shown, dj) = play(&arrivals);
        assert_eq!(shown.len(), 100, "every frame of a clean stream is shown");
        assert!(gaps(&shown).iter().all(|g| *g == 50));
        // Frame 0 arrived at 500 and is shown one floor later.
        assert_eq!(shown[0].1, 500 + FLOOR.as_millis() as u64);
        assert_eq!(dj.skipped(), 0);
    }

    /// The whole point. Frames captured 50 ms apart arrive up to 60 ms late in no
    /// particular pattern; shown on arrival that is a visibly uneven picture, and through
    /// the buffer it is an even one.
    #[test]
    fn uneven_arrivals_come_out_even() {
        let mut seed = 7u64;
        let mut last = 0u64;
        let arrivals: Vec<(u32, u64)> = (0..200)
            .map(|i| {
                seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
                // A reliable transport delivers in order: a frame can be late, but it
                // cannot overtake the one before it.
                last = (500 + i as u64 * 50 + (seed >> 33) % 60).max(last);
                (i * 50, last)
            })
            .collect();
        let raw: Vec<u64> = arrivals.windows(2).map(|w| w[1].1 - w[0].1).collect();
        let uneven = raw.iter().filter(|g| g.abs_diff(50) > 10).count();
        assert!(uneven > 50, "the input is supposed to be uneven");

        let (shown, _) = play(&arrivals);
        assert!(shown.len() >= 198, "{} of 200 shown", shown.len());
        // Once the first second has taught it the jitter, the pace is the capture pace.
        let settled = &gaps(&shown)[25..];
        let off = settled.iter().filter(|g| g.abs_diff(50) > 10).count();
        assert!(
            off <= 2,
            "{off} of {} gaps were still uneven: {settled:?}",
            settled.len()
        );
    }

    /// A stall, then everything it held back at once — what a lost packet does to a
    /// reliable stream. The pile must not be played through: the newest frame is shown
    /// and the picture is live again immediately.
    #[test]
    fn a_burst_after_a_stall_is_skipped_through_not_played_back() {
        let mut arrivals: Vec<(u32, u64)> =
            (0..20).map(|i| (i * 50, 500 + i as u64 * 50)).collect();
        // Frames 20..32 were captured on schedule and all arrive together, 600 ms late.
        let burst_at = 500 + 31 * 50 + 30;
        for i in 20..32u32 {
            arrivals.push((i * 50, burst_at));
        }
        for i in 32..80u32 {
            arrivals.push((i * 50, 500 + i as u64 * 50));
        }
        let (shown, dj) = play(&arrivals);
        // Something from the burst is on screen within a few milliseconds of it landing…
        let first_after = shown.iter().find(|(_, at)| *at >= burst_at).unwrap();
        assert!(
            first_after.1 - burst_at <= 5,
            "the burst waited: {first_after:?}"
        );
        // …and it is not the oldest frame of the burst. The stall taught the buffer how
        // deep this link needs it, so playback resumes from the newest frame that depth
        // has already let go of, and the frames after it are shown on time rather than
        // all at once.
        assert!(
            first_after.0 >= 24,
            "resumed from frame {} of a burst spanning 20..=31",
            first_after.0
        );
        assert!(
            dj.skipped() >= 4,
            "only {} stale frames skipped",
            dj.skipped()
        );
        let after: Vec<u64> = shown
            .iter()
            .filter(|(id, _)| (first_after.0..32).contains(id))
            .map(|(_, at)| *at)
            .collect();
        // The frame shown at once is the catch-up; from the next one on, the pace is
        // the pace they were captured at.
        assert!(
            after[1..].windows(2).all(|w| w[1] - w[0] == 50),
            "the rest of the burst was not paced: {after:?}"
        );
        // Nothing is ever shown out of order.
        assert!(shown.windows(2).all(|w| w[0].0 < w[1].0));
        // And the picture never falls behind afterwards: every later frame is on screen
        // within the ceiling of when it was captured.
        for (id, at) in shown.iter().filter(|(id, _)| *id >= 32) {
            let captured = 500 + *id as u64 * 50;
            assert!(
                at - captured <= CEILING.as_millis() as u64 + 5,
                "frame {id} shown {} ms after capture",
                at - captured
            );
        }
    }

    #[test]
    fn the_delay_grows_for_a_jittery_link_stays_capped_and_comes_back_down() {
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let mut dj = Dejitter::new();
        dj.push(Some(0), 0usize, at(0));
        assert_eq!(dj.hold(at(0)), FLOOR);
        // One frame 150 ms late — a keyframe, say — moves the delay, but not all the way.
        dj.push(Some(50), 1, at(200));
        let after_one = dj.hold(at(200));
        assert!(
            after_one < Duration::from_millis(150),
            "one late frame bought {after_one:?} of delay"
        );
        // A link that is late as a habit gets the whole of it within a second.
        let mut now = 200;
        for i in 2..22u32 {
            now = i as u64 * 50 + if i % 2 == 0 { 150 } else { 0 };
            dj.push(Some(i * 50), i as usize, at(now));
        }
        let settled = dj.hold(at(now));
        assert!(
            settled >= Duration::from_millis(150) && settled <= Duration::from_millis(150) + MARGIN,
            "settled on {settled:?} for a link that is 150 ms late every other frame"
        );
        // Seconds late, repeatedly: capped.
        for i in 22..40u32 {
            now = i as u64 * 50 + 3000;
            dj.push(Some(i * 50), i as usize, at(now));
        }
        assert_eq!(dj.hold(at(now)), CEILING);
        // Forgotten over the following minute of clean arrivals. (The burst above moved
        // nothing but the estimate: these arrive exactly as fast as the fastest did.)
        while dj.pop_due(at(now + 10_000)).is_some() {}
        for i in 40..1240u32 {
            let t = now + (i as u64 - 40) * 50;
            dj.push(Some(i * 50 + 3000), i as usize, at(t));
            while dj.pop_due(at(t)).is_some() {}
        }
        assert_eq!(dj.hold(at(now + 60_000)), FLOOR);
    }

    #[test]
    fn a_sender_without_stamps_is_shown_on_arrival() {
        let t0 = Instant::now();
        let mut dj = Dejitter::new();
        dj.push(None, 1usize, t0);
        assert_eq!(dj.next_due(), Some(t0));
        assert_eq!(dj.pop_due(t0), Some(1));
        assert_eq!(dj.pop_due(t0), None);
    }

    #[test]
    fn the_queue_is_bounded_and_a_restarted_clock_starts_over() {
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let mut dj = Dejitter::new();
        // Thirty frames arriving in the same millisecond, all due later.
        for i in 0..30u32 {
            dj.push(Some(i * 50), i as usize, at(0));
        }
        assert_eq!(dj.held.len(), MAX_HELD);
        while dj.pop_due(at(10_000)).is_some() {}

        // The sender's clock jumps back to zero (a new share on a new session clock).
        dj.push(Some(0), 100, at(20_000));
        let due = dj.next_due().unwrap();
        assert!(
            due >= at(20_000) && due <= at(20_000) + CEILING,
            "a restarted clock was scheduled against the old one"
        );
    }
}
