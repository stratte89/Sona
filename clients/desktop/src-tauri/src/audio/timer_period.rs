//! Windows quantises waitable timeouts to the system timer resolution — 15.6 ms by
//! default, so the engine's 20 ms tick actually fires every ~31 ms. At that cadence the
//! mic produces frames half again as fast as they are consumed (constant overruns) and
//! the far end is fed two thirds of a stream: exactly the "chunky" audio Windows callers
//! were reported with. Media apps raise the resolution for their process; we hold 1 ms
//! for the duration of every call and drop back afterwards.

use std::sync::atomic::{AtomicUsize, Ordering};

#[link(name = "winmm")]
extern "system" {
    fn timeBeginPeriod(uPeriod: u32) -> u32;
    fn timeEndPeriod(uPeriod: u32) -> u32;
}

/// Concurrent calls (1:1 plus a group leg) share one period; the last one out ends it.
static HOLDERS: AtomicUsize = AtomicUsize::new(0);

pub(super) fn begin() {
    if HOLDERS.fetch_add(1, Ordering::SeqCst) == 0 {
        unsafe { timeBeginPeriod(1) };
    }
}

pub(super) fn end() {
    // `fetch_update` and not a bare decrement: a stray extra drop must not underflow
    // into a flood of unbalanced timeEndPeriod calls.
    let _ = HOLDERS.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| {
        n.checked_sub(1).map(|next| {
            if next == 0 {
                unsafe { timeEndPeriod(1) };
            }
            next
        })
    });
}
