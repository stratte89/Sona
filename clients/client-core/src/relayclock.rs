//! The relay's clock, as this device reads it — the one timebase two devices in a call
//! actually share.
//!
//! # Why this exists
//!
//! Every call signal carries **absolute** deadlines: when the ring stops, when the signal
//! itself goes stale. The sender stamped them from its own wall clock, the receiver checked
//! them against *its* wall clock with a five-second allowance, and the relay dropped the
//! envelope against a third clock again. That is three machines assumed to agree on the
//! time to within a few seconds, and consumer machines do not: a desktop that syncs once a
//! week drifts by more than that, and a dual-boot box can be hours out.
//!
//! The failure it produced is exact and one-directional, which is why it looked like a
//! platform bug. With device **B**'s clock a handful of seconds *behind* device **A**'s:
//!
//! * A calls B — B sees an offer "created in the future", refuses it, and never rings;
//! * B calls A — A rings (a deadline that is merely a little *early* is still valid), A
//!   answers, and B refuses the answer for the same reason: its expiry is further ahead
//!   than B thinks any signal may live. No winner is ever sent, so A sits on "connecting"
//!   and B goes on ringing out.
//!
//! Reported 2026-11 as "Linux → Windows doesn't ring; Windows → Linux rings but never
//! connects". Nothing was wrong with either platform; the two clocks disagreed.
//!
//! # What it does
//!
//! Both devices talk to the same relay, and the relay already publishes its time in a form
//! clients verify: the Key Transparency **signed tree head** carries a timestamp under the
//! pinned log key. So each device measures how far its own clock is from the relay's
//! ([`RelayClock::observe`], fed by `Client::sync_relay_clock`) and the wire speaks relay
//! time:
//!
//! * a call deadline is shifted **into relay time** as the signal is sealed, and
//! * shifted **back into local time** as one is opened,
//!
//! so every comparison inside the call state machine — all of which are against the local
//! clock — is between two values on the *same* clock, whatever the two devices believe the
//! time to be. The envelope's own expiry is taken from the shifted payload, so the relay
//! also sees a deadline on its own clock and no longer drops a fresh offer because the
//! caller's clock ran slow.
//!
//! Only call deadlines are touched. Message timestamps, disappearing-message timers and
//! everything else keep the local clock they always used.
//!
//! # What it deliberately does not do
//!
//! * **Nothing, for a device whose clock is right.** An offset under
//!   [`DEADBAND_MS`] is reported as zero, so a well-kept machine puts exactly the bytes on
//!   the wire it did before this existed.
//! * **Nothing without a reading.** No fix means offset zero — the previous behaviour, with
//!   the previous (now somewhat wider) tolerance. A relay whose head cannot be fetched or
//!   verified degrades to that, never to a guess.
//! * **No trust the relay did not already have.** The relay could always delay or drop a
//!   call signal; a relay that lies about the time gains nothing over that.

use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Offsets smaller than this are treated as "this clock is right".
///
/// The reading itself is only good to about a second — the tree head's timestamp is whole
/// seconds and the round trip is not symmetric — so below this the "offset" is mostly
/// measurement noise, and acting on it would make two healthy devices disagree by a second
/// where before they agreed exactly.
pub const DEADBAND_MS: i64 = 1_500;

/// How far the wall clock may run ahead of or behind the monotonic one, since the last
/// reading, before the reading is considered suspect.
///
/// They tick together unless something stepped the wall clock (the user, or an NTP
/// correction after boot) or the machine slept (on Linux the monotonic clock stops across
/// suspend). Either way the offset measured before it may no longer hold.
const STEP_MS: i64 = 2_000;

/// A reading older than this is refreshed at the next opportunity. Clocks drift by seconds
/// per day at worst, so this is generous; the step detector above is what catches the
/// sudden changes.
const MAX_AGE: Duration = Duration::from_secs(6 * 3600);

/// A round trip longer than this says too little about *when* the relay stamped its head
/// to replace a better reading.
const MAX_RTT: Duration = Duration::from_secs(8);

/// Least time between two attempts to read the relay's clock, so a relay that cannot be
/// read is not asked again on every inbound frame.
const RETRY_AFTER: Duration = Duration::from_secs(20);

/// This device's two clocks, sampled together.
#[derive(Debug, Clone, Copy)]
pub struct Reading {
    wall: SystemTime,
    mono: Instant,
}

impl Reading {
    pub fn now() -> Self {
        Reading {
            wall: SystemTime::now(),
            mono: Instant::now(),
        }
    }

    fn wall_ms(&self) -> i64 {
        match self.wall.duration_since(UNIX_EPOCH) {
            Ok(since) => since.as_millis() as i64,
            // A wall clock set before 1970. Still a number, still comparable.
            Err(before) => -(before.duration().as_millis() as i64),
        }
    }
}

/// One measurement of the relay's clock against ours.
#[derive(Debug, Clone, Copy)]
struct Fix {
    /// The relay's unix time at the measurement, in milliseconds.
    relay_ms: i64,
    /// Our wall clock at the same moment.
    wall_ms: i64,
    /// Our monotonic clock at the same moment.
    mono: Instant,
    /// Half the round trip: how uncertain the measurement is.
    uncertainty_ms: i64,
}

impl Fix {
    /// How far the wall clock has moved against the monotonic one since this fix.
    /// Positive: the wall clock jumped ahead (or the machine slept).
    fn drift_ms(&self, now: Reading) -> i64 {
        let wall_elapsed = now.wall_ms() - self.wall_ms;
        let mono_elapsed = now.mono.saturating_duration_since(self.mono).as_millis() as i64;
        wall_elapsed - mono_elapsed
    }

    /// `relay - local`, in milliseconds, as of `now`.
    fn offset_ms(&self, now: Reading) -> i64 {
        let measured = self.relay_ms - self.wall_ms;
        let drift = self.drift_ms(now);
        if drift < -STEP_MS {
            // The wall clock was set *back* since the reading. A sleeping machine cannot
            // do that, so it was a real step — and the monotonic clock, which a step does
            // not touch, still says how much relay time has passed.
            measured - drift
        } else {
            // In step, or the wall clock ran ahead. The second case is ambiguous: a
            // forward step and a suspend look identical from here. Keep the measured
            // offset — right for a suspend, which is by far the commoner of the two — and
            // let `needs_sync` ask for a fresh reading before anything depends on it.
            measured
        }
    }
}

/// What the clock currently knows, for a diagnostic line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClockStatus {
    /// `relay - local` in milliseconds, before the deadband.
    pub offset_ms: i64,
    /// Half the round trip of the reading the offset came from.
    pub uncertainty_ms: i64,
}

/// The relay's clock relative to this device's. See the module docs.
#[derive(Debug)]
pub struct RelayClock {
    fix: Mutex<Option<Fix>>,
    last_attempt: Mutex<Option<Instant>>,
    /// Which relay the fix was read from, so a fix never outlives a change of relay.
    relay: Mutex<String>,
}

impl Default for RelayClock {
    fn default() -> Self {
        Self::new()
    }
}

impl RelayClock {
    pub const fn new() -> Self {
        RelayClock {
            fix: Mutex::new(None),
            last_attempt: Mutex::new(None),
            relay: Mutex::new(String::new()),
        }
    }

    fn fix(&self) -> Option<Fix> {
        *self
            .fix
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Name the relay this process is talking to. A fix read from a different relay is
    /// dropped: two relays need not agree on the time, and applying one's offset to the
    /// other's deadlines would reintroduce exactly the skew this removes.
    pub fn bind(&self, relay: &str) {
        let mut bound = self
            .relay
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if *bound != relay {
            *bound = relay.to_string();
            *self
                .fix
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
            *self
                .last_attempt
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
        }
    }

    /// Record one reading: the relay said its time was `relay_secs`, in answer to a
    /// request sent at `sent` and answered by `received`.
    ///
    /// The relay stamped its answer somewhere inside that round trip, so the best estimate
    /// of *when* is the midpoint, and half the trip is the error bar. The timestamp is
    /// whole seconds, truncated; half a second is added back so the estimate is centred
    /// rather than biased early.
    pub fn observe(&self, relay_secs: u64, sent: Reading, received: Reading) {
        let rtt = received.mono.saturating_duration_since(sent.mono);
        let half = rtt / 2;
        let fix = Fix {
            relay_ms: (relay_secs as i64).saturating_mul(1000).saturating_add(500),
            // The wall clock at the midpoint, reached by the *monotonic* half-trip so a
            // wall-clock step during the request cannot skew the reading.
            wall_ms: sent.wall_ms() + half.as_millis() as i64,
            mono: sent.mono + half,
            uncertainty_ms: half.as_millis() as i64,
        };
        let mut held = self
            .fix
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // A slow round trip is a poor reading; keep a good one over it. With nothing in
        // hand, a poor reading still beats assuming the clocks agree.
        if rtt > MAX_RTT && held.is_some() {
            return;
        }
        *held = Some(fix);
    }

    /// `relay - local`, in whole seconds: what to **add** to a local time to say it in
    /// relay time. Zero with no reading, and zero inside the deadband.
    pub fn offset_secs(&self) -> i64 {
        self.offset_secs_at(Reading::now())
    }

    /// [`offset_secs`](Self::offset_secs) as of a given reading of this device's clocks.
    fn offset_secs_at(&self, now: Reading) -> i64 {
        let Some(fix) = self.fix() else {
            return 0;
        };
        let offset_ms = fix.offset_ms(now);
        if offset_ms.abs() < DEADBAND_MS {
            0
        } else {
            // Round to nearest, away from zero on a tie.
            (offset_ms + offset_ms.signum() * 500) / 1000
        }
    }

    /// Should the relay's clock be read again before a deadline is trusted to it?
    ///
    /// Yes with no reading, with one that has aged out, and — the case that matters — when
    /// the wall clock has moved against the monotonic one since the reading was taken.
    pub fn needs_sync(&self) -> bool {
        self.needs_sync_at(Reading::now())
    }

    fn needs_sync_at(&self, now: Reading) -> bool {
        let Some(fix) = self.fix() else {
            return true;
        };
        fix.drift_ms(now).abs() > STEP_MS
            || now.mono.saturating_duration_since(fix.mono) > MAX_AGE
            || now.wall_ms() - fix.wall_ms > MAX_AGE.as_millis() as i64
    }

    /// Claim the right to make one attempt at reading the relay's clock. False when one
    /// was made too recently — the caller should carry on with what it has.
    pub fn begin_attempt(&self) -> bool {
        let mut last = self
            .last_attempt
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let now = Instant::now();
        if last.is_some_and(|at| now.saturating_duration_since(at) < RETRY_AFTER) {
            return false;
        }
        *last = Some(now);
        true
    }

    /// The current reading, if there is one.
    pub fn status(&self) -> Option<ClockStatus> {
        self.fix().map(|fix| ClockStatus {
            offset_ms: fix.offset_ms(Reading::now()),
            uncertainty_ms: fix.uncertainty_ms,
        })
    }
}

/// One relay per process, so one clock. The two places a call deadline crosses the wire —
/// sealing a payload and decoding a frame — are free functions with no `Client` in reach,
/// and they are the right places precisely because nothing can go around them.
static CLOCK: RelayClock = RelayClock::new();

std::thread_local! {
    /// A fixed offset for the current thread, set only by [`with_offset`].
    static FORCED: std::cell::Cell<Option<i64>> = const { std::cell::Cell::new(None) };
}

/// The process-wide relay clock.
pub fn global() -> &'static RelayClock {
    &CLOCK
}

/// `relay - local` in seconds for whatever this thread is doing right now.
pub fn offset_secs() -> i64 {
    FORCED
        .with(|forced| forced.get())
        .unwrap_or_else(|| CLOCK.offset_secs())
}

/// This device's wall clock, in unix seconds.
///
/// The real system clock — except on a thread inside [`with_offset`], where it is the
/// clock of the device being played: the real time less that device's offset. Every
/// deadline check in this crate reads the time through here, which is what lets a test
/// put a slow or fast machine on one end of a call and have *all* of its judgements,
/// not just the conversion, made on its own clock.
pub fn device_now() -> u64 {
    let real = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|since| since.as_secs())
        .unwrap_or(0);
    match FORCED.with(|forced| forced.get()) {
        Some(offset) => shift(real, -offset),
        None => real,
    }
}

/// Shift a local unix time into relay time.
pub fn to_relay(local_secs: u64) -> u64 {
    shift(local_secs, offset_secs())
}

/// Shift a relay unix time into local time.
pub fn to_local(relay_secs: u64) -> u64 {
    shift(relay_secs, -offset_secs())
}

/// `time + delta`, clamped to the representable range rather than wrapping.
pub fn shift(time: u64, delta: i64) -> u64 {
    if delta >= 0 {
        time.saturating_add(delta as u64)
    } else {
        time.saturating_sub(delta.unsigned_abs())
    }
}

/// Run `body` as a device whose clock is `offset` seconds behind the relay's (negative:
/// ahead), on this thread only: inside it [`device_now`] reads that device's slow (or
/// fast) clock and [`offset_secs`] is the reading it would have taken of the relay's.
///
/// Test support, and public so the shell's tests can use it too: two skewed devices can
/// then be played out in one process — which shares one real clock and one global — by
/// sealing under one offset and decoding under another. It never touches the global, so
/// tests running on other threads are unaffected.
#[doc(hidden)]
pub fn with_offset<R>(offset: i64, body: impl FnOnce() -> R) -> R {
    struct Restore(Option<i64>);
    impl Drop for Restore {
        fn drop(&mut self) {
            FORCED.with(|forced| forced.set(self.0));
        }
    }
    let _restore = Restore(FORCED.with(|forced| forced.replace(Some(offset))));
    body()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fixed point in time on this device's two clocks. The wall clock is pinned to a
    /// known sub-second position, so every expectation below is exact rather than
    /// "within a second" — a reading that happens to land on a second boundary must not
    /// be the difference between a pass and a fail.
    fn origin() -> Reading {
        Reading {
            wall: UNIX_EPOCH + Duration::from_millis(1_800_000_000_250),
            mono: Instant::now(),
        }
    }

    fn later(from: Reading, wall_ms: i64, mono_ms: u64) -> Reading {
        Reading {
            wall: if wall_ms >= 0 {
                from.wall + Duration::from_millis(wall_ms as u64)
            } else {
                from.wall - Duration::from_millis(wall_ms.unsigned_abs())
            },
            mono: from.mono + Duration::from_millis(mono_ms),
        }
    }

    /// A device whose clock runs `skew` seconds behind the relay reads the relay's clock
    /// over a `rtt_ms` round trip that starts at [`origin`]. Returns the reading taken as
    /// the answer arrived.
    fn fixed(clock: &RelayClock, skew: i64, rtt_ms: u64) -> Reading {
        let sent = origin();
        let received = later(sent, rtt_ms as i64, rtt_ms);
        // The relay stamped its answer at the midpoint of the trip, in whole seconds.
        let relay_ms = sent.wall_ms() + (rtt_ms / 2) as i64 + skew * 1000;
        clock.observe(relay_ms.div_euclid(1000) as u64, sent, received);
        received
    }

    #[test]
    fn with_no_reading_the_local_clock_is_used_as_it_is() {
        let clock = RelayClock::new();
        assert_eq!(clock.offset_secs(), 0);
        assert!(clock.needs_sync());
        assert_eq!(clock.status(), None);
    }

    /// The property that keeps every correctly-set machine byte-for-byte unchanged.
    #[test]
    fn a_clock_that_agrees_with_the_relay_is_left_alone() {
        for skew in [-1, 0, 1] {
            let clock = RelayClock::new();
            let now = fixed(&clock, skew, 80);
            assert_eq!(
                clock.offset_secs_at(now),
                0,
                "a {skew}s difference is inside the measurement's own error"
            );
            assert!(!clock.needs_sync_at(now));
        }
    }

    #[test]
    fn a_slow_or_fast_clock_is_measured() {
        for skew in [-7200, -90, -20, -3, 3, 20, 90, 7200] {
            let clock = RelayClock::new();
            let now = fixed(&clock, skew, 120);
            assert_eq!(clock.offset_secs_at(now), skew);
            // …and it still reads the same a while later, with both clocks in step.
            assert_eq!(clock.offset_secs_at(later(now, 600_000, 600_000)), skew);
            assert!(!clock.needs_sync_at(later(now, 600_000, 600_000)));
        }
    }

    /// The reading is centred on the round trip: a slow link widens the error bar, it
    /// does not bias the answer.
    #[test]
    fn a_slow_round_trip_does_not_bias_the_reading() {
        let clock = RelayClock::new();
        let now = fixed(&clock, 30, 3_000);
        assert_eq!(clock.offset_secs_at(now), 30);
        assert_eq!(clock.status().unwrap().uncertainty_ms, 1_500);
    }

    #[test]
    fn a_hopeless_round_trip_never_replaces_a_good_reading() {
        let clock = RelayClock::new();
        fixed(&clock, 30, 100);
        let now = fixed(&clock, 300, 20_000); // twenty seconds to answer: says nothing
        assert_eq!(clock.offset_secs_at(now), 30);

        // …but with nothing better in hand it is still more than a guess.
        let empty = RelayClock::new();
        let now = fixed(&empty, 300, 20_000);
        assert_eq!(empty.offset_secs_at(now), 300);
    }

    /// The after-boot case: the wall clock is corrected *backwards* while the app is
    /// running. The monotonic clock did not move, so relay time is still known exactly.
    #[test]
    fn a_wall_clock_set_back_is_followed_without_a_new_reading() {
        let clock = RelayClock::new();
        let read_at = fixed(&clock, 40, 100); // we were 40 s behind the relay
                                              // Ten real seconds later the wall clock has been set a further minute back.
        let now = later(read_at, 10_000 - 60_000, 10_000);
        assert_eq!(
            clock.offset_secs_at(now),
            100,
            "now 100 s behind: the old 40 plus the 60 it was just set back"
        );
        assert!(clock.needs_sync_at(now), "and a fresh reading is asked for");
    }

    /// A wall clock that ran ahead is ambiguous — a forward step and a suspend look the
    /// same — so the reading is kept, and flagged for a refresh before it is relied on.
    #[test]
    fn a_wall_clock_that_ran_ahead_asks_for_a_fresh_reading() {
        let clock = RelayClock::new();
        let read_at = fixed(&clock, 25, 100);
        // An hour passed by the wall clock and a second by the monotonic one: the machine
        // slept (or was stepped forward).
        let now = later(read_at, 3_600_000, 1_000);
        assert!(clock.needs_sync_at(now));
        assert_eq!(
            clock.offset_secs_at(now),
            25,
            "kept: this is what a suspend looks like"
        );
    }

    #[test]
    fn an_old_reading_is_refreshed() {
        let clock = RelayClock::new();
        let read_at = fixed(&clock, 0, 100);
        let within = MAX_AGE.as_millis() as i64 - 60_000;
        assert!(!clock.needs_sync_at(later(read_at, within, within as u64)));
        let past = MAX_AGE.as_millis() as i64 + 60_000;
        assert!(clock.needs_sync_at(later(read_at, past, past as u64)));
    }

    #[test]
    fn a_fix_does_not_outlive_a_change_of_relay() {
        let clock = RelayClock::new();
        clock.bind("https://relay.one");
        let now = fixed(&clock, 45, 50);
        assert_eq!(clock.offset_secs_at(now), 45);

        clock.bind("https://relay.one"); // the same relay: nothing to forget
        assert_eq!(clock.offset_secs_at(now), 45);

        clock.bind("https://relay.two");
        assert_eq!(clock.offset_secs_at(now), 0);
        assert!(clock.needs_sync_at(now));
    }

    #[test]
    fn attempts_are_rationed() {
        let clock = RelayClock::new();
        assert!(clock.begin_attempt());
        assert!(!clock.begin_attempt(), "not again straight away");
        // A new relay is a new question.
        clock.bind("https://elsewhere");
        assert!(clock.begin_attempt());
    }

    #[test]
    fn shifting_clamps_instead_of_wrapping() {
        assert_eq!(shift(100, 20), 120);
        assert_eq!(shift(100, -20), 80);
        assert_eq!(shift(5, -20), 0);
        assert_eq!(shift(u64::MAX - 1, 20), u64::MAX);
    }

    /// The forced offset is what lets one process play two devices; it must be scoped to
    /// the closure and to the thread.
    #[test]
    fn a_forced_offset_is_scoped_to_its_closure_and_thread() {
        let before = offset_secs();
        with_offset(30, || {
            assert_eq!(offset_secs(), 30);
            assert_eq!(to_relay(1_000), 1_030);
            assert_eq!(to_local(1_030), 1_000);
            // The played device's own clock is the slow one, and converting its "now"
            // lands back on the relay's. (Two reads of a real clock: allow the second
            // boundary that may fall between them.)
            let real = with_offset(0, device_now);
            let slow = device_now();
            assert!((real as i64 - slow as i64 - 30).abs() <= 1);
            assert!((to_relay(slow) as i64 - real as i64).abs() <= 1);
            with_offset(-5, || assert_eq!(offset_secs(), -5));
            assert_eq!(offset_secs(), 30, "restored on the way out");
            // Another thread is not inside this closure.
            std::thread::spawn(|| with_offset(7, || assert_eq!(offset_secs(), 7)))
                .join()
                .unwrap();
            assert_eq!(offset_secs(), 30);
        });
        assert_eq!(offset_secs(), before);
    }
}
