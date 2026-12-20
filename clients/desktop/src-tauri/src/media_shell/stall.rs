//! When the page has stopped taking frames altogether, ask it to rebind its channel.
//!
//! Peer frames reach the page over a Tauri channel that delivers messages strictly in the
//! order they were sent, holding any that arrive early until the gap before them fills.
//! A frame large enough to travel by fetch can fail to arrive after Tauri has already
//! handed its data out — the fetch is retried, but the data is gone — and then the gap
//! never fills: every later frame is held in the page for the rest of the call, the
//! picture freezes, and the page's memory grows by every frame sent into it. The channel
//! cannot repair that; a fresh one can, and the page already knows how to bind one (it
//! does on every reload, see `bindMediaChannel`).
//!
//! The evidence is the frame credit in [`super::frames`]: acknowledgements stop, and after
//! `ACK_TIMEOUT` the frames in flight are written off. One write-off is a page that went
//! quiet for a second (a long garbage collection, a busy main thread); [`WRITE_OFFS`] in a
//! row with no acknowledgement in between is a page taking nothing at all while frames
//! keep arriving. A page that is merely slow still acknowledges — late — and every
//! acknowledgement starts the count again; a share sending nothing (a still screen from a
//! source that only sends changes) writes nothing off, because write-offs only happen when
//! a frame is offered. The request is rate-limited, doubling while requests go unanswered,
//! so a page that is simply gone is not asked in a loop.
//!
//! Pure: every method takes `now`.

use std::time::{Duration, Instant};

/// Consecutive write-offs, with no acknowledgement between them, that mean the page has
/// stopped taking frames. Each is a second without one; two is a picture frozen for two
/// seconds while frames keep coming.
const WRITE_OFFS: u32 = 2;
/// The wait before asking again when the last request brought nothing back, doubling up to
/// [`COOLDOWN_MAX`]. An acknowledgement after a request ends the backoff.
const COOLDOWN_MIN: Duration = Duration::from_secs(10);
const COOLDOWN_MAX: Duration = Duration::from_secs(320);

#[derive(Debug)]
pub(super) struct StallWatch {
    write_offs: u32,
    /// Write-offs since the page last acknowledged anything — not reset by asking it to
    /// rebind, which is what [`StallWatch::deaf`] needs.
    quiet: u32,
    asked_at: Option<Instant>,
    cooldown: Duration,
    /// A request went out and no acknowledgement has come back since.
    unanswered: bool,
}

impl StallWatch {
    pub(super) const fn new() -> StallWatch {
        StallWatch {
            write_offs: 0,
            quiet: 0,
            asked_at: None,
            cooldown: COOLDOWN_MIN,
            unanswered: false,
        }
    }

    /// The page acknowledged a frame: it is taking them.
    pub(super) fn acked(&mut self) {
        self.write_offs = 0;
        self.quiet = 0;
        if self.unanswered {
            self.unanswered = false;
            self.cooldown = COOLDOWN_MIN;
        }
    }

    /// The page bound a (new) channel: nothing outstanding counts any more.
    pub(super) fn rebound(&mut self) {
        self.write_offs = 0;
        self.quiet = 0;
    }

    /// The page has taken nothing at all for [`WRITE_OFFS`] write-offs in a row: what is
    /// sent to it now piles up wherever it is going (Tauri parks every large payload in an
    /// unbounded map until the page fetches it), so only a trickle should go — enough to
    /// notice it taking frames again. Reasons it happens: a wedged channel, which a rebind
    /// cures; and a page that is not there to take anything, which nothing does — on
    /// Android the Activity can be gone (swiped away, re-created) while the call carries on
    /// in its service, for as long as the call lasts.
    pub(super) fn deaf(&self) -> bool {
        self.quiet >= WRITE_OFFS
    }

    /// Frames in flight were written off for want of acknowledgements. `true` = ask the
    /// page to rebind its channel now.
    pub(super) fn written_off(&mut self, now: Instant) -> bool {
        self.write_offs += 1;
        self.quiet = self.quiet.saturating_add(1);
        if self.write_offs < WRITE_OFFS {
            return false;
        }
        if self
            .asked_at
            .is_some_and(|t| now.saturating_duration_since(t) < self.cooldown)
        {
            return false;
        }
        if self.unanswered && self.asked_at.is_some() {
            // The last request changed nothing: wait longer before the next.
            self.cooldown = (self.cooldown * 2).min(COOLDOWN_MAX);
        }
        self.asked_at = Some(now);
        self.unanswered = true;
        self.write_offs = 0;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: Duration = Duration::from_secs(1);

    #[test]
    fn a_page_that_stops_taking_frames_is_asked_to_rebind_after_two_seconds() {
        let mut w = StallWatch::new();
        let t0 = Instant::now();
        assert!(!w.written_off(t0 + S), "one quiet second is not a stall");
        assert!(w.written_off(t0 + 2 * S));
        // The new channel works: acknowledgements resume and the watch is quiet again.
        w.rebound();
        w.acked();
        assert!(!w.written_off(t0 + 30 * S));
    }

    #[test]
    fn a_slow_page_is_never_asked() {
        // Acknowledgements arriving late, with a write-off between some of them, for an hour:
        // never two write-offs in a row without an acknowledgement.
        let mut w = StallWatch::new();
        let t0 = Instant::now();
        for i in 0..3600u32 {
            if i % 3 == 0 {
                assert!(!w.written_off(t0 + i * S), "asked at {i} s");
            }
            w.acked();
        }
    }

    #[test]
    fn nothing_offered_means_nothing_written_off_and_nothing_asked() {
        // A still share from a change-only source sends nothing for minutes. The watch only
        // moves when a frame is offered (write-offs happen in `reserve`), so with no calls
        // at all there is nothing to fire — and an hour later, a single write-off is still
        // only one.
        let mut w = StallWatch::new();
        let t0 = Instant::now();
        assert!(!w.written_off(t0 + 3600 * S));
    }

    #[test]
    fn a_page_that_is_gone_is_asked_less_and_less_often() {
        let mut w = StallWatch::new();
        let t0 = Instant::now();
        let mut asked = vec![];
        // One write-off a second, for an hour, and nothing ever acknowledged.
        for i in 1..=3600u32 {
            if w.written_off(t0 + i * S) {
                asked.push(i);
            }
        }
        let gaps: Vec<u32> = asked.windows(2).map(|p| p[1] - p[0]).collect();
        assert_eq!(asked[0], 2);
        assert!(gaps.windows(2).all(|p| p[1] >= p[0]), "gaps {gaps:?}");
        assert_eq!(*gaps.last().unwrap(), 320, "gaps {gaps:?}");
        assert!(asked.len() <= 16, "{} requests in an hour", asked.len());
    }

    #[test]
    fn an_answered_request_resets_the_backoff() {
        let mut w = StallWatch::new();
        let t0 = Instant::now();
        // Two unanswered requests: the wait has grown to 20 s.
        assert!(!w.written_off(t0 + S));
        assert!(w.written_off(t0 + 2 * S));
        assert!(!w.written_off(t0 + 3 * S));
        assert!(w.written_off(t0 + 12 * S));
        assert!(!w.written_off(t0 + 13 * S));
        assert!(!w.written_off(t0 + 24 * S), "within the doubled wait");
        // The page comes back.
        w.acked();
        // Much later it stalls again: asked after two write-offs, and the wait after that
        // is the short one again.
        assert!(!w.written_off(t0 + 100 * S));
        assert!(w.written_off(t0 + 101 * S));
        assert!(!w.written_off(t0 + 102 * S));
        assert!(w.written_off(t0 + 111 * S));
    }

    #[test]
    fn a_rebind_by_the_page_itself_starts_the_count_again() {
        let mut w = StallWatch::new();
        let t0 = Instant::now();
        assert!(!w.written_off(t0 + S));
        w.rebound(); // a reload, or a call starting
        assert!(!w.written_off(t0 + 2 * S));
        assert!(w.written_off(t0 + 3 * S));
    }
}
