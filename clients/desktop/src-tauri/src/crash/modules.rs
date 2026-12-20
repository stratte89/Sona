//! Which module an address is in, answerable from inside a crash handler.
//!
//! Asking the operating system at crash time is what is not safe: on Windows the
//! loader's own answers (`GetModuleHandleEx`, `GetModuleFileName`) take the loader lock,
//! which the crashing thread may be waiting behind — a crash handler that deadlocks
//! keeps Windows Error Reporting from ever seeing the crash. On Linux `dladdr` takes the
//! dynamic linker's lock and is not async-signal-safe. So the list of loaded modules is
//! taken ahead of time, in ordinary code ([`super::census`]), into a fixed table that a
//! handler only reads. A module loaded since the last census is not in it; Windows has a
//! lock-free second answer for those (see `windows::locate`).
//!
//! Also here: which loaded modules belong to audio add-ons that inject themselves into
//! every process that plays sound, so a crash record can say they were there.

use std::sync::atomic::{AtomicUsize, Ordering};

use super::page::Text;

const MAX: usize = 512;

struct Entry {
    start: AtomicUsize,
    end: AtomicUsize,
    name: Text<5>,
}

static TABLE: [Entry; MAX] = [const {
    Entry {
        start: AtomicUsize::new(0),
        end: AtomicUsize::new(0),
        name: Text::new(),
    }
}; MAX];
static COUNT: AtomicUsize = AtomicUsize::new(0);

/// Replace the table with `(start, end, file name)` for each loaded module.
///
/// A reader racing a rewrite can see a name against the wrong range for an instant;
/// the census runs at a handful of moments in a run, so that is accepted rather than
/// locked against (a handler cannot take a lock).
pub(super) fn replace(all: &[(usize, usize, String)]) {
    // Writers take turns (a census can run on the audio and share threads at once);
    // readers — the handlers — never lock.
    static WRITING: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _turn = WRITING.lock().unwrap_or_else(|p| p.into_inner());
    let n = all.len().min(MAX);
    for (slot, (start, end, name)) in TABLE.iter().zip(all) {
        slot.start.store(*start, Ordering::Relaxed);
        slot.end.store(*end, Ordering::Relaxed);
        slot.name.set(name.as_bytes());
    }
    COUNT.store(n, Ordering::Release);
}

/// The module holding `addr`: its file name copied into `name` (returns the length)
/// and its start address. No allocation, no locks.
pub(super) fn find(addr: usize, name: &mut [u8]) -> Option<(usize, usize)> {
    let n = COUNT.load(Ordering::Acquire).min(MAX);
    for e in &TABLE[..n] {
        let start = e.start.load(Ordering::Relaxed);
        if addr >= start && addr < e.end.load(Ordering::Relaxed) {
            return Some((e.name.copy_to(name), start));
        }
    }
    None
}

/// The last path component, either separator.
pub(super) fn file_name(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap_or(path)
}

/// Modules of audio enhancement software (A-Volute: Nahimic, ASUS Sonic Studio / Sonic
/// Radar) that load themselves into any process using Windows audio, and that other
/// applications have tied to memory corruption in their processes: Firefox blocks them
/// (bugs 1540883, 1804023, 1233556, 1360029), OBS lists them as known conflicts
/// (obs-studio#7487). The names are the ones Firefox's blocklist carries.
#[cfg_attr(not(windows), allow(dead_code))]
const KNOWN: &[&str] = &[
    "audiodevprops2.dll",
    "ss3devprops.dll",
    "nahimicosd.dll",
    "nahimic2devprops.dll",
    "nahimic2osd.dll",
    "nahimicmsidevprops.dll",
    "nahimicmsiosd.dll",
    "nahimicvrdevprops.dll",
];
/// And anything else loaded from the vendor's folders (`C:\ProgramData\A-Volute\…`),
/// whatever it is called in a given version.
#[cfg_attr(not(windows), allow(dead_code))]
const VENDOR_DIRS: &[&str] = &["\\a-volute\\", "\\nahimic", "/a-volute/"];

/// Is this module one to mention in a crash record? Matched on the file name and the
/// folder it came from; only the file name is ever recorded.
#[cfg_attr(not(windows), allow(dead_code))]
pub(super) fn of_interest(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    KNOWN.contains(&file_name(&lower)) || VENDOR_DIRS.iter().any(|d| lower.contains(d))
}
