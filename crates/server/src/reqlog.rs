//! Request timing log, for debugging a live relay. Off unless `REQ_LOG` is `1`, `true` or `on`.
//!
//! One line per HTTP request: when it started (UTC, to the millisecond), the method, the
//! **route template** (`/v1/call/{id}`, never the path — the path carries mailbox hashes,
//! blob ids and call-room capabilities), the status, and where the time went:
//!
//! * `total`     — from the request reaching the router to the response leaving it;
//! * `body`      — of that, reading and parsing the request body (only for handlers that
//!   mark when they were entered — a slow upload is not a slow relay);
//! * `lock_wait` — waiting for the global state lock;
//! * `lock_held` — holding it (includes any database write done under it);
//! * `db`        — holding the database connection;
//! * `commit`    — waiting, after the lock is released, for the message queue's writer to
//!   commit what the request queued (a message's send, an attachment upload, an account
//!   deletion).
//!
//! It records **no** client address, account, mailbox hash, token, payload size or
//! content: what it adds to the relay's knowledge is "a request of this kind was served
//! at this time" — which the relay sees anyway, but by default does not write down. That
//! is why it is opt-in, like `CALL_LOG` and `WAKE_LOG`: switch it on for a debugging
//! window, not for good.
//!
//! While it is on, a watchdog also reports when the async runtime itself stalls (a timer
//! that fires more than [`STALL_REPORT`] late): a request that waited for a free worker
//! thread before it reached the router shows up there, not in its own line.
//!
//! Off, the cost is one `OnceLock` read per request and per lock taken.

use std::cell::Cell;
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::{
    extract::{MatchedPath, Request},
    middleware::Next,
    response::Response,
};

/// What a value of `REQ_LOG` says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Switch {
    On,
    Off,
    /// Set, but to nothing this understands: off (fail closed), and said once at startup.
    NotUnderstood,
}

/// `1`, `true`, `on` (any case, blanks aside) switch it on; unset, empty, `0`, `false`,
/// `off` leave it off; anything else is off too — a record of every request on this relay is
/// never started by a value that only looks like a setting.
pub fn parse(value: Option<&str>) -> Switch {
    match value.map(|v| v.trim().to_ascii_lowercase()).as_deref() {
        Some("1" | "true" | "on") => Switch::On,
        None | Some("" | "0" | "false" | "off") => Switch::Off,
        Some(_) => Switch::NotUnderstood,
    }
}

fn setting() -> Switch {
    static SET: OnceLock<Switch> = OnceLock::new();
    *SET.get_or_init(|| parse(std::env::var("REQ_LOG").ok().as_deref()))
}

/// Is request timing switched on? (`REQ_LOG=1`, `true` or `on`)
pub fn enabled() -> bool {
    setting() == Switch::On
}

/// The startup line for a `REQ_LOG` value that was not understood (and left the log off).
pub fn startup_warning() -> Option<String> {
    (setting() == Switch::NotUnderstood).then(|| {
        "[req] REQ_LOG not understood (1 | true | on to switch it on) — request timing stays off"
            .to_string()
    })
}

/// What one request spent, accumulated while it runs.
#[derive(Clone, Copy, Default)]
struct Spent {
    body: Option<Duration>,
    lock_wait: Duration,
    lock_held: Duration,
    db: Duration,
    commit: Duration,
}

tokio::task_local! {
    static SPENT: Cell<Spent>;
}

/// Which shared resource a timed lock guards.
#[derive(Clone, Copy)]
pub enum Kind {
    /// The global state lock (`AppState::inner`).
    State,
    /// The database connection.
    Db,
    /// The call-room table (`AppState::calls`); counted with the state lock.
    Calls,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Kind::State => "state lock",
            Kind::Db => "database",
            Kind::Calls => "call-room lock",
        }
    }
}

fn add(f: impl FnOnce(&mut Spent)) {
    // Outside a request (socket loops, the reaper) there is nothing to add to.
    let _ = SPENT.try_with(|c| {
        let mut s = c.get();
        f(&mut s);
        c.set(s);
    });
}

/// A mutex guard that, while the log is on, charges how long it was held to the request
/// it was taken in.
pub struct Timed<'a, T> {
    /// Taken in `drop`, so the lock is released before anything is recorded or printed.
    guard: Option<MutexGuard<'a, T>>,
    since: Option<(Instant, Kind)>,
}

impl<T> std::ops::Deref for Timed<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        self.guard.as_deref().expect("held until dropped")
    }
}

impl<T> std::ops::DerefMut for Timed<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        self.guard.as_deref_mut().expect("held until dropped")
    }
}

impl<T> Drop for Timed<'_, T> {
    fn drop(&mut self) {
        // The lock goes first: what follows (a line printed to a stdout that may be backed
        // up) must not add to the stall it reports.
        drop(self.guard.take());
        if let Some((t0, kind)) = self.since {
            let held = t0.elapsed();
            let in_request = SPENT
                .try_with(|c| {
                    let mut s = c.get();
                    match kind {
                        Kind::State | Kind::Calls => s.lock_held += held,
                        Kind::Db => s.db += held,
                    }
                    c.set(s);
                })
                .is_ok();
            // A long hold by something that is not a request (the reaper, a socket loop)
            // stalls every request queued behind it, and would otherwise be invisible:
            // those requests only show the wait.
            if !in_request && held > STALL_REPORT {
                println!(
                    "[req] {} {} held {} outside a request",
                    clock(SystemTime::now()),
                    kind.name(),
                    ms(held)
                );
            }
        }
    }
}

/// Lock `m`, timing the wait and the hold when the log is on. Panics on a poisoned lock,
/// like the `lock().unwrap()` it replaces.
pub fn lock<T>(m: &Mutex<T>, kind: Kind) -> Timed<'_, T> {
    if !enabled() {
        return Timed {
            guard: Some(m.lock().unwrap()),
            since: None,
        };
    }
    let t0 = Instant::now();
    let guard = m.lock().unwrap();
    let got = Instant::now();
    let waited = got - t0;
    if let Kind::State | Kind::Calls = kind {
        add(|s| s.lock_wait += waited);
    }
    Timed {
        guard: Some(guard),
        since: Some((got, kind)),
    }
}

/// Time a request spent waiting for the queue writer's commit (outside the lock).
pub fn commit_waited(waited: Duration) {
    if enabled() {
        add(|s| s.commit += waited);
    }
}

/// Called first thing in a handler whose extractors read the body: the time from the
/// request reaching the router until here is the client's upload, not the relay.
pub fn entered() {
    if !enabled() {
        return;
    }
    if let Ok(body) = STARTED.try_with(Instant::elapsed) {
        add(|s| s.body = Some(body));
    }
}

tokio::task_local! {
    static STARTED: Instant;
}

/// The middleware: outermost router layer, so the access gate's time counts too.
pub async fn layer(req: Request, next: Next) -> Response {
    if !enabled() {
        return next.run(req).await;
    }
    let wall = SystemTime::now();
    let t0 = Instant::now();
    let method = req.method().clone();
    // The template, never the path. A request that matched no route has no template;
    // its path is attacker-chosen text and is not written.
    let route = req
        .extensions()
        .get::<MatchedPath>()
        .map(|p| p.as_str().to_owned())
        .unwrap_or_else(|| "(no route)".to_owned());
    let (resp, spent) = SPENT
        .scope(
            Cell::new(Spent::default()),
            STARTED.scope(t0, async move {
                let resp = next.run(req).await;
                (resp, SPENT.with(Cell::get))
            }),
        )
        .await;
    let total = t0.elapsed();
    let body = spent
        .body
        .map(|b| format!(" body={}", ms(b)))
        .unwrap_or_default();
    println!(
        "[req] {} {method} {route} {} total={}{body} lock_wait={} lock_held={} db={} commit={}",
        clock(wall),
        resp.status().as_u16(),
        ms(total),
        ms(spent.lock_wait),
        ms(spent.lock_held),
        ms(spent.db),
        ms(spent.commit),
    );
    resp
}

/// How late a 100 ms runtime tick may fire before the watchdog says so.
pub const STALL_REPORT: Duration = Duration::from_millis(250);

/// Start the runtime-stall watchdog (only when the log is on).
pub fn spawn_watchdog() {
    if !enabled() {
        return;
    }
    tokio::spawn(async {
        let period = Duration::from_millis(100);
        let mut last = Instant::now();
        loop {
            tokio::time::sleep(period).await;
            let now = Instant::now();
            let late = now.saturating_duration_since(last + period);
            if late > STALL_REPORT {
                println!(
                    "[req] {} runtime stalled: a 100 ms timer fired {} late",
                    clock(SystemTime::now()),
                    ms(late)
                );
            }
            last = now;
        }
    });
}

fn ms(d: Duration) -> String {
    format!("{:.1}ms", d.as_secs_f64() * 1000.0)
}

/// `HH:MM:SS.mmm` UTC — enough to line the log up with a client's, and no date (journald
/// stamps its own).
fn clock(t: SystemTime) -> String {
    let d = t.duration_since(UNIX_EPOCH).unwrap_or_default();
    let s = d.as_secs() % 86_400;
    format!(
        "{:02}:{:02}:{:02}.{:03}",
        s / 3600,
        s / 60 % 60,
        s % 60,
        d.subsec_millis()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clock_is_utc_time_of_day() {
        let t = UNIX_EPOCH + Duration::from_millis(86_400_000 * 3 + 3_723_045);
        assert_eq!(clock(t), "01:02:03.045");
    }

    #[test]
    fn only_clear_values_switch_the_log_on() {
        for v in ["1", "true", "TRUE", "On", " on "] {
            assert_eq!(parse(Some(v)), Switch::On, "{v:?}");
        }
        for v in [
            None,
            Some(""),
            Some("0"),
            Some("false"),
            Some("OFF"),
            Some(" off "),
        ] {
            assert_eq!(parse(v), Switch::Off, "{v:?}");
        }
        for v in ["yes", "no", "2", "enabled", "disabled", "01", "o n"] {
            assert_eq!(parse(Some(v)), Switch::NotUnderstood, "{v:?}");
        }
    }

    #[test]
    fn the_lock_is_free_when_the_guard_is_dropped() {
        let m = Mutex::new(0u32);
        drop(Timed {
            guard: Some(m.lock().unwrap()),
            since: Some((Instant::now(), Kind::State)),
        });
        assert!(m.try_lock().is_ok());
    }

    #[test]
    fn timed_lock_outside_a_request_is_a_plain_lock() {
        let m = Mutex::new(1u32);
        {
            let mut g = lock(&m, Kind::State);
            *g += 1;
        }
        assert_eq!(*m.lock().unwrap(), 2);
    }
}
