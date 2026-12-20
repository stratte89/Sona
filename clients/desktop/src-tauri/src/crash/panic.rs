//! The panic hook: every panic gets a record, chained in front of whatever hook was
//! there before (the standard one, which prints to stderr, keeps doing that).
//!
//! A panic on a worker thread is not fatal in this app — that thread unwinds and ends,
//! the rest carries on — so its record says so. A panic on the main thread usually ends
//! the process (it unwinds out of the event loop, or aborts if it cannot unwind through
//! the toolkit's callback), so it is also put on the page as the run's fatal event: if
//! the process then goes, the next start reports it as the cause — unless a crash
//! handler records something more specific after it.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::OnceLock;
use std::thread::ThreadId;

use super::page::{self, KIND_PANIC};
use super::report;

/// The thread that installed the hook: the app's main thread.
static MAIN: OnceLock<ThreadId> = OnceLock::new();
/// A panic in a loop must not fill the disk.
const MAX_PER_RUN: u32 = 16;
static RECORDED: AtomicU32 = AtomicU32::new(0);

pub(super) fn install() {
    let _ = MAIN.set(std::thread::current().id());
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        note(info);
        previous(info);
    }));
}

fn note(info: &std::panic::PanicHookInfo<'_>) {
    let thread = std::thread::current();
    let main = MAIN.get() == Some(&thread.id());
    let location = info
        .location()
        .map(|l| {
            format!(
                "{}:{}:{}",
                report::trim_path(l.file()),
                l.line(),
                l.column()
            )
        })
        .unwrap_or_else(|| "an unknown location".into());
    let payload = info.payload();
    let message = report::panic_message(
        payload.downcast_ref::<&'static str>().copied(),
        payload.downcast_ref::<String>().map(String::as_str),
    );

    // Put on the page without claiming it: if a crash follows, its handler still writes
    // the record (the panic stays in the log either way).
    let f = &page::current().fatal;
    if main && f.stage.load(Ordering::Acquire) == 0 {
        f.kind.store(KIND_PANIC, Ordering::Relaxed);
        f.panic_at.set(location.as_bytes());
        f.at.store(super::now_secs(), Ordering::Relaxed);
        f.stage.store(1, Ordering::Release);
    }

    if RECORDED.fetch_add(1, Ordering::Relaxed) >= MAX_PER_RUN {
        return;
    }
    let page = page::current();
    let started = page.started.load(Ordering::Relaxed);
    let mut entry = report::header(super::now_secs(), &page.version.get());
    entry += &if main {
        "Panic on the main thread (Sona usually stops after this)\n".to_string()
    } else {
        format!(
            "Panic on thread '{}' (non-fatal: that thread stopped, Sona kept running)\n",
            thread.name().unwrap_or("unnamed")
        )
    };
    entry += &format!("  at {location}: {message}\n");
    entry += &report::steps_text(&page.steps(4), started);
    report::append_now(entry);
}
