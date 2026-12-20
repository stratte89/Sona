//! How wide the peer's picture may be on its way to the webview, decided per track from
//! how the webview is coping.
//!
//! [`super::PEER_MAX_W`] (1280) is where every share starts and where it falls back to:
//! it is the size the display path was capped at because a webview could not keep up
//! with full-size frames. That cap is right for a webview that cannot, and wrong for one
//! that can — a 1920 share in a 2447-px fullscreen tile was shown as 1280 stretched
//! across it. So the cap is lifted, per track, only when the webview has shown it has the
//! room: every frame acknowledged quickly against the frame interval and none refused for
//! [`CLEAN_FOR`], and the tile actually showing more pixels than the cap. At the larger
//! size the same signals are watched more strictly, and the first sign that it is not
//! keeping up — refusals, or acknowledgements taking most of the frame interval — puts
//! the cap back, with a wait before the next attempt that doubles each time (up to
//! [`BACKOFF_MAX`]), so a webview that cannot do it settles at the cap instead of
//! bouncing off it.
//!
//! All of this is about a stream shown *large*. A tile with no more than 640 device pixels
//! across is a thumbnail, and its frames take another road altogether (see
//! `super::frames::small`): they never reach a governor, so nothing learnt from a small
//! picture can raise or lower a large one.
//!
//! Nothing here touches the clock: every method takes `now`, which is what the tests
//! drive. The real-time wrapper is [`super::frames`].

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// Today's cap, and the floor: never less than this goes to the webview (a stream already
/// narrower passes at its own size).
pub(super) const BASE_W: usize = super::PEER_MAX_W;
/// The widest the display path is ever asked to carry: the sender's own top width.
const MAX_W: usize = 1920;
/// Raised widths are whole steps above the cap (1440, 1600, 1760, 1920), rounded *up* from
/// what the tile needs: a tile resized by a few pixels does not resize the frames, and a
/// raised picture is never stretched in the page from fewer pixels than the tile shows.
const STEP_W: usize = 160;
/// Whether the cap can be lifted at all on this platform. Not on Android: a phone's tile
/// rarely has more than 1280 device pixels across, its WebView's delivery path has not
/// been measured, and the cost there is battery and heat as much as frames.
const CAN_RAISE: bool = cfg!(not(target_os = "android"));

/// How long delivery at the cap has to be clean before the cap is lifted. Long enough to
/// see past the opening of a share (keyframes, the sender's own rate settling), short
/// enough that a capable viewer sees the sharp picture within seconds.
const CLEAN_FOR: Duration = Duration::from_secs(5);
/// …and over at least this many acknowledged frames, so a still screen sending a frame a
/// second is judged on more than three of them.
const CLEAN_ACKS: u32 = 10;
/// "Acknowledged quickly", at the cap: send-to-ack within this fraction of the frame
/// interval. A 1920 frame is 2.25× the pixels of a 1280 one, and in the measurements
/// (local rig, WebKitGTK, binary IPC) its unqueued delivery took 2.1× as long (17 ms
/// against 8 ms) — so 0.35 of the interval at the cap is what leaves a 1920 frame inside
/// [`SLOW_FRAC`] of it. 1280 at 20 fps measured 0.16 (steps up); 1280 at 30 fps measured
/// 0.97 (does not).
const UP_FRAC: f64 = 0.35;
/// Above the cap, acknowledgements slower than this fraction of the frame interval mean
/// the webview is spending nearly all of its time on the picture: it may still be taking
/// every frame, but the page around it has stopped responding. Measured: 1600 at 20 fps
/// held every frame at 0.96 of the interval with the page's animation rate down from 68
/// to 41 a second. A real 1920 share at 17 fps on a software-rendered page was given up
/// on this alone, within a second and before a single frame had been refused.
const SLOW_FRAC: f64 = 0.8;
/// Judged on the median of this many acknowledgements of raised-width frames, so one
/// garbage-collection pause does not count as "slow".
const SLOW_ACKS: usize = 5;
/// Two refused frames this close together while raised is the webview not keeping up —
/// one can be the sender's burst after a stall, which refuses at any size. Measured: 1920
/// at 20 fps refused 4 frames a second, so this sees it in about half a second.
const REFUSALS_DOWN: u32 = 2;
const REFUSAL_WINDOW: Duration = Duration::from_secs(2);
/// The wait after a failed raise before the next one, doubling per failure. The same
/// shape as the uplink's own probing (10 s doubling to 320 s): a webview that cannot carry
/// the larger picture is asked again about once every five minutes, at the cost of well
/// under a second of fewer frames each time.
const BACKOFF_MIN: Duration = Duration::from_secs(15);
const BACKOFF_MAX: Duration = Duration::from_secs(320);
/// A raise that held this long before failing was not the webview being unable to do it
/// (something else got in the way): the next attempt waits only [`BACKOFF_MIN`].
const HELD_LONG: Duration = Duration::from_secs(60);
/// The frame interval is smoothed over arrivals; one gap is clamped to this range so a
/// paused share (no frames for seconds) does not make every latency look small.
const GAP_MIN: Duration = Duration::from_millis(5);
const GAP_MAX: Duration = Duration::from_secs(1);
/// Send records kept for matching acknowledgements. Two are ever in flight (the credit in
/// [`super::frames`]); a few more cover acks that go missing.
const SENDS_KEPT: usize = 8;

/// One peer track's display width governor.
#[derive(Debug)]
pub(super) struct Governor {
    /// The widest the track may be sent at right now: [`BASE_W`] or a raised width.
    ceiling: usize,
    /// When the ceiling went above the cap (the raise being tried, or held).
    raised_at: Option<Instant>,
    /// Start of the current clean run at the cap, and the acks counted in it.
    clean_since: Option<Instant>,
    clean_acks: u32,
    /// Not before this may the cap be lifted again; and the wait after the next failure.
    retry_at: Option<Instant>,
    backoff: Duration,
    /// The room the tile has, in device pixels, as the page last reported it. `None` =
    /// not reported (an older page): treated as large.
    room: Option<(u32, u32)>,
    /// The stream's own size, from the latest frame.
    native: (usize, usize),
    /// Smoothed frame interval, seconds.
    interval: Option<f64>,
    last_offer: Option<Instant>,
    /// Frames sent and not yet acknowledged: when, and at what width.
    sends: VecDeque<(Instant, usize)>,
    /// Latencies (seconds) of the latest acknowledgements of raised-width frames.
    raised_lat: VecDeque<f64>,
    /// Refusals while raised, counted from `refusals_from`.
    refusals: u32,
    refusals_from: Option<Instant>,
}

/// What the governor did, for the log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Change {
    Raised(usize),
    Lowered { from: usize, retry_in: Duration },
}

impl Governor {
    pub(super) const fn new() -> Governor {
        Governor {
            ceiling: BASE_W,
            raised_at: None,
            clean_since: None,
            clean_acks: 0,
            retry_at: None,
            backoff: BACKOFF_MIN,
            room: None,
            native: (0, 0),
            interval: None,
            last_offer: None,
            sends: VecDeque::new(),
            raised_lat: VecDeque::new(),
            refusals: 0,
            refusals_from: None,
        }
    }

    /// Forget everything: the page rebound its channel, or the track stopped.
    pub(super) fn reset(&mut self) {
        *self = Governor::new();
    }

    /// A frame of `w`×`h` arrived for this track (whether or not it will be sent).
    pub(super) fn offered(&mut self, now: Instant, w: usize, h: usize) {
        self.native = (w, h);
        if let Some(last) = self.last_offer {
            let gap = now
                .saturating_duration_since(last)
                .clamp(GAP_MIN, GAP_MAX)
                .as_secs_f64();
            self.interval = Some(match self.interval {
                Some(i) => i + (gap - i) / 8.0,
                None => gap,
            });
        }
        self.last_offer = Some(now);
    }

    /// A frame was refused — on this track or, since the webview is one thing, on any
    /// other peer track. Returns a change if it put the cap back.
    pub(super) fn refused(&mut self, now: Instant) -> Option<Change> {
        self.clean_since = None;
        if !self.raised() {
            return None;
        }
        match self.refusals_from {
            Some(t) if now.saturating_duration_since(t) <= REFUSAL_WINDOW => self.refusals += 1,
            _ => {
                self.refusals_from = Some(now);
                self.refusals = 1;
            }
        }
        (self.refusals >= REFUSALS_DOWN).then(|| self.lower(now))
    }

    /// The width to send the frame just offered at. May lift the cap (that is when a raise
    /// is tried: on a frame, with everything known).
    pub(super) fn width(&mut self, now: Instant) -> (usize, Option<Change>) {
        let (nw, _) = self.native;
        if nw <= BASE_W {
            return (nw, None); // nothing to govern: the stream is no wider than the cap
        }
        let want = self.want();
        let mut change = None;
        if want > self.ceiling && self.clean_for(now) && self.retry_at.is_none_or(|t| now >= t) {
            self.ceiling = want;
            self.raised_at = Some(now);
            self.raised_lat.clear();
            self.refusals = 0;
            self.refusals_from = None;
            change = Some(Change::Raised(want));
        }
        (want.min(self.ceiling), change)
    }

    /// The frame was handed to the webview at `width`.
    pub(super) fn sent(&mut self, now: Instant, width: usize) {
        if self.sends.len() == SENDS_KEPT {
            self.sends.pop_front();
        }
        self.sends.push_back((now, width));
    }

    /// The webview acknowledged a frame, reporting the room its tile has now.
    pub(super) fn acked(&mut self, now: Instant, room: Option<(u32, u32)>) -> Option<Change> {
        if room.is_some() {
            self.room = room;
        }
        let (at, width) = self.sends.pop_front()?;
        let latency = now.saturating_duration_since(at).as_secs_f64();
        let interval = self.interval.unwrap_or(GAP_MAX.as_secs_f64());
        if width > BASE_W {
            if !self.raised() {
                return None; // a straggler from a raise already given up
            }
            if self.raised_lat.len() == SLOW_ACKS {
                self.raised_lat.pop_front();
            }
            self.raised_lat.push_back(latency);
            let slow = median(&self.raised_lat) > SLOW_FRAC * interval;
            return (self.raised_lat.len() == SLOW_ACKS && slow).then(|| self.lower(now));
        }
        if latency <= UP_FRAC * interval {
            if self.clean_since.is_none() {
                self.clean_since = Some(now);
                self.clean_acks = 0;
            }
            self.clean_acks += 1;
        } else {
            self.clean_since = None;
        }
        None
    }

    /// The page said how much room the tile has now, apart from any acknowledgement: it
    /// moved, was resized, or the viewer switched which stream is the large one. The same
    /// value an acknowledgement carries, so whichever came last is the one that counts.
    pub(super) fn set_room(&mut self, room: (u32, u32)) {
        self.room = Some(room);
    }

    /// The room the tile has, as the page last said; `None` if it never has.
    pub(super) fn room(&self) -> Option<(u32, u32)> {
        self.room
    }

    /// The acknowledgements stopped and the credit was written off (see `frames`): the
    /// send records no longer match anything.
    pub(super) fn lost(&mut self, now: Instant) -> Option<Change> {
        self.sends.clear();
        self.clean_since = None;
        self.raised().then(|| self.lower(now))
    }

    fn raised(&self) -> bool {
        self.ceiling > BASE_W
    }

    fn clean_for(&self, now: Instant) -> bool {
        self.clean_since
            .is_some_and(|t| now.saturating_duration_since(t) >= CLEAN_FOR)
            && self.clean_acks >= CLEAN_ACKS
    }

    /// The width the tile can use: what it needs rounded up to a step, between the cap
    /// and the stream's own width.
    fn want(&self) -> usize {
        let (nw, nh) = self.native;
        let top = nw.min(MAX_W);
        if !CAN_RAISE || top <= BASE_W {
            return top.min(BASE_W);
        }
        let need = match self.room {
            None => top,
            Some((rw, rh)) if nh > 0 => (rw as usize).min(rh as usize * nw / nh),
            Some((rw, _)) => rw as usize,
        };
        if need <= BASE_W {
            return BASE_W;
        }
        let stepped = BASE_W + (need.min(top) - BASE_W).div_ceil(STEP_W) * STEP_W;
        stepped.min(top)
    }

    fn lower(&mut self, now: Instant) -> Change {
        let from = self.ceiling;
        if self
            .raised_at
            .is_some_and(|t| now.saturating_duration_since(t) >= HELD_LONG)
        {
            self.backoff = BACKOFF_MIN; // it was holding: this is not inability
        }
        let retry_in = self.backoff;
        self.retry_at = Some(now + retry_in);
        self.backoff = (self.backoff * 2).min(BACKOFF_MAX);
        self.ceiling = BASE_W;
        self.raised_at = None;
        self.raised_lat.clear();
        self.refusals = 0;
        self.refusals_from = None;
        self.clean_since = None;
        Change::Lowered { from, retry_in }
    }

    #[cfg(test)]
    fn ceiling(&self) -> usize {
        self.ceiling
    }
}

fn median(v: &VecDeque<f64>) -> f64 {
    let mut s: Vec<f64> = v.iter().copied().collect();
    s.sort_by(|a, b| a.total_cmp(b));
    s[s.len() / 2]
}

#[cfg(test)]
mod tests;
