//! How long a call was connected: the one clock the call-history chip reads.
//!
//! Every call — 1:1 or group, through every drop, resume and ending — carries one
//! [`CallClock`], made when this device takes the call up and handed on (never copied out
//! and back in) to the state that holds the call next: a dropped 1:1 call's
//! `PendingReconnect`, the resumed session's `CallCtl`. A new call makes a new one, so
//! nothing of one call can reach the next one's chip.
//!
//! What it counts:
//! - **From** the first moment this device heard the other end (1:1: the first voice frame
//!   that opened; a group call: the first member heard), **to** the last moment it still did:
//!   now, if the call is up as it ends; otherwise when its media was lost.
//! - A gap the call came back from within its reconnect window (a resumed leg, a group pair
//!   brought back: [`GAP_COUNTS_UP_TO`]) counts — the call went on through "reconnecting…".
//!   One it never came back from does not: the window spent before a give-up, a hang-up or
//!   the peer's ending is not call time. Nor does a longer silence that someone ended later
//!   (alone in a group call until a member joined again): that was not a drop being bridged.
//! - Time the machine was asleep never counts. Durations are read off a clock that stops
//!   while the system is suspended and never steps ([`awake`]), never off the wall clock: an
//!   NTP step, a clock changed by hand, or a laptop that slept through the end of a call
//!   and read the peer's hang-up when it woke would otherwise all be "call time".
//! - Last line of defence: what it measured can never be longer than the wall time since
//!   this device took the call up. If it is, the two clocks disagree (the wall clock was set
//!   back), the true length cannot be known, and the chip says "Call" with no duration.
//! - Settled once: [`CallClock::settle`] hands the outcome out to the first ending that
//!   asks; every later one finds nothing to write, so one call is one chip.

use std::sync::{Arc, Mutex};
use std::time::Duration;

/// How far the wall clock may run behind the awake clock over one call before the two are
/// said to disagree: rate correction (NTP slews at most 500 ppm: 22 s over twelve hours) and
/// whole-second wall stamps, with room to spare. A wall clock set back by more than this
/// during a call leaves its length unknowable.
const CLOCKS_AGREE_WITHIN: u64 = 120;

/// The longest gap in hearing the other end that still counts as call time: the reconnect
/// windows (`state::resume_window`, `group_pump::RECONNECTING_WINDOW`, two minutes from the
/// drop being noticed) and the up-to-8 s of noticing it, with a margin.
const GAP_COUNTS_UP_TO: Duration = Duration::from_secs(150);

/// A moment, on both clocks.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Stamp {
    /// [`awake`]: what durations are measured on.
    pub(crate) awake: Duration,
    /// Unix seconds: only for comparing with other devices (`group_takeover`) and for the
    /// sanity bound.
    pub(crate) wall: u64,
}

impl Stamp {
    pub(crate) fn now() -> Stamp {
        Stamp {
            awake: awake(),
            wall: crate::now_secs(),
        }
    }
}

/// Time the machine has been awake, from an arbitrary origin: it does not advance while the
/// system is suspended or hibernating, and is never stepped.
///
/// Linux and Android: `CLOCK_MONOTONIC` (what `std::time::Instant` reads there), which the
/// kernel stops across suspend. Windows: the *unbiased* interrupt time, which excludes sleep
/// and hibernation (`QueryPerformanceCounter`, behind `Instant` there, includes them).
#[cfg(not(windows))]
pub(crate) fn awake() -> Duration {
    static ORIGIN: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    BEFORE + ORIGIN.get_or_init(std::time::Instant::now).elapsed()
}

/// Added to every reading: the origin is arbitrary, and counted from a day before it a stamp
/// moved back in time (as tests do) never underflows — also on a machine that started
/// minutes ago.
const BEFORE: Duration = Duration::from_secs(86_400);

#[cfg(windows)]
pub(crate) fn awake() -> Duration {
    let mut hundreds_of_ns = 0u64;
    // SAFETY: writes one u64 through a valid pointer; no other contract.
    unsafe {
        windows_sys::Win32::System::WindowsProgramming::QueryUnbiasedInterruptTime(
            &mut hundreds_of_ns,
        );
    }
    BEFORE + Duration::from_nanos(hundreds_of_ns.saturating_mul(100))
}

/// What a call's chip can say about how long it was connected.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Connected {
    /// This device never heard the other end.
    Never,
    /// Connected this many seconds.
    For(u64),
    /// Connected, for a length that cannot be known (see the module's sanity bound).
    Unknown,
}

#[derive(Debug)]
struct Span {
    /// When this device took the call up.
    began: Stamp,
    /// First heard.
    first: Option<Stamp>,
    /// While the media is down: when it was lost. `None` while it is up (or never was).
    lost: Option<Stamp>,
    /// Gaps heard again too late to be call time ([`GAP_COUNTS_UP_TO`]).
    excluded: Duration,
    /// The chip has been written.
    settled: bool,
}

/// One call's connected time. Clones share it: the clone is how it travels with the call.
#[derive(Clone, Debug)]
pub(crate) struct CallClock(Arc<Mutex<Span>>);

impl Default for CallClock {
    fn default() -> Self {
        CallClock::new()
    }
}

impl CallClock {
    /// A call this device has just taken up.
    pub(crate) fn new() -> CallClock {
        CallClock(Arc::new(Mutex::new(Span {
            began: Stamp::now(),
            first: None,
            lost: None,
            excluded: Duration::ZERO,
            settled: false,
        })))
    }

    fn span(&self) -> std::sync::MutexGuard<'_, Span> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// The other end is heard (again): the call is up from now.
    pub(crate) fn heard(&self) {
        let now = Stamp::now();
        let mut span = self.span();
        span.first.get_or_insert(now);
        if let Some(lost) = span.lost.take() {
            let gap = now.awake.saturating_sub(lost.awake);
            if gap > GAP_COUNTS_UP_TO {
                span.excluded += gap;
            }
        }
    }

    /// The call's media is gone (a leg dropped, a session ended): if it is not heard again,
    /// this is where its connected time stops. The first loss counts, not a later report of
    /// the same one.
    pub(crate) fn lost(&self) {
        let now = Stamp::now();
        let mut span = self.span();
        if span.first.is_some() && span.lost.is_none() {
            span.lost = Some(now);
        }
    }

    /// The same call's clock (a clone of this one).
    pub(crate) fn same(&self, other: &CallClock) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    /// Whether this device has heard the other end in this call, now or before.
    pub(crate) fn ever_heard(&self) -> bool {
        self.span().first.is_some()
    }

    /// Wall time this device first heard the other end, for comparing with our other devices.
    pub(crate) fn first_heard_wall(&self) -> Option<u64> {
        self.span().first.map(|stamp| stamp.wall)
    }

    /// How long it has been connected so far (for the log; settles nothing).
    pub(crate) fn connected(&self) -> Connected {
        measure(&self.span(), Stamp::now())
    }

    /// The call is over: how long it was connected — once. `None` if its chip was already
    /// written by another ending.
    pub(crate) fn settle(&self) -> Option<Connected> {
        let now = Stamp::now();
        let mut span = self.span();
        if std::mem::replace(&mut span.settled, true) {
            return None;
        }
        Some(measure(&span, now))
    }

    /// A clock first heard `connected` seconds ago, on both clocks.
    #[cfg(test)]
    pub(crate) fn connected_for(connected: u64) -> CallClock {
        let clock = CallClock::new();
        clock.shift(|span| {
            let then = back(span.began, connected, connected);
            span.began = then;
            span.first = Some(then);
        });
        clock
    }

    /// Move this clock's past: `f` rewrites its stamps (tests stand in for time passing).
    #[cfg(test)]
    pub(crate) fn shift(&self, f: impl FnOnce(&mut SpanEdit)) {
        let mut span = self.span();
        let mut edit = SpanEdit {
            began: span.began,
            first: span.first,
            lost: span.lost,
        };
        f(&mut edit);
        span.began = edit.began;
        span.first = edit.first;
        span.lost = edit.lost;
    }
}

/// The stamps of a [`CallClock`], for a test to rewrite.
#[cfg(test)]
pub(crate) struct SpanEdit {
    pub(crate) began: Stamp,
    pub(crate) first: Option<Stamp>,
    pub(crate) lost: Option<Stamp>,
}

/// `stamp` moved `awake` seconds back on the awake clock and `wall` on the wall clock.
#[cfg(test)]
pub(crate) fn back(stamp: Stamp, awake: u64, wall: u64) -> Stamp {
    Stamp {
        awake: stamp.awake.saturating_sub(Duration::from_secs(awake)),
        wall: stamp.wall.saturating_sub(wall),
    }
}

/// The rule in the module's doc, at `now`.
fn measure(span: &Span, now: Stamp) -> Connected {
    let Some(first) = span.first else {
        return Connected::Never;
    };
    let end = span.lost.unwrap_or(now);
    let Some(connected) = end
        .awake
        .checked_sub(first.awake)
        .and_then(|span_of_it| span_of_it.checked_sub(span.excluded))
    else {
        return Connected::Unknown;
    };
    let connected = connected.as_secs();
    // Never longer than the wall clock says this device has had the call at all.
    let had_it = now.wall.saturating_sub(span.began.wall);
    if connected > had_it.saturating_add(CLOCKS_AGREE_WITHIN) {
        return Connected::Unknown;
    }
    Connected::For(connected)
}

/// Outcome label for a call WE were part of when it ended: a connected call shows how long
/// it was connected (none, if that cannot be known); a caller-side call that never connected
/// is "Unanswered" (no pickup or declined — outwardly the same); a callee-side one that
/// never connected (accepted but the media leg never came up) is just "Call".
pub(crate) fn call_end_label(kind: &str, caller: bool, connected: Connected) -> String {
    match connected {
        Connected::For(secs) => format!("📞 {kind} · {}", length_text(secs)),
        Connected::Never if caller => format!("📞 Unanswered {}", kind.to_lowercase()),
        Connected::Never | Connected::Unknown => format!("📞 {kind}"),
    }
}

/// The chip of a 1:1 call that ended — the one way every ending writes it, and once per call
/// ([`CallClock::settle`]).
pub(crate) fn log_call_end(
    s: &mut crate::Session,
    peer_key: &str,
    caller: bool,
    clock: &CallClock,
) {
    if let Some(connected) = clock.settle() {
        crate::log_call_event(s, peer_key, &call_end_label("Call", caller, connected));
    }
}

/// [`log_call_end`] for a group call. `caller`: an ending that never connected reads
/// "Unanswered group call".
pub(crate) fn log_group_call_end(
    s: &mut crate::Session,
    group_id: &str,
    caller: bool,
    clock: &CallClock,
) {
    if let Some(connected) = clock.settle() {
        crate::log_group_call_event(
            s,
            group_id,
            &call_end_label("Group call", caller, connected),
        );
    }
}

/// "4:07", or "1:04:07" from an hour on.
pub(crate) fn length_text(secs: u64) -> String {
    let (h, m, s) = (secs / 3600, secs / 60 % 60, secs % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn span(first: Option<Stamp>, lost: Option<Stamp>, began: Stamp) -> Span {
        Span {
            began,
            first,
            lost,
            excluded: Duration::ZERO,
            settled: false,
        }
    }

    fn at(awake: u64, wall: u64) -> Stamp {
        Stamp {
            awake: Duration::from_secs(awake),
            wall,
        }
    }

    #[test]
    fn lengths_read_as_clocks() {
        assert_eq!(length_text(0), "0:00");
        assert_eq!(length_text(59), "0:59");
        assert_eq!(length_text(252), "4:12");
        assert_eq!(length_text(3599), "59:59");
        assert_eq!(length_text(3600), "1:00:00");
        assert_eq!(length_text(41_235), "11:27:15");
        assert_eq!(length_text(36 * 3600 + 5), "36:00:05");
    }

    /// A call that was up when it ended: up to now. One that was lost: up to the loss.
    #[test]
    fn up_to_now_or_to_the_loss() {
        let began = at(1_000, 50_000);
        let first = at(1_010, 50_010);
        let now = at(1_610, 50_610);
        assert_eq!(
            measure(&span(Some(first), None, began), now),
            Connected::For(600)
        );
        let lost = at(1_310, 50_310);
        assert_eq!(
            measure(&span(Some(first), Some(lost), began), now),
            Connected::For(300)
        );
        assert_eq!(measure(&span(None, None, began), now), Connected::Never);
    }

    /// The machine slept eleven and a half hours with the call on: the wall clock moved, the
    /// awake one did not — the sleep is not call time.
    #[test]
    fn a_sleep_is_not_call_time() {
        let began = at(1_000, 50_000);
        let first = at(1_010, 50_010);
        let now = at(1_070 + 8, 50_070 + 41_235);
        assert_eq!(
            measure(&span(Some(first), None, began), now),
            Connected::For(68)
        );
    }

    /// A real twelve-hour call reads twelve hours; a wall clock set back an hour during one
    /// cannot say how long it was.
    #[test]
    fn long_calls_are_believed_and_a_clock_set_back_is_not() {
        let began = at(0, 1_000_000);
        let first = at(5, 1_000_005);
        let twelve_h = at(5 + 12 * 3600, 1_000_005 + 12 * 3600);
        assert_eq!(
            measure(&span(Some(first), None, began), twelve_h),
            Connected::For(12 * 3600)
        );
        // NTP slewing a few seconds is not disagreement.
        let slewed = Stamp {
            wall: twelve_h.wall - 20,
            ..twelve_h
        };
        assert_eq!(
            measure(&span(Some(first), None, began), slewed),
            Connected::For(12 * 3600)
        );
        let set_back = Stamp {
            wall: twelve_h.wall - 3600,
            ..twelve_h
        };
        assert_eq!(
            measure(&span(Some(first), None, began), set_back),
            Connected::Unknown
        );
    }

    /// A gap the call came back from counts; the loss is the last one's.
    #[test]
    fn a_gap_it_came_back_from_counts() {
        let clock = CallClock::connected_for(100);
        clock.lost();
        clock.heard();
        // Lost 40 s ago and never back: up to then.
        clock.shift(|s| s.lost = Some(back(Stamp::now(), 40, 40)));
        match clock.settle() {
            Some(Connected::For(secs)) => assert!((59..=61).contains(&secs), "{secs}"),
            other => panic!("{other:?}"),
        }
    }

    /// Heard again long after the last loss — alone in a group call until someone came: the
    /// silence is not call time, the talk on both sides of it is.
    #[test]
    fn a_long_silence_someone_ended_later_does_not_count() {
        // Talked 5 min, then nobody for 2 h, and someone is heard again now.
        let clock = CallClock::new();
        clock.shift(|s| {
            let first = back(Stamp::now(), 300 + 7_200, 300 + 7_200);
            s.began = first;
            s.first = Some(first);
            s.lost = Some(back(Stamp::now(), 7_200, 7_200));
        });
        clock.heard();
        match clock.connected() {
            Connected::For(secs) => assert!((300..=301).contains(&secs), "{secs}"),
            other => panic!("{other:?}"),
        }
        // A two-minute gap, inside the reconnect window, is call time.
        let clock = CallClock::new();
        clock.shift(|s| {
            let first = back(Stamp::now(), 420, 420);
            s.began = first;
            s.first = Some(first);
            s.lost = Some(back(Stamp::now(), 120, 120));
        });
        clock.heard();
        match clock.settle() {
            Some(Connected::For(secs)) => assert!((420..=421).contains(&secs), "{secs}"),
            other => panic!("{other:?}"),
        }
    }

    /// One chip per call: the second ending finds it written.
    #[test]
    fn settled_once() {
        let clock = CallClock::connected_for(30);
        let shared = clock.clone();
        assert!(matches!(clock.settle(), Some(Connected::For(_))));
        assert_eq!(shared.settle(), None);
        assert_eq!(CallClock::new().settle(), Some(Connected::Never));
    }

    /// The first loss is where it stops, not a later report of the same loss.
    #[test]
    fn the_first_loss_counts() {
        let clock = CallClock::connected_for(100);
        clock.shift(|s| s.lost = Some(back(Stamp::now(), 50, 50)));
        clock.lost();
        match clock.settle() {
            Some(Connected::For(secs)) => assert!((49..=51).contains(&secs), "{secs}"),
            other => panic!("{other:?}"),
        }
        // Lost before it was ever heard: nothing to stop.
        let never = CallClock::new();
        never.lost();
        assert!(!never.ever_heard());
        assert_eq!(never.settle(), Some(Connected::Never));
    }
}
