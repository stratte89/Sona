//! Crash capture: what ended the last run, recorded on this machine.
//!
//! When the app dies, the cause has to be recoverable from the machine it died on,
//! without anyone reproducing it. v0.1.67 on Windows ended with heap corruption
//! (`0xC0000374`) as a share started; the app's own log had nothing, because the
//! process was gone before a line could be written, and all there was to go on was an
//! Event Log entry pasted from a stranger's machine.
//!
//! **Nothing leaves the machine.** Records are written to a small text file in the data
//! directory, shown in Settings → Crash reports, and copied out by hand if the user
//! chooses to. Because they are always written — unlike `diag!`, which is off unless
//! asked for — they hold nothing private; [`report`] says exactly what goes in.
//!
//! Four mechanisms, because each misses something:
//!
//! | | catches | misses |
//! |---|---|---|
//! | sentinel ([`sentinel`]) | every end without the quit path: fail-fast, abort, kill, power loss | *why* |
//! | panic hook ([`panic`]) | Rust panics, any thread | everything else |
//! | Windows handlers | heap corruption, access violations, other fatal exceptions | fail-fast (`0xC0000409`, Rust's `abort`) |
//! | Linux signal handlers | SIGSEGV/SIGBUS/SIGILL/SIGFPE/SIGABRT; SIGTERM & co. as "asked to end" | SIGKILL, `_exit`, most stack overflows (see [`linux`]) |
//!
//! The sentinel is a file the run holds for its whole life and whose contents are the
//! run's [`page`]: version, start time, the last breadcrumbs ([`crate::crumb!`]), the
//! audio add-ons that were loaded, and whatever a handler recorded. A clean exit marks
//! it so. At the next start a page not marked clean is turned into a record — always —
//! and the UI shows a notice once only if the record holds a cause: a handler's crash,
//! or a panic that ended the process ([`report::Ending::notice`]). An end with no cause
//! on record (a logout's `_exit`, Task Manager, a fail-fast) is recorded quietly.
//!
//! Not on Android, where logcat already has every crash: there only [`crate::crumb!`]
//! and the two commands exist, as no-ops.

#[cfg(target_os = "linux")]
mod linux;
#[cfg(not(target_os = "android"))]
mod modules;
#[cfg(not(target_os = "android"))]
mod page;
#[cfg(not(target_os = "android"))]
mod panic;
#[cfg(not(target_os = "android"))]
mod report;
#[cfg(not(target_os = "android"))]
mod sentinel;
#[cfg(windows)]
mod windows;

#[cfg(all(test, not(target_os = "android")))]
mod live_tests;
#[cfg(all(test, not(target_os = "android")))]
mod tests;

/// A breadcrumb: one fixed step of what the app is doing, kept in the run's page so a
/// crash record — even one written only at the next start, after a fail-fast — can say
/// what came last. A string literal only: nothing that could carry user data, and
/// nothing to format. Costs a handful of atomic stores; place it at native boundaries
/// that can take the process down, not in loops.
///
/// ```ignore
/// crate::crumb!("share-audio: activating process loopback");
/// ```
#[macro_export]
macro_rules! crumb {
    ($step:literal) => {{
        #[cfg(not(target_os = "android"))]
        $crate::crash::crumb($step);
    }};
}

#[cfg(not(target_os = "android"))]
pub(crate) use page::crumb;

#[cfg(not(target_os = "android"))]
use std::path::{Path, PathBuf};
#[cfg(not(target_os = "android"))]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(not(target_os = "android"))]
use std::sync::Mutex;

#[cfg(not(target_os = "android"))]
pub(super) fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Set by whichever handler records the run's fatal event first. Everything after —
/// a second crash on another thread, a fault inside a handler — leaves the record alone,
/// which is also what keeps a handler from looping on its own fault.
#[cfg(not(target_os = "android"))]
static CLAIMED: AtomicBool = AtomicBool::new(false);

#[cfg(not(target_os = "android"))]
pub(super) fn claim_fatal() -> bool {
    !CLAIMED.swap(true, Ordering::AcqRel)
}

/// Start crash capture for this process: the handlers, then this run's sentinel in the
/// app's data directory. First thing in `run()`, before the window, the webview and the
/// plugins exist, so a crash while they start is covered too.
///
/// The directory is the one tauri's `app_data_dir()` resolves to — the platform data
/// directory joined with the app's identifier, by the same `dirs` crate — worked out here
/// because there is no app handle yet. Arming this early is safe for a second launch:
/// it finds the sentinel held by the running instance and leaves it alone (see
/// [`sentinel`]), then the single-instance plugin hands it off and it exits.
#[cfg(not(target_os = "android"))]
pub(crate) fn start(identifier: &str, version: &impl std::fmt::Display) {
    install();
    match dirs::data_dir() {
        Some(data) => arm(&data.join(identifier), &version.to_string()),
        None => crate::diag!("[crash] no data directory; crash capture is off"),
    }
}

/// Install the panic hook and the platform's handlers. They write into a static page
/// until [`arm`] maps the real one.
#[cfg(not(target_os = "android"))]
pub(crate) fn install() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        panic::install();
        #[cfg(windows)]
        windows::install();
        #[cfg(target_os = "linux")]
        linux::install();
    });
}

/// The file the run holds, kept open (and its page mapped) until the process ends.
#[cfg(not(target_os = "android"))]
static HELD: Mutex<Option<std::fs::File>> = Mutex::new(None);

/// Start this run's record in `dir`, first turning whatever the last run left into a
/// crash record. Only the process that can take the sentinel does either: a second
/// launch finds it taken by the live first one and does nothing.
#[cfg(not(target_os = "android"))]
pub(crate) fn arm(dir: &Path, version: &str) {
    // The same private directory the engine creates a moment later (`init_data_dir`).
    let _ = crate::privfile::create_dir_private(dir);
    report::set_dir(dir);
    match sentinel::claim(dir) {
        sentinel::Claim::Claimed { file, previous } => adopt(dir, file, previous, version),
        sentinel::Claim::Busy => {
            crate::diag!("[crash] another live instance holds the sentinel; not touching it");
            // The holder may be on its way out — an update's installer starts the new
            // version as the old one exits — so keep asking for a while, off the startup
            // path. A real second launch is handed off and gone long before this ends.
            let (dir, version) = (dir.to_path_buf(), version.to_string());
            let _ = std::thread::Builder::new()
                .name("crash-claim".into())
                .spawn(move || {
                    for _ in 0..30 {
                        std::thread::sleep(std::time::Duration::from_secs(1));
                        match sentinel::claim(&dir) {
                            sentinel::Claim::Busy => continue,
                            sentinel::Claim::Claimed { file, previous } => {
                                adopt(&dir, file, previous, &version)
                            }
                            sentinel::Claim::Failed(_) => {}
                        }
                        return;
                    }
                });
        }
        sentinel::Claim::Failed(e) => crate::diag!("[crash] no sentinel: {e}"),
    }
}

/// The sentinel is ours: report what the last run left, then start this run's page.
#[cfg(not(target_os = "android"))]
fn adopt(dir: &Path, file: std::fs::File, previous: Option<Box<page::Page>>, version: &str) {
    if let Some(prev) = previous {
        look_back(dir, &prev);
    }
    match sentinel::begin(&file, version) {
        // SAFETY: `begin` returns a page-long shared mapping that is never unmapped.
        Ok(ptr) => unsafe { page::publish(ptr) },
        Err(e) => {
            crate::diag!("[crash] could not map the sentinel: {e}");
            return;
        }
    }
    if let Ok(mut held) = HELD.lock() {
        *held = Some(file);
    }
    census();
    // The page's sign of life, for "ran for about…" after an end nothing recorded. Once
    // a minute: often enough for that, rare enough not to keep a disk awake.
    let _ = std::thread::Builder::new()
        .name("crash-alive".into())
        .spawn(|| loop {
            std::thread::sleep(std::time::Duration::from_secs(60));
            page::current().alive.store(now_secs(), Ordering::Relaxed);
        });
}

/// Report on `previous`, the page a dead run left in `dir`: a record in the log, and the
/// notice if it is worth one. Returns the record.
#[cfg(not(target_os = "android"))]
fn look_back(dir: &Path, previous: &page::Page) -> Option<(String, bool)> {
    let how = report::classify(previous, sentinel::rebooted_since(previous))?;
    let entry = report::ended_entry(previous, &how);
    report::append(dir, &entry);
    let notice = how.notice();
    if notice {
        report::set_unseen(dir, "Sona crashed the last time it ran.");
    }
    Some((entry, notice))
}

/// What a start in `dir` would report about the run before it, without starting a run:
/// the next-start logic on its own, for the tests. `Err` if a live process holds it.
#[cfg(all(test, not(target_os = "android")))]
pub(super) fn examine(dir: &Path) -> Result<Option<(String, bool)>, ()> {
    match sentinel::claim(dir) {
        sentinel::Claim::Busy => Err(()),
        sentinel::Claim::Failed(e) => panic!("claim failed: {e}"),
        sentinel::Claim::Claimed { file, previous } => {
            let out = previous.and_then(|p| look_back(dir, &p));
            sentinel::consume(&file);
            Ok(out)
        }
    }
}

/// The run is ending the way it is meant to: the tray's Quit, an update handing over to
/// its installer, Windows ending the session (tao turns `WM_ENDSESSION` into the same
/// exit). The page stays mapped to the end, so a crash *during* shutdown is still
/// recorded — as one that happened while closing.
#[cfg(not(target_os = "android"))]
pub(crate) fn ending_cleanly() {
    crate::crumb!("app: quitting");
    let page = page::current();
    page.state.store(page::CLEAN, Ordering::Release);
    sentinel::flush(page);
}

/// An ending that did not happen after all (the installer would not start).
#[cfg(not(target_os = "android"))]
#[cfg_attr(not(windows), allow(dead_code))] // only the Windows updater hands off
pub(crate) fn still_running() {
    page::current()
        .state
        .store(page::RUNNING, Ordering::Release);
}

/// Note which modules are loaded: for naming the module a crash address is in, and for
/// the audio add-ons a record should mention. At startup and wherever audio starts.
#[cfg(not(target_os = "android"))]
pub(crate) fn census() {
    #[cfg(windows)]
    {
        let noted = windows::census();
        if !noted.is_empty() {
            crate::diag!(
                "[crash] audio add-ons loaded in this process: {}",
                noted.join(", ")
            );
        }
        page::current().set_noted(&noted);
    }
    #[cfg(target_os = "linux")]
    linux::census();
}

#[derive(serde::Serialize)]
pub struct CrashReportsView {
    /// False where crash capture does not exist (Android).
    supported: bool,
    count: usize,
    /// The newest records, newest first, ready to show and copy.
    text: String,
}

#[cfg(not(target_os = "android"))]
fn data_dir() -> Option<PathBuf> {
    report::dir()
}

/// The records kept on this device. Read-only; nothing here goes anywhere.
#[tauri::command]
pub fn crash_reports() -> CrashReportsView {
    #[cfg(not(target_os = "android"))]
    {
        let entries = data_dir()
            .map(|d| report::latest(&d, 20))
            .unwrap_or_default();
        CrashReportsView {
            supported: true,
            count: entries.len(),
            text: entries.join("\n\n"),
        }
    }
    #[cfg(target_os = "android")]
    CrashReportsView {
        supported: false,
        count: 0,
        text: String::new(),
    }
}

/// The notice for the last abnormal end, handed over once: `None` afterwards, until the
/// next one.
#[tauri::command]
pub fn crash_notice() -> Option<String> {
    #[cfg(not(target_os = "android"))]
    {
        data_dir().and_then(|d| report::take_unseen(&d))
    }
    #[cfg(target_os = "android")]
    None
}
