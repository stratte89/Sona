//! The device state a unit test cannot scope to itself.
//!
//! Two pieces of state belong to the device rather than to a session, so every test in the
//! process shares them:
//!
//! * the engine's one ring slot (`Engine::ring`, read by `ring_active`), which a ring
//!   presentation sets and a terminal for the same id clears;
//! * the test keyguard (`notifier::keyguard`), which the answer gate reads.
//!
//! Two tests that touch either at once read each other's writes. That is how a locked ring
//! posted by one test was replaced by another test's incoming group ring, and the terminal
//! that should have cleared it was refused as a stale handle: the test failed or passed
//! depending on which other tests the scheduler happened to run beside it.
//!
//! So a test that touches that state holds the device for its whole body, in one of two
//! ways:
//!
//! * [`share`]: it presents and ends rings under its **own** handles and nothing else. Such
//!   tests overwrite the slot but never read it, so they cannot disturb each other, only a
//!   test that reads it — and they run side by side.
//! * [`take`] / [`take_blocking`]: anything else — reading the slot, the locked ring's id
//!   (one id for every test), the keyguard. Such a test runs alone.
//!
//! The calls that touch the state check what the test's own thread holds, so a new test
//! that forgets fails every time, with the reason, rather than once in a while somewhere
//! else.

use std::cell::Cell;
use std::sync::OnceLock;
use tokio::sync::{RwLock, RwLockReadGuard, RwLockWriteGuard};

#[derive(Clone, Copy, PartialEq)]
enum Hold {
    Nothing,
    Shared,
    Alone,
}

thread_local! {
    static HELD: Cell<Hold> = const { Cell::new(Hold::Nothing) };
}

fn device() -> &'static RwLock<()> {
    static DEVICE: OnceLock<RwLock<()>> = OnceLock::new();
    DEVICE.get_or_init(RwLock::default)
}

/// This thread's hold on the device state, until it is dropped. A tokio lock because it
/// does not poison: one failing test must not fail every test that waits behind it.
pub(crate) struct Held {
    _shared: Option<RwLockReadGuard<'static, ()>>,
    _alone: Option<RwLockWriteGuard<'static, ()>>,
}

impl Drop for Held {
    fn drop(&mut self) {
        HELD.with(|held| held.set(Hold::Nothing));
    }
}

fn held(hold: Hold, held: Held) -> Held {
    HELD.with(|h| h.set(hold));
    held
}

/// For a `#[tokio::test]` that rings only under its own handles: its body, and every task
/// it spawns, run on the test's thread.
pub(crate) async fn share() -> Held {
    let guard = device().read().await;
    held(
        Hold::Shared,
        Held {
            _shared: Some(guard),
            _alone: None,
        },
    )
}

/// For a `#[tokio::test]` that reads the device state or uses an id every test shares.
pub(crate) async fn take() -> Held {
    let guard = device().write().await;
    held(
        Hold::Alone,
        Held {
            _shared: None,
            _alone: Some(guard),
        },
    )
}

/// [`take`] for a plain `#[test]`.
pub(crate) fn take_blocking() -> Held {
    let guard = device().blocking_write();
    held(
        Hold::Alone,
        Held {
            _shared: None,
            _alone: Some(guard),
        },
    )
}

/// Panics unless this thread holds the device, shared or alone: it is ringing under a
/// handle of its own.
pub(crate) fn check_own(what: &str) {
    assert!(
        HELD.with(Cell::get) != Hold::Nothing,
        "{what} touches device state every test shares: hold `test_device::share()` (own \
         ring handles only) or `test_device::take()` for the whole test"
    );
}

/// Panics unless this thread holds the device alone.
pub(crate) fn check(what: &str) {
    assert!(
        HELD.with(Cell::get) == Hold::Alone,
        "{what} touches device state every test shares: hold `test_device::take()` for the \
         whole test"
    );
}
