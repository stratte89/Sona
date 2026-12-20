//! Failures the fallback tests put into real captures: refusals at open, a capture that
//! opens and runs but hears nothing, a stream that dies late, one that will not stop, and
//! a re-creation that fails. Test builds only.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use super::Mode;

pub(in super::super) static REFUSE_EXCLUDE: AtomicBool = AtomicBool::new(false);
/// The next stream to deliver this many packets fails there, as a `GetBuffer` error would
/// (0: none). Once.
pub(in super::super) static FAIL_STREAM_AFTER: AtomicU64 = AtomicU64::new(0);
/// A capture told to stop takes five seconds to, as one stuck in the audio service would.
pub(in super::super) static SLOW_STOP: AtomicBool = AtomicBool::new(false);
/// The next re-creation of a stream fails. Once.
pub(in super::super) static REFUSE_REFRESH: AtomicBool = AtomicBool::new(false);
/// Taking the process snapshot fails.
pub(in super::super) static FAIL_SNAPSHOT: AtomicBool = AtomicBool::new(false);
pub(in super::super) static REFUSE_INCLUDE: AtomicBool = AtomicBool::new(false);
/// One process whose include-mode capture is refused (0: none).
pub(in super::super) static REFUSE_PID: AtomicU32 = AtomicU32::new(0);
pub(in super::super) static DEAF_EXCLUDE: AtomicBool = AtomicBool::new(false);
pub(in super::super) static DEAF_INCLUDE: AtomicBool = AtomicBool::new(false);

pub(super) fn refused(pid: u32, mode: Mode) -> Option<String> {
    let refuse = match mode {
        Mode::Exclude => REFUSE_EXCLUDE.load(Ordering::Relaxed),
        Mode::Include => {
            REFUSE_INCLUDE.load(Ordering::Relaxed) || REFUSE_PID.load(Ordering::Relaxed) == pid
        }
    };
    refuse.then(|| format!("injected failure ({mode:?} of {pid})"))
}

pub(super) fn deaf(mode: Mode) -> bool {
    match mode {
        Mode::Exclude => DEAF_EXCLUDE.load(Ordering::Relaxed),
        Mode::Include => DEAF_INCLUDE.load(Ordering::Relaxed),
    }
}

/// Every injected failure off.
pub(in super::super) fn clear() {
    for flag in [
        &REFUSE_EXCLUDE,
        &REFUSE_INCLUDE,
        &DEAF_EXCLUDE,
        &DEAF_INCLUDE,
        &SLOW_STOP,
        &REFUSE_REFRESH,
        &FAIL_SNAPSHOT,
    ] {
        flag.store(false, Ordering::Relaxed);
    }
    REFUSE_PID.store(0, Ordering::Relaxed);
    FAIL_STREAM_AFTER.store(0, Ordering::Relaxed);
}

/// Should this stream, `packets` in, fail now? Consumes the injection.
pub(super) fn stream_fails(packets: u64) -> bool {
    let at = FAIL_STREAM_AFTER.load(Ordering::Relaxed);
    at != 0
        && packets >= at
        && FAIL_STREAM_AFTER
            .compare_exchange(at, 0, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
}
