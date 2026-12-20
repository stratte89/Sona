//! The crash log: `sona-crashes.log`, plain text, a few lines per event, newest last.
//!
//! Every entry starts with a line beginning `== `, so the file splits back into entries
//! without a parser. It is capped: past [`MAX_BYTES`] the oldest entries are dropped.
//!
//! **Nothing private.** These records are written on every machine, always, so what
//! goes in is limited to: the app version and platform, times, exception codes and
//! signal numbers, addresses, module *file names* (never their folders), thread ids
//! and names, the fixed breadcrumb strings, and for a panic its source location and the
//! literal part of its message (see [`panic_message`]). No usernames, peer names,
//! message text, device names or paths under the user's profile.

use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Mutex;

use super::page::{Page, CLEAN, KIND_EXCEPTION, KIND_PANIC, KIND_SIGNAL};

pub(super) const LOG: &str = "sona-crashes.log";
/// Present while there is an abnormal end the user has not been told about; holds the
/// one line the notice shows.
pub(super) const UNSEEN: &str = "sona-crashes.unseen";
const MAX_BYTES: u64 = 64 * 1024;
const KEEP_BYTES: usize = 32 * 1024;
/// Breadcrumbs shown per record.
const STEPS: usize = 6;

/// Where the panic hook writes. Entries from before it is known are held and written
/// when it is.
static DIR: Mutex<Option<PathBuf>> = Mutex::new(None);
static HELD: Mutex<Vec<String>> = Mutex::new(Vec::new());

pub(super) fn set_dir(dir: &Path) {
    if let Ok(mut d) = DIR.lock() {
        *d = Some(dir.to_path_buf());
    }
    let held = HELD.lock().map(|mut h| std::mem::take(&mut *h));
    for entry in held.unwrap_or_default() {
        append(dir, &entry);
    }
}

pub(super) fn dir() -> Option<PathBuf> {
    DIR.lock().ok().and_then(|d| d.clone())
}

/// Append to this run's log, or hold the entry until there is one.
pub(super) fn append_now(entry: String) {
    match dir() {
        Some(d) => append(&d, &entry),
        None => {
            if let Ok(mut h) = HELD.lock() {
                if h.len() < 8 {
                    h.push(entry);
                }
            }
        }
    }
}

pub(super) fn append(dir: &Path, entry: &str) {
    use std::io::Write;
    let path = dir.join(LOG);
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    if let Ok(mut f) = opts.open(&path) {
        let _ = f.write_all(entry.as_bytes());
        if !entry.ends_with('\n') {
            let _ = f.write_all(b"\n");
        }
    }
    if std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0) > MAX_BYTES {
        let text = std::fs::read_to_string(&path).unwrap_or_default();
        let entries = split(&text);
        let mut kept = Vec::new();
        let mut size = 0;
        for e in entries.iter().rev() {
            if size + e.len() > KEEP_BYTES {
                break;
            }
            size += e.len();
            kept.push(*e);
        }
        kept.reverse();
        let _ = crate::privfile::write_private(&path, kept.concat().as_bytes());
    }
}

/// The log's entries, oldest first.
pub(super) fn split(text: &str) -> Vec<&str> {
    let mut starts: Vec<usize> = text
        .match_indices("== ")
        .map(|(i, _)| i)
        .filter(|&i| i == 0 || text.as_bytes()[i - 1] == b'\n')
        .collect();
    if starts.first() != Some(&0) {
        starts.insert(0, 0);
    }
    starts
        .iter()
        .zip(starts.iter().skip(1).chain(std::iter::once(&text.len())))
        .map(|(&a, &b)| &text[a..b])
        .filter(|e| !e.trim().is_empty())
        .collect()
}

/// The newest `n` entries, newest first.
pub(super) fn latest(dir: &Path, n: usize) -> Vec<String> {
    let text = std::fs::read_to_string(dir.join(LOG)).unwrap_or_default();
    split(&text)
        .into_iter()
        .rev()
        .take(n)
        .map(|e| e.trim_end().to_string())
        .collect()
}

/// How a run that left its page behind ended. Every one of these is recorded; only
/// some raise the notice (see [`Ending::notice`]).
#[derive(Debug, PartialEq)]
pub(super) enum Ending {
    /// A handler caught a fatal exception, or a signal the kernel raised for a fault
    /// (or the process raised on itself, as `abort` does).
    Crashed,
    /// A panic ended it: on the main thread, or one that could not unwind.
    Panicked,
    /// A signal that asks a process to end (SIGTERM, SIGHUP, SIGINT) did.
    Asked(u64),
    /// Another process sent it a signal that ends a process by default (`kill -SEGV`),
    /// and that ended it. Sent, not a fault.
    Sent(u64),
    /// `exit()` ran without the app's quit path.
    Exited,
    /// The machine restarted while it was running.
    WithMachine,
    /// No clean exit, and nothing recorded why.
    Unknown,
}

impl Ending {
    /// Is this end worth the "Sona crashed" notice at the next start?
    ///
    /// Only with a cause on record: a handler saw the crash, or a panic ended the
    /// process. An end with no recorded cause is not one — it is what a logout looks
    /// like on Linux (the display goes and GDK calls `_exit`, which nothing can see), and
    /// on Windows what Task Manager or an installer closing Sona looks like — so telling
    /// the user "Sona crashed" every morning after logging out would be wrong. It is
    /// still recorded: it is all a fail-fast leaves, with its last steps.
    pub(super) fn notice(&self) -> bool {
        match self {
            Ending::Crashed | Ending::Panicked => true,
            Ending::Asked(_)
            | Ending::Sent(_)
            | Ending::Exited
            | Ending::WithMachine
            | Ending::Unknown => false,
        }
    }
}

pub(super) fn classify(p: &Page, rebooted: bool) -> Option<Ending> {
    let fatal = p.fatal.stage.load(Ordering::Relaxed) > 0;
    if p.state.load(Ordering::Relaxed) == CLEAN && !fatal {
        return None;
    }
    Some(match p.fatal.kind.load(Ordering::Relaxed) {
        KIND_EXCEPTION | KIND_SIGNAL if fatal => Ending::Crashed,
        KIND_PANIC if fatal => Ending::Panicked,
        _ if p.signal.load(Ordering::Relaxed) != 0 => match p.signal.load(Ordering::Relaxed) {
            sig @ (1 | 2 | 15) => Ending::Asked(sig),
            sig => Ending::Sent(sig),
        },
        _ if p.exited.load(Ordering::Relaxed) != 0 => Ending::Exited,
        _ if rebooted => Ending::WithMachine,
        _ => Ending::Unknown,
    })
}

/// The record for a run that ended as `how`.
pub(super) fn ended_entry(p: &Page, how: &Ending) -> String {
    let f = &p.fatal;
    let started = p.started.load(Ordering::Relaxed);
    let steps = p.steps(STEPS);
    let crash_at = f.at.load(Ordering::Relaxed);
    let last_seen = steps
        .iter()
        .map(|(at, _)| *at)
        .chain([p.alive.load(Ordering::Relaxed), started])
        .max()
        .unwrap_or(started);
    let ended = if crash_at != 0 { crash_at } else { last_seen };
    let closing = p.state.load(Ordering::Relaxed) == CLEAN;
    let mut out = header(ended, &p.version.get());
    match how {
        Ending::Crashed => {
            let code = f.code.load(Ordering::Relaxed);
            let what = if f.kind.load(Ordering::Relaxed) == KIND_SIGNAL {
                signal_text(
                    code,
                    f.detail.load(Ordering::Relaxed) as i64,
                    f.fault.load(Ordering::Relaxed),
                )
            } else {
                exception_text(
                    code,
                    f.detail.load(Ordering::Relaxed),
                    f.fault.load(Ordering::Relaxed),
                )
            };
            out += &format!(
                "Crashed{}: {what}, thread {}\n",
                if closing { " while closing" } else { "" },
                f.thread.load(Ordering::Relaxed)
            );
            if f.stage.load(Ordering::Relaxed) >= 2 {
                out += &format!(
                    "  at {}\n",
                    place(&f.module.get(), f.offset.load(Ordering::Relaxed))
                );
            }
            let frames: Vec<String> = f
                .frame
                .iter()
                .take(f.frames.load(Ordering::Relaxed) as usize)
                .map(|fr| place(&fr.module.get(), fr.offset.load(Ordering::Relaxed)))
                .collect();
            for (i, chunk) in frames.chunks(4).enumerate() {
                let lead = if i == 0 { "  stack:" } else { "        " };
                out += &format!("{lead} {}\n", chunk.join(" < "));
            }
            // The stack is best-effort; the `at` line above is the crash site. Say why one
            // is missing or short, when a walk was made.
            match f.stage.load(Ordering::Relaxed) {
                3 => out += "  stack: the walk stopped with a fault of its own\n",
                s if s >= 4 && frames.is_empty() => {
                    out += "  stack: not captured (the walk found no frames)\n"
                }
                _ => {}
            }
        }
        Ending::Panicked => {
            out += &format!(
                "Stopped after a panic on the main thread (recorded above), at {}\n",
                f.panic_at.get()
            );
        }
        Ending::Asked(sig) => {
            out += &format!(
                "Ended by {} before quitting: something asked it to end (a logout or \
                 shutdown, `kill`, Ctrl-C). Not a crash.\n",
                signal_name(*sig)
            );
        }
        Ending::Sent(sig) => {
            out += &format!(
                "Ended by signal {sig} ({}), sent by another process rather than caused \
                 by a fault. Not a crash.\n",
                signal_name(*sig)
            );
        }
        Ending::Exited => {
            out += "Ended through exit() without Sona's own quit path (a library gave up, \
                    or the display connection closed). Not necessarily a crash.\n";
        }
        Ending::WithMachine => {
            out += "Was still running when the computer shut down, restarted or lost \
                    power. Not counted as a Sona crash.\n";
        }
        Ending::Unknown => {
            // What is known, and no more: the cause is exactly what was not recorded.
            out += if cfg!(windows) {
                "Ended without a clean exit, and no cause was recorded. Possible: it was \
                 closed from outside (Task Manager, an installer), stopped in a way no \
                 handler sees (a fail-fast such as Rust's abort, 0xC0000409), or the \
                 computer lost power.\n"
            } else {
                "Ended without a clean exit, and no cause was recorded. Possible: the \
                 display or session went away (a logout), it was killed (kill -9, the \
                 out-of-memory killer), it overflowed its stack where no handler could \
                 run, or the computer lost power.\n"
            };
        }
    }
    let ran = ended.saturating_sub(started);
    out += &if crash_at != 0 {
        format!("  ran {} (started {})\n", span(ran), date(started))
    } else {
        format!(
            "  ran at least {} (started {}, last sign of life {})\n",
            span(ran),
            date(started),
            date(last_seen)
        )
    };
    out += &steps_text(&steps, started);
    let noted = p.noted();
    if !noted.is_empty() {
        out += &format!(
            "  loaded audio add-ons known to inject into apps: {}\n",
            noted.join(", ")
        );
    }
    out
}

pub(super) fn steps_text(steps: &[(u64, String)], started: u64) -> String {
    if steps.is_empty() {
        return String::new();
    }
    // Before the run's page exists there is no start time; count from the first step.
    let base = if started == 0 { steps[0].0 } else { started };
    let mut out = String::from("  last steps, oldest first (time since start):\n");
    for (at, step) in steps {
        let t = at.saturating_sub(base);
        out += &format!(
            "    +{:02}:{:02}:{:02} {step}\n",
            t / 3600,
            t / 60 % 60,
            t % 60
        );
    }
    out
}

pub(super) fn header(at: u64, version: &str) -> String {
    let version = if version.is_empty() { "?" } else { version };
    format!(
        "== {} · Sona {version} · {} {}\n",
        date(at),
        std::env::consts::OS,
        std::env::consts::ARCH
    )
}

fn place(module: &str, offset: u64) -> String {
    if module.is_empty() {
        format!("{offset:#x} (no module)")
    } else {
        format!("{module}+{offset:#x}")
    }
}

pub(super) fn exception_text(code: u64, detail: u64, fault: u64) -> String {
    let name = match code as u32 {
        0xC000_0005 => "access violation",
        0xC000_0006 => "in-page error (the file behind mapped memory could not be read)",
        0xC000_0374 => "heap corruption",
        0xC000_00FD => "stack overflow",
        0xC000_001D => "illegal instruction",
        0xC000_0096 => "privileged instruction",
        0xC000_0094 => "integer division by zero",
        0xC000_0095 => "integer overflow",
        0xC000_0409 => "fail-fast",
        0xC000_0602 => "fail-fast",
        0xC000_0420 => "assertion failure",
        0xC000_0008 => "invalid handle",
        0x8000_0003 => "breakpoint",
        0xE06D_7363 => "unhandled C++ exception",
        _ => "exception",
    };
    let mut s = format!("exception {:#010X} ({name}", code as u32);
    if detail != 0 {
        let access = match detail - 1 {
            0 => "reading",
            1 => "writing",
            8 => "executing",
            _ => "accessing",
        };
        s += &format!(": {access} address {fault:#x}");
    }
    s + ")"
}

pub(super) fn signal_name(sig: u64) -> &'static str {
    match sig {
        1 => "SIGHUP",
        2 => "SIGINT",
        4 => "SIGILL",
        6 => "SIGABRT",
        7 => "SIGBUS",
        8 => "SIGFPE",
        11 => "SIGSEGV",
        15 => "SIGTERM",
        _ => "a signal",
    }
}

/// `code` is the signal's `si_code`: positive when the kernel raised it for a fault,
/// which is the only case where the fault address means anything.
fn signal_text(sig: u64, code: i64, fault: u64) -> String {
    let what = match sig {
        11 => "invalid memory access",
        7 => "bus error",
        4 => "illegal instruction",
        8 => "arithmetic error",
        6 => "abort",
        _ => "fatal signal",
    };
    let mut s = format!("signal {sig} {} ({what}", signal_name(sig));
    if (sig == 11 || sig == 7) && code > 0 {
        s += &format!(" at address {fault:#x}");
    }
    s + ")"
}

/// "2026-12-05 03:14:07 UTC". UTC because the record may be read on another machine,
/// and a date library for one line would be silly.
pub(super) fn date(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    // Howard Hinnant's days-from-civil, inverted.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02} UTC",
        rem / 3600,
        rem / 60 % 60,
        rem % 60
    )
}

/// "2h 05m 09s" / "4m 02s" / "9s".
pub(super) fn span(secs: u64) -> String {
    let (h, m, s) = (secs / 3600, secs / 60 % 60, secs % 60);
    if h > 0 {
        format!("{h}h {m:02}m {s:02}s")
    } else if m > 0 {
        format!("{m}m {s:02}s")
    } else {
        format!("{s}s")
    }
}

/// A panic's source location, cut down to the source tree: the absolute part of the
/// path is where the code was *built*, and for a dependency it holds the builder's home
/// folder.
pub(super) fn trim_path(file: &str) -> String {
    let unified = file.replace('\\', "/");
    for marker in ["/registry/src/", "/git/checkouts/"] {
        if let Some(i) = unified.find(marker) {
            let rest = &unified[i + marker.len()..];
            // Skip the index directory: `index.crates.io-…/crate-1.2.3/src/…`.
            return rest.split_once('/').map_or(rest, |(_, r)| r).to_string();
        }
    }
    if let Some(i) = unified.find("/rustc/") {
        let rest = &unified[i + "/rustc/".len()..];
        return rest.split_once('/').map_or(rest, |(_, r)| r).to_string();
    }
    if unified.starts_with('/') || unified.as_bytes().get(1) == Some(&b':') {
        // Absolute and none of the above: keep the last three components.
        let parts: Vec<&str> = unified.rsplit('/').take(3).collect();
        return parts.into_iter().rev().collect::<Vec<_>>().join("/");
    }
    unified
}

/// The part of a panic message that can go in a record.
///
/// A message from a literal (`panic!("…")`, `.expect("…")`'s own text, std's fixed
/// messages) is compiled into the binary and kept whole. A formatted one is cut at the
/// first `": "`, backtick or quote: that is where values go — `expect` appends the error
/// after `": "`, and std puts a string it was slicing in backticks — and a value is
/// exactly what could be someone's name or a message.
pub(super) fn panic_message(literal: Option<&str>, formatted: Option<&str>) -> String {
    let text = match (literal, formatted) {
        (Some(l), _) => l.to_string(),
        (None, Some(f)) => {
            let cut = [": ", "`", "'", "\""]
                .iter()
                .filter_map(|m| f.find(m))
                .min()
                .unwrap_or(f.len());
            let kept = f[..cut].trim_end();
            if cut < f.len() {
                format!("{kept} …")
            } else {
                kept.to_string()
            }
        }
        (None, None) => "(no message)".to_string(),
    };
    let mut out: String = text.chars().filter(|c| !c.is_control()).take(200).collect();
    if out.is_empty() {
        out = "(no message)".into();
    }
    out
}

/// The notice for an abnormal end: kept until the UI has shown it once.
pub(super) fn set_unseen(dir: &Path, line: &str) {
    let _ = crate::privfile::write_private(&dir.join(UNSEEN), line.as_bytes());
}

pub(super) fn take_unseen(dir: &Path) -> Option<String> {
    let path = dir.join(UNSEEN);
    let line = std::fs::read_to_string(&path).ok()?;
    let _ = std::fs::remove_file(&path);
    (!line.trim().is_empty()).then(|| line.trim().to_string())
}
