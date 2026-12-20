//! The arithmetic of releasing video at a rate.

use std::time::{Duration, Instant};

/// Releases cells at a rate: a leaky bucket that an idle link does not bank much
/// credit in.
///
/// The arithmetic of the send task's pacing, kept here so the link model in the tests
/// runs the same schedule the wire does.
#[derive(Debug, Clone, Copy)]
pub struct Pacer {
    /// When everything booked so far will have left, at the pace it was booked at.
    busy_until: Instant,
}

/// Bytes that may leave at once after the pacer has been idle: a few packets, so small
/// frames are not held for their own spacing.
const BURST: f64 = 3_000.0;

impl Pacer {
    pub fn new(now: Instant) -> Pacer {
        Pacer { busy_until: now }
    }

    /// When may `len` bytes leave, at `pace` bits per second? Books them.
    pub fn book(&mut self, len: usize, pace: u32, now: Instant) -> Instant {
        if pace == 0 {
            self.busy_until = now;
            return now;
        }
        let per_byte = 8.0 / pace as f64;
        let credit = Duration::from_secs_f64(BURST * per_byte);
        let cost = Duration::from_secs_f64(len as f64 * per_byte);
        // May leave once the bucket, with this in it, is within its burst credit.
        let release = (self.busy_until + cost)
            .checked_sub(credit)
            .map_or(now, |at| at.max(now));
        // ... and the bucket then holds this too: everything booked so far leaves at the
        // pace from whichever is later, the last of it or now. (Not from `release`: for a
        // cell larger than the burst that is already most of this cell's own time, and
        // counting it again let such cells leave at about half the pace.)
        self.busy_until = self.busy_until.max(now) + cost;
        release
    }
}
