//! Which audio a screen share carries: the whole machine, or chosen applications.
//!
//! "Share system audio" has always meant capturing the sound card's own output, and the
//! call's playout is part of that output — the far end's voice goes out of the
//! speakers, into the capture, and back to them. Everything in [`crate::aec`] exists to
//! subtract it again afterwards, which is an estimation problem.
//!
//! Capturing *applications* instead has no such problem to solve. Their audio is taken
//! before it reaches the mix, this process is never one of them, and the far end's
//! voice is simply not in what is captured. That is used in two ways:
//!
//! * **Chosen applications** — system audio off, and a tick-list of whatever is playing.
//!   Ticking one starts sending it at once; it can be changed mid-share.
//! * **Everything except us** — the system-audio path itself, wherever the platform can
//!   build it: Linux from one capture per application stream on the call's sink,
//!   Windows 10 2004+ from one capture per application, Windows 11 as one exclude-self
//!   capture. The canceller is not needed. When it cannot be built or fails, system
//!   audio is the endpoint capture plus the canceller exactly as before
//!   ([`Route::Endpoint`]) — for the rest of the session when the platform refused or
//!   its captures delivered nothing, and only until it is safe again when our own
//!   playout merely could not be found ([`routing`]).
//!
//! The platform half is [`backend`]: PulseAudio/PipeWire per-stream taps on Linux,
//! WASAPI process loopback on Windows. Everything they capture meets in a
//! [`mix::Mixer`], which the engine reads one frame per tick through a [`Reader`].

pub(crate) mod mix;

#[cfg(target_os = "linux")]
#[path = "linux.rs"]
mod backend;
#[cfg(target_os = "windows")]
#[path = "windows.rs"]
mod backend;
#[cfg(not(any(target_os = "linux", target_os = "windows")))]
#[path = "none.rs"]
mod backend;
#[cfg(target_os = "linux")]
pub(crate) mod pulse;
mod routing;

/// A media session has started — a new call, or a dropped one resumed (see
/// [`routing::session_started`]). On Windows the previous session's capture side is
/// woken at once, so that it sees it is no longer wanted and lets go (below).
pub(crate) fn session_started() -> u64 {
    let generation = routing::session_started();
    #[cfg(target_os = "windows")]
    wake();
    generation
}

/// Windows: held by a capture side for as long as its captures are open, so that a new
/// session's capture side opens nothing until the previous one has closed everything. A
/// build that refuses a second capture of one process tree (20348 does) would otherwise
/// refuse the new session's capture of an application the old one still held.
#[cfg(target_os = "windows")]
static CAPTURE_SIDE: Mutex<()> = Mutex::new(());
// A real sound server, real players, and the question that matters: is anything but the
// chosen application in the share?
#[cfg(all(test, target_os = "linux"))]
pub(crate) mod live_test;
// The same for system audio, which is every other application, one by one.
#[cfg(all(test, target_os = "linux"))]
mod live_left_out_test;
#[cfg(all(test, target_os = "linux"))]
mod live_system_test;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use client_core::media::SCREEN_AUDIO_SAMPLES;
use serde::Serialize;

use mix::Mixer;

/// An application that can be shared, as a backend found it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Candidate {
    /// Opaque to everything but the backend that issued it.
    pub id: String,
    /// "Firefox".
    pub name: String,
    /// Whatever narrows it down: a tab title, a file name. May be empty.
    pub detail: String,
}

/// What the capture side should be running right now.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Want {
    /// Everything the machine plays except this process.
    pub everything_else: bool,
    /// How: one capture per application rather than one of everything but us. Windows
    /// only; the Linux backend builds it per stream either way.
    pub by_app: bool,
    pub apps: Vec<String>,
}

/// What became of it.
#[derive(Debug, Default)]
pub(crate) struct Outcome {
    /// Selected applications that no longer exist.
    pub gone: Vec<String>,
    /// Selected applications that could not be captured, and why.
    pub failed: Vec<(String, String)>,
    /// "Everything except us" cannot be captured this session, and why.
    pub everything_else_failed: Option<String>,
    /// Windows: the single exclude-self capture cannot be used this session, and why.
    /// App by app takes over; it is not the route failing.
    pub exclude_failed: Option<String>,
    /// "Everything except us" is not safe for now — our own playout cannot be found to
    /// leave out, or the server stopped answering — and why. Looked at again.
    pub everything_else_unavailable: Option<String>,
    /// Applications "everything except us" is leaving out right now — their capture
    /// failed, and they are tried again later — by name. Linux; never set on Windows.
    pub left_out: Vec<String>,
}

/// One row of the list the UI shows.
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct AppRow {
    pub id: String,
    pub name: String,
    pub detail: String,
    pub selected: bool,
    /// False: shown, greyed, with [`AppRow::reason`]. Never hidden — an application
    /// that silently is not in the list reads as "Sona cannot see it".
    pub available: bool,
    pub reason: Option<String>,
}

/// The list, or why there is none on this machine.
#[derive(Clone, Debug, Serialize, Default)]
pub struct AppList {
    pub supported: bool,
    pub reason: Option<String>,
    pub apps: Vec<AppRow>,
}

/// Where the engine's share-audio frames come from at this moment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Route {
    /// The whole output device, with the echo canceller behind it.
    Endpoint,
    /// Per-application captures through the [`Mixer`]. Nothing of ours is in it.
    Mixed,
}

#[derive(Default)]
struct Share {
    /// "Share system audio" is on.
    system: bool,
    /// Applications ticked. Remembered while `system` is on, used while it is off.
    apps: Vec<String>,
    /// Name and detail of every ticked application, as last seen. A paused player has
    /// no stream to list, and must not lose its row — or its tick — for pausing.
    labels: HashMap<String, (String, String)>,
    /// Applications that could not be captured this call, and why.
    failed: HashMap<String, String>,
    /// The call's "screen audio track on" switch.
    flag: Option<Arc<AtomicBool>>,
    /// What the capture side's last pass left out of "everything except us" (see
    /// [`Outcome::left_out`]), for the call settings line.
    left_out: Vec<String>,
}

static SHARE: Mutex<Option<Share>> = Mutex::new(None);

fn share<T>(f: impl FnOnce(&mut Share) -> T) -> T {
    let mut g = match SHARE.lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    };
    f(g.get_or_insert_with(Share::default))
}

impl Share {
    /// The audio track is on exactly while there is something to send on it.
    fn apply(&self) {
        if let Some(flag) = &self.flag {
            flag.store(self.system || !self.apps.is_empty(), Ordering::Relaxed);
        }
    }
}

/// A call has started: forget the last one's choices and take its audio-track switch.
///
/// Why app by app is not in use is the *session's*, and every session — this call's
/// first, and each resumed one — clears it as it starts ([`session_started`]).
pub(crate) fn bind(flag: Arc<AtomicBool>) {
    share(|s| {
        *s = Share {
            flag: Some(flag),
            ..Share::default()
        };
        s.apply();
    });
}

/// "Share system audio" was switched.
pub(crate) fn set_system(on: bool) {
    share(|s| {
        s.system = on;
        s.apply();
    });
    wake();
}

/// The share itself has stopped: no audio of any kind, and nothing left ticked for a
/// later share to start sending unasked.
pub(crate) fn stopped() {
    share(|s| {
        s.system = false;
        s.apps.clear();
        s.labels.clear();
        s.left_out.clear();
        s.apply();
    });
    wake();
}

/// Replace the set of ticked applications. Returns the list as it now stands.
///
/// Only ids this machine is offering right now (or that are already ticked) are
/// accepted: the id comes back from a webview, and "capture process 4" is not a
/// request to honour because it was asked for.
pub(crate) fn set_apps(ids: Vec<String>) -> Result<AppList, String> {
    if let Some(reason) = backend::unsupported() {
        return Err(reason);
    }
    let offered = backend::candidates()?;
    share(|s| {
        let mut next = Vec::new();
        for id in ids {
            if next.contains(&id) || s.failed.contains_key(&id) {
                continue;
            }
            if let Some(c) = offered.iter().find(|c| c.id == id) {
                s.labels
                    .insert(id.clone(), (c.name.clone(), c.detail.clone()));
            } else if !s.apps.contains(&id) {
                continue;
            }
            next.push(id);
        }
        s.labels.retain(|id, _| next.contains(id));
        s.apps = next;
        s.apply();
    });
    wake();
    Ok(merge(offered))
}

/// What can be shared, and what is.
pub(crate) fn list() -> AppList {
    if let Some(reason) = backend::unsupported() {
        return AppList {
            supported: false,
            reason: Some(reason),
            apps: Vec::new(),
        };
    }
    match backend::candidates() {
        Ok(offered) => merge(offered),
        Err(reason) => AppList {
            supported: false,
            reason: Some(reason),
            apps: Vec::new(),
        },
    }
}

fn merge(offered: Vec<Candidate>) -> AppList {
    let mut apps = share(|s| {
        let mut rows: Vec<AppRow> = offered
            .iter()
            .map(|c| AppRow {
                id: c.id.clone(),
                name: c.name.clone(),
                detail: c.detail.clone(),
                selected: s.apps.contains(&c.id),
                available: !s.failed.contains_key(&c.id),
                reason: s.failed.get(&c.id).cloned(),
            })
            .collect();
        // Ticked but not playing at this moment: still an application, still ticked.
        for id in &s.apps {
            if rows.iter().any(|r| &r.id == id) {
                continue;
            }
            let (name, detail) = s.labels.get(id).cloned().unwrap_or_default();
            rows.push(AppRow {
                id: id.clone(),
                name,
                detail,
                selected: true,
                available: true,
                reason: None,
            });
        }
        // Keep what the list last showed for a ticked application up to date.
        for c in &offered {
            if s.apps.contains(&c.id) {
                s.labels
                    .insert(c.id.clone(), (c.name.clone(), c.detail.clone()));
            }
        }
        rows
    });
    apps.sort_by(|a, b| (a.name.to_lowercase(), &a.id).cmp(&(b.name.to_lowercase(), &b.id)));
    AppList {
        supported: true,
        reason: None,
        apps,
    }
}

/// How "everything except us" is being captured, when it is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Everything {
    /// One capture of everything but this process: Windows 11's exclude mode.
    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    Exclude,
    /// One capture per application, summed: Windows 10, Windows 11 after the single one
    /// failed, and always on Linux (one per application stream on the call's sink).
    ByApp,
}

/// `SONA_SHARE_AUDIO`, for diagnosing a machine from the command line:
///
/// * `endpoint` — always the output device and the echo canceller (every platform);
/// * `byapp` — "everything except us" built app by app: on Windows never the single
///   exclude-self capture; on Linux the default anyway;
/// * `exclude` — Windows: the single exclude-self capture even below Windows 11, and the
///   output device if it fails, skipping app by app. Linux has no single capture of
///   everything but one client, so there it is the same as `byapp`.
///
/// Anything else, or nothing, is the automatic order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Forced {
    Endpoint,
    ByApp,
    Exclude,
}

/// Set by tests: 1 endpoint, 2 byapp, 3 exclude — as if `SONA_SHARE_AUDIO` said so.
#[cfg(test)]
pub(crate) static FORCED_FOR_TESTS: std::sync::atomic::AtomicU8 =
    std::sync::atomic::AtomicU8::new(0);

fn forced() -> Option<Forced> {
    #[cfg(test)]
    match FORCED_FOR_TESTS.load(Ordering::Relaxed) {
        1 => return Some(Forced::Endpoint),
        2 => return Some(Forced::ByApp),
        3 => return Some(Forced::Exclude),
        _ => {}
    }
    static FORCED: std::sync::OnceLock<Option<Forced>> = std::sync::OnceLock::new();
    *FORCED.get_or_init(|| {
        let v = std::env::var("SONA_SHARE_AUDIO").unwrap_or_default();
        match v.to_ascii_lowercase().as_str() {
            "endpoint" => Some(Forced::Endpoint),
            "byapp" => Some(Forced::ByApp),
            "exclude" => Some(Forced::Exclude),
            _ => None,
        }
    })
}

/// How the system-audio path is captured as "everything except us" right now — `None`
/// when it is the output device and the canceller.
fn structural_system() -> Option<Everything> {
    if forced() == Some(Forced::Endpoint) || !routing::usable() {
        return None;
    }
    backend::everything(routing::exclude_usable(), forced())
}

/// Where share audio comes from right now.
pub(crate) fn route() -> Route {
    let system = share(|s| s.system);
    let how = if system { structural_system() } else { None };
    say_tier(system, how);
    if system && how.is_none() {
        Route::Endpoint
    } else {
        Route::Mixed
    }
}

fn want() -> Want {
    share(|s| {
        if s.system {
            let how = structural_system();
            Want {
                everything_else: how.is_some(),
                by_app: how == Some(Everything::ByApp),
                apps: Vec::new(),
            }
        } else {
            Want {
                everything_else: false,
                by_app: false,
                apps: s.apps.clone(),
            }
        }
    })
}

/// Which way share audio is being taken, as one word for the call's diagnostics, and why
/// when it is not the way this machine would start with.
///
/// `"exclude"` — everything except this app, one capture; `"byapp"` — everything except
/// this app, one capture per application; `"endpoint"` — the output device and the echo
/// canceller; `"apps"` — the applications ticked; `"off"`.
///
/// From what is already known — the switches and the session's routing state — never by
/// asking the sound server: the call settings poll this.
#[cfg_attr(not(any(target_os = "windows", target_os = "linux")), allow(dead_code))]
pub(crate) fn status() -> (&'static str, Option<String>) {
    let (system, apps, left_out) = share(|s| (s.system, !s.apps.is_empty(), s.left_out.clone()));
    if !system {
        return (if apps { "apps" } else { "off" }, None);
    }
    let (exclude_why, broken_why) = routing::reasons();
    match structural_system() {
        Some(Everything::Exclude) => ("exclude", None),
        Some(Everything::ByApp) => {
            let why = exclude_why
                .map(|w| format!("one capture of everything failed: {w}"))
                .or_else(|| backend::why_not_exclude(forced()));
            // An application left out of it is part of the answer to "what is being
            // sent": the route is right, the share is not complete.
            let why = match (why, left_out_note(&left_out)) {
                (Some(w), Some(n)) => Some(format!("{w}; {n}")),
                (w, n) => w.or(n),
            };
            ("byapp", why)
        }
        None => (
            "endpoint",
            if forced() == Some(Forced::Endpoint) {
                Some("SONA_SHARE_AUDIO=endpoint".into())
            } else {
                broken_why
                    .or_else(|| {
                        exclude_why.map(|w| format!("one capture of everything failed: {w}"))
                    })
                    .or_else(backend::why_endpoint)
            },
        ),
    }
}

/// "Spotify could not be captured — tried again later", for the call settings line.
fn left_out_note(names: &[String]) -> Option<String> {
    let list = match names {
        [] => return None,
        [one] => one.clone(),
        [first @ .., last] if names.len() <= 3 => format!("{} and {last}", first.join(", ")),
        _ => format!(
            "{} applications ({}, {} more)",
            names.len(),
            names[..2].join(", "),
            names.len() - 2
        ),
    };
    Some(format!("{list} could not be captured — tried again later"))
}

/// Say so, once, whenever the system-audio path changes — which way, and why.
fn say_tier(system: bool, how: Option<Everything>) {
    use std::sync::atomic::AtomicU8;
    static LAST: AtomicU8 = AtomicU8::new(0);
    if !cfg!(any(target_os = "windows", target_os = "linux")) {
        return;
    }
    let now = match (system, how) {
        (false, _) => 0,
        (true, Some(Everything::Exclude)) => 1,
        (true, Some(Everything::ByApp)) => 2,
        (true, None) => 3,
    };
    if LAST.swap(now, Ordering::Relaxed) != now && now != 0 {
        let (word, why) = status();
        crate::diag!(
            "[media] share-audio: system audio is now taken as \"{word}\"{}",
            why.map(|w| format!(" ({w})")).unwrap_or_default()
        );
    }
}

/// For the harnesses that measure the output device and its canceller: this session
/// takes system audio that way, whatever this machine would otherwise do.
#[cfg(test)]
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub(crate) fn use_endpoint_for_tests() {
    let now = routing::generation();
    routing::report(
        now,
        None,
        Some("a test asked for the output device".into()),
        None,
    );
}

/// Take in what a pass found. `generation`: the session whose capture made the pass —
/// one that has ended changes nothing for the one that replaced it.
fn settle(generation: u64, out: Outcome) {
    if generation != routing::generation() {
        return;
    }
    match routing::report(
        generation,
        out.exclude_failed,
        out.everything_else_failed,
        out.everything_else_unavailable,
    ) {
        routing::Change::Nothing => {}
        routing::Change::ExcludeBroken(why) => crate::diag!(
            "[media] share-audio: capturing everything except this app in one capture failed ({why}) — one capture per application for the rest of this session"
        ),
        routing::Change::Broken(why) => crate::diag!(
            "[media] share-audio: capturing everything except this app failed ({why}) — using the output device and the echo canceller for the rest of this session"
        ),
        routing::Change::Waiting(why) => {
            crate::diag!(
                "[media] share-audio: {why} — using the output device and the echo canceller until it is back"
            );
            look_again(generation);
        }
    }
    let left_out = out.left_out;
    share(|s| s.left_out = left_out);
    if out.gone.is_empty() && out.failed.is_empty() {
        return;
    }
    share(|s| {
        for id in &out.gone {
            crate::diag!("[media] share-audio: {id} has exited — no longer shared");
            s.apps.retain(|a| a != id);
            s.labels.remove(id);
            s.failed.remove(id);
        }
        for (id, why) in out.failed {
            crate::diag!("[media] share-audio: {id} cannot be captured ({why})");
            s.apps.retain(|a| *a != id);
            s.failed.insert(id, why);
        }
        s.apply();
    });
}

/// While app by app waits on our own playout: look for it every couple of seconds, and
/// go back to app by app the moment it is there. Off the engine's thread — asking the
/// sound server can take its time — and on its own, because the per-application capture
/// is not being read while the output device stands in.
fn look_again(generation: u64) {
    /// A look-again that dies mid-wait must not leave the session waiting on a look that
    /// is no longer happening — the share would stay on the output device for the rest
    /// of the call. Every ordinary way out already settles the wait; a panic does not.
    struct Stopped(u64);
    impl Drop for Stopped {
        fn drop(&mut self) {
            if std::thread::panicking() {
                routing::stopped_looking(self.0);
            }
        }
    }
    let spawned = std::thread::Builder::new()
        .name("sona-appaudio-look".into())
        .spawn(move || {
            let _stopped = Stopped(generation);
            loop {
                std::thread::sleep(Duration::from_secs(2));
                if routing::generation() != generation
                    || !routing::waiting(generation)
                    || !share(|s| s.system)
                {
                    routing::stopped_looking(generation);
                    return;
                }
                if backend::playout_visible() == Some(true) {
                    if routing::found_again(generation) {
                        crate::diag!(
                            "[media] share-audio: everything except this app can be captured again — back from the output device"
                        );
                    }
                    return;
                }
            }
        });
    if spawned.is_err() {
        routing::stopped_looking(generation);
    }
}

// ── The capture side's clock ────────────────────────────────────────────────────────

static WAKE: (Mutex<bool>, Condvar) = (Mutex::new(false), Condvar::new());

/// Have the capture side look again now rather than at its next periodic pass.
pub(crate) fn wake() {
    if let Ok(mut pending) = WAKE.0.lock() {
        *pending = true;
        WAKE.1.notify_all();
    }
}

fn wait(limit: Duration) {
    let Ok(mut pending) = WAKE.0.lock() else {
        std::thread::sleep(limit);
        return;
    };
    if !*pending {
        pending = match WAKE.1.wait_timeout(pending, limit) {
            Ok((g, _)) => g,
            Err(_) => return,
        };
    }
    *pending = false;
}

/// How often the capture side looks at what is playing when nothing has told it to.
/// The backends are woken by the platform when something changes; this is the net
/// under that, and what notices an application exiting.
const LOOK_EVERY: Duration = Duration::from_millis(250);

/// The capture side's thread winding down, however it ends.
///
/// Its ordinary end empties the mix and lets the next read start it again. A panic used
/// to end it with `running` still set, which no read ever starts again: the share sent
/// silence for the rest of the session and nothing anywhere said why. Now a panic is
/// said, and whatever was being captured is reported as failed — ticked applications
/// are greyed with the reason, system audio goes back to the output device and its
/// canceller — before the next read is free to start afresh.
struct Winding {
    mixer: Arc<Mixer>,
    running: Arc<AtomicBool>,
    generation: u64,
}

impl Drop for Winding {
    fn drop(&mut self) {
        self.mixer.clear();
        if std::thread::panicking() {
            crate::diag!(
                "[media] share-audio: the capture side stopped on a panic — reporting what it was capturing as failed"
            );
            let want = want();
            let why = "capturing it stopped unexpectedly";
            settle(
                self.generation,
                Outcome {
                    failed: want.apps.into_iter().map(|id| (id, why.into())).collect(),
                    everything_else_failed: want.everything_else.then(|| why.into()),
                    ..Outcome::default()
                },
            );
        }
        self.running.store(false, Ordering::Relaxed);
    }
}

/// The engine's end of the mix. Starts the capture side on first use, and lets it stop
/// when frames stop being asked for — the same lifecycle as every other capture.
pub(crate) struct Reader {
    mixer: Arc<Mixer>,
    last_poll: Arc<Mutex<Instant>>,
    running: Arc<AtomicBool>,
    /// The session this reader belongs to.
    generation: u64,
}

/// A capture side that nobody has read from for this long is not deciding anything for
/// anyone: the engine reads every 20 ms. What it sees then — above all its own call's
/// playout gone, as it is when the call leg drops — is the end of a session, not news.
const UNREAD: Duration = Duration::from_millis(200);

impl Reader {
    pub(crate) fn new() -> Reader {
        Reader {
            mixer: Arc::new(Mixer::default()),
            last_poll: Arc::new(Mutex::new(Instant::now())),
            running: Arc::new(AtomicBool::new(false)),
            generation: routing::generation(),
        }
    }

    /// The next 20 ms. False (and `buf` untouched) when nothing is playing.
    pub(crate) fn read(&mut self, buf: &mut [i16; SCREEN_AUDIO_SAMPLES]) -> bool {
        if let Ok(mut t) = self.last_poll.lock() {
            *t = Instant::now();
        }
        if !self.running.swap(true, Ordering::Relaxed) {
            let (mixer, last_poll, running, generation) = (
                self.mixer.clone(),
                self.last_poll.clone(),
                self.running.clone(),
                self.generation,
            );
            let spawned = std::thread::Builder::new()
                .name("sona-appaudio".into())
                .spawn(move || {
                    // First in, so last out: whatever ends this thread, it winds down
                    // after the captures below are stopped.
                    #[cfg(target_os = "windows")]
                    let _side = CAPTURE_SIDE.lock().unwrap_or_else(|p| p.into_inner());
                    let _winding = Winding {
                        mixer: mixer.clone(),
                        running,
                        generation,
                    };
                    let mut captures = backend::Captures::new(mixer.clone());
                    let unread = || {
                        last_poll
                            .lock()
                            .map(|t| t.elapsed())
                            .unwrap_or(super::CAPTURE_LINGER)
                    };
                    // A newer session has its own; this one winds down at once.
                    while unread() < super::CAPTURE_LINGER && routing::generation() == generation {
                        let want = want();
                        // Unread, it only ever lets go: stopping must not wait, but
                        // nothing it would start or conclude is for anyone.
                        if unread() < UNREAD || (want.apps.is_empty() && !want.everything_else) {
                            settle(generation, captures.reconcile(&want));
                        }
                        wait(LOOK_EVERY);
                    }
                });
            if spawned.is_err() {
                self.running.store(false, Ordering::Relaxed);
            }
        }
        self.mixer.mix(buf)
    }
}

#[cfg(target_os = "linux")]
pub use pulse::our_monitor_source;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_application_left_out_is_named_in_the_call_settings() {
        let names = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(left_out_note(&[]), None);
        assert_eq!(
            left_out_note(&names(&["Spotify"])).as_deref(),
            Some("Spotify could not be captured — tried again later")
        );
        assert_eq!(
            left_out_note(&names(&["Spotify", "Firefox", "mpv"])).as_deref(),
            Some("Spotify, Firefox and mpv could not be captured — tried again later")
        );
        assert_eq!(
            left_out_note(&names(&["a", "b", "c", "d", "e"])).as_deref(),
            Some("5 applications (a, b, 3 more) could not be captured — tried again later")
        );
    }

    /// One test, because the state under it is one process-wide value.
    #[test]
    fn the_audio_track_is_on_exactly_while_there_is_something_to_send() {
        let flag = Arc::new(AtomicBool::new(true));
        bind(flag.clone());
        assert!(!flag.load(Ordering::Relaxed), "a new call starts silent");

        set_system(true);
        assert!(flag.load(Ordering::Relaxed));
        set_system(false);
        assert!(!flag.load(Ordering::Relaxed), "system off, nothing ticked");

        share(|s| {
            s.apps = vec!["a".into(), "b".into()];
            s.apply();
        });
        assert!(flag.load(Ordering::Relaxed), "an application is ticked");
        assert_eq!(
            want().apps,
            vec!["a".to_string(), "b".to_string()],
            "ticked applications are captured while system audio is off"
        );

        // One exits, one cannot be captured: both leave the selection, and with
        // nothing left the track goes off rather than sending silence forever.
        let now = routing::generation();
        settle(
            now,
            Outcome {
                gone: vec!["a".into()],
                ..Outcome::default()
            },
        );
        assert!(flag.load(Ordering::Relaxed));
        settle(
            now,
            Outcome {
                failed: vec![("b".into(), "refused".into())],
                ..Outcome::default()
            },
        );
        assert!(!flag.load(Ordering::Relaxed));
        let rows = merge(vec![Candidate {
            id: "b".into(),
            name: "B".into(),
            detail: String::new(),
        }])
        .apps;
        assert_eq!(rows.len(), 1);
        assert!(
            !rows[0].available && rows[0].reason.as_deref() == Some("refused"),
            "an application that cannot be captured is listed, greyed, with the reason"
        );

        // System audio on puts the ticks aside without forgetting them.
        share(|s| {
            s.failed.clear();
            s.apps = vec!["c".into()];
            s.labels.insert("c".into(), ("C".into(), "song".into()));
            s.system = true;
            s.apply();
        });
        assert!(want().apps.is_empty());
        let rows = merge(Vec::new()).apps;
        assert!(
            rows.len() == 1 && rows[0].selected && rows[0].name == "C",
            "a ticked application that has gone quiet keeps its row and its tick"
        );

        // The share ends: nothing may carry over into the next one.
        stopped();
        assert!(!flag.load(Ordering::Relaxed));
        assert!(merge(Vec::new()).apps.is_empty());

        // The capture side dies on a panic while an application is ticked: that is
        // said, not left looking like a quiet share — the application is reported as
        // failed, the track goes off, and the reader may start the capture side again.
        share(|s| {
            s.apps = vec!["d".into()];
            s.apply();
        });
        let running = Arc::new(AtomicBool::new(true));
        let winding = Winding {
            mixer: Arc::new(Mixer::default()),
            running: running.clone(),
            generation: routing::generation(),
        };
        let died = std::thread::spawn(move || {
            let _winding = winding;
            panic!("a capture side that dies");
        })
        .join();
        assert!(died.is_err());
        assert!(
            !running.load(Ordering::Relaxed),
            "nothing could start it again"
        );
        assert!(!flag.load(Ordering::Relaxed), "the track is still on");
        let rows = merge(Vec::new()).apps;
        assert!(
            rows.is_empty() && share(|s| s.failed.contains_key("d")),
            "the application it was capturing is not reported as failed"
        );
        stopped();
    }
}
