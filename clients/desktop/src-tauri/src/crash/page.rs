//! The run's page: one fixed-size block of memory that is also the sentinel file.
//!
//! Everything a crash record needs from the dying process lives here, and the page is a
//! shared mapping of `sona-running` in the data directory. A write to it is a plain store
//! into memory, which is what makes it usable where nothing else is:
//!
//! * a breadcrumb costs an index bump and a few stores — no system call, no lock;
//! * a crash handler can fill in its record without allocating, formatting or calling
//!   into the operating system to write a file;
//! * and the operating system keeps the stores after the process is gone, however it
//!   went. A mapped file's dirty pages belong to the file, not to the process: they are
//!   written back after a fail-fast, an `abort`, a `kill -9` or a Task Manager "End
//!   task" exactly as after a clean exit. Only losing power before write-back loses them.
//!
//! Every field is an atomic, so the page can be shared between threads, read by a
//! handler on whichever thread crashed, and copied byte for byte into a fresh `Page` at
//! the next start to be read back. Strings are fixed-width, NUL-terminated, packed eight
//! bytes to a word.
//!
//! Until the data directory is known the same layout lives in a static instead; the
//! steps taken before then are copied over when the file is mapped.

use std::sync::atomic::{AtomicPtr, AtomicU64, Ordering};

/// The file is one page; the layout must fit in it.
pub(super) const PAGE_BYTES: usize = 4096;
/// "SONARUN" and a layout version. A page from a build with a different layout reads as
/// nothing at all rather than as garbage.
pub(super) const MAGIC: u64 = u64::from_le_bytes(*b"SONARUN1");

/// `state`: the run is live, or it went through its own quit path.
pub(super) const RUNNING: u64 = 1;
pub(super) const CLEAN: u64 = 2;

/// `fatal.kind`.
pub(super) const KIND_EXCEPTION: u64 = 1;
pub(super) const KIND_SIGNAL: u64 = 2;
pub(super) const KIND_PANIC: u64 = 3;

pub(super) const CRUMBS: usize = 16;
pub(super) const NOTED: usize = 8;
pub(super) const FRAMES: usize = 16;

/// A fixed-width string of `W` words (`8 * W - 1` bytes and a NUL).
#[repr(C)]
pub(super) struct Text<const W: usize>([AtomicU64; W]);

impl<const W: usize> Text<W> {
    pub(super) const fn new() -> Self {
        Text([const { AtomicU64::new(0) }; W])
    }

    /// Store `bytes`, cut to fit. No allocation and no locks: callable from a crash
    /// handler.
    pub(super) fn set(&self, bytes: &[u8]) {
        let n = bytes.len().min(W * 8 - 1);
        for (w, word) in self.0.iter().enumerate() {
            let mut b = [0u8; 8];
            for (j, out) in b.iter_mut().enumerate() {
                let k = w * 8 + j;
                if k < n {
                    *out = bytes[k];
                }
            }
            word.store(u64::from_le_bytes(b), Ordering::Relaxed);
        }
    }

    /// Copy into `out` without allocating; returns the length. For handlers.
    pub(super) fn copy_to(&self, out: &mut [u8]) -> usize {
        let mut n = 0;
        for word in &self.0 {
            for b in word.load(Ordering::Relaxed).to_le_bytes() {
                if b == 0 || n == out.len() {
                    return n;
                }
                out[n] = b;
                n += 1;
            }
        }
        n
    }

    pub(super) fn get(&self) -> String {
        let mut buf = [0u8; 256];
        let n = self.copy_to(&mut buf[..(W * 8).min(256)]);
        String::from_utf8_lossy(&buf[..n]).into_owned()
    }

    fn copy_from(&self, other: &Text<W>) {
        for (a, b) in self.0.iter().zip(&other.0) {
            a.store(b.load(Ordering::Relaxed), Ordering::Relaxed);
        }
    }
}

/// One breadcrumb: its sequence number (0 while being written), when, and the step.
#[repr(C)]
pub(super) struct Slot {
    pub(super) seq: AtomicU64,
    pub(super) at: AtomicU64,
    pub(super) text: Text<7>,
}

#[repr(C)]
pub(super) struct Frame {
    pub(super) module: Text<5>,
    pub(super) offset: AtomicU64,
}

impl Slot {
    const fn new() -> Slot {
        Slot {
            seq: AtomicU64::new(0),
            at: AtomicU64::new(0),
            text: Text::new(),
        }
    }
}

impl Frame {
    const fn new() -> Frame {
        Frame {
            module: Text::new(),
            offset: AtomicU64::new(0),
        }
    }
}

/// What a handler saw. `stage` says how far it got: 1 once the code, address, thread and
/// time are in, 2 with the module, 3 while walking the stack, 4 once that is done. A
/// handler that faults half-way leaves what it had already written.
#[repr(C)]
pub(super) struct Fatal {
    pub(super) stage: AtomicU64,
    pub(super) kind: AtomicU64,
    /// Exception code, or signal number.
    pub(super) code: AtomicU64,
    /// Access violation: 1 + the access kind (0 read, 1 write, 8 execute). Signal: the
    /// `si_code`, as stored bits of an `i64`.
    pub(super) detail: AtomicU64,
    pub(super) thread: AtomicU64,
    pub(super) at: AtomicU64,
    /// Where it happened: the exception address, or the faulting program counter.
    pub(super) addr: AtomicU64,
    /// The data address an access violation or a SIGSEGV/SIGBUS was about.
    pub(super) fault: AtomicU64,
    pub(super) module: Text<5>,
    pub(super) offset: AtomicU64,
    pub(super) frames: AtomicU64,
    pub(super) frame: [Frame; FRAMES],
    /// A main-thread panic: `file:line:col`.
    pub(super) panic_at: Text<16>,
}

#[repr(C)]
pub(super) struct Page {
    /// Written last when a run starts, so a page torn by power loss reads as nothing.
    pub(super) magic: AtomicU64,
    pub(super) pid: AtomicU64,
    pub(super) started: AtomicU64,
    /// Refreshed once a minute: the last time the run was known to be alive.
    pub(super) alive: AtomicU64,
    /// Which boot of the machine this run belongs to (see `sentinel::boot_marker`).
    pub(super) boot: AtomicU64,
    pub(super) state: AtomicU64,
    /// A signal that asked the process to end (SIGTERM, SIGHUP, SIGINT).
    pub(super) signal: AtomicU64,
    /// `exit()` ran while the run was still marked live: something ended the process
    /// without going through the app's own quit path.
    pub(super) exited: AtomicU64,
    pub(super) version: Text<3>,
    pub(super) next: AtomicU64,
    pub(super) crumbs: [Slot; CRUMBS],
    /// Loaded modules from audio add-ons known to inject themselves into applications.
    pub(super) noted: [Text<5>; NOTED],
    pub(super) fatal: Fatal,
}

const _: () = assert!(std::mem::size_of::<Page>() <= PAGE_BYTES);

impl Page {
    pub(super) const fn new() -> Page {
        Page {
            magic: AtomicU64::new(0),
            pid: AtomicU64::new(0),
            started: AtomicU64::new(0),
            alive: AtomicU64::new(0),
            boot: AtomicU64::new(0),
            state: AtomicU64::new(0),
            signal: AtomicU64::new(0),
            exited: AtomicU64::new(0),
            version: Text::new(),
            next: AtomicU64::new(0),
            crumbs: [const { Slot::new() }; CRUMBS],
            noted: [const { Text::new() }; NOTED],
            fatal: Fatal {
                stage: AtomicU64::new(0),
                kind: AtomicU64::new(0),
                code: AtomicU64::new(0),
                detail: AtomicU64::new(0),
                thread: AtomicU64::new(0),
                at: AtomicU64::new(0),
                addr: AtomicU64::new(0),
                fault: AtomicU64::new(0),
                module: Text::new(),
                offset: AtomicU64::new(0),
                frames: AtomicU64::new(0),
                frame: [const { Frame::new() }; FRAMES],
                panic_at: Text::new(),
            },
        }
    }

    /// The last `n` breadcrumbs, oldest first.
    pub(super) fn steps(&self, n: usize) -> Vec<(u64, String)> {
        let mut all: Vec<(u64, u64, String)> = self
            .crumbs
            .iter()
            .filter_map(|s| {
                let seq = s.seq.load(Ordering::Acquire);
                (seq != 0).then(|| (seq, s.at.load(Ordering::Relaxed), s.text.get()))
            })
            .collect();
        all.sort_by_key(|(seq, _, _)| *seq);
        let skip = all.len().saturating_sub(n);
        all.into_iter()
            .skip(skip)
            .map(|(_, at, t)| (at, t))
            .collect()
    }

    pub(super) fn noted(&self) -> Vec<String> {
        self.noted
            .iter()
            .map(Text::get)
            .filter(|s| !s.is_empty())
            .collect()
    }

    #[cfg_attr(not(windows), allow(dead_code))] // only Windows has a census of them
    pub(super) fn set_noted(&self, names: &[String]) {
        for (i, slot) in self.noted.iter().enumerate() {
            slot.set(names.get(i).map_or(&b""[..], |s| s.as_bytes()));
        }
    }

    /// A page as it was left in a file: `bytes` copied into a fresh `Page`. `None` if
    /// it is short or from another layout.
    pub(super) fn from_bytes(bytes: &[u8]) -> Option<Box<Page>> {
        let size = std::mem::size_of::<Page>();
        if bytes.len() < size {
            return None;
        }
        let raw = Box::into_raw(Box::new(Page::new()));
        // SAFETY: `raw` is a fresh, exclusively owned allocation of `size` bytes, and
        // every bit pattern is a valid `Page` — it is nothing but integers.
        let page = unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), raw.cast::<u8>(), size);
            Box::from_raw(raw)
        };
        (page.magic.load(Ordering::Relaxed) == MAGIC).then_some(page)
    }
}

static FALLBACK: Page = Page::new();
static CURRENT: AtomicPtr<Page> = AtomicPtr::new(std::ptr::null_mut());

/// This run's page: the mapped sentinel once there is one, a static before.
pub(super) fn current() -> &'static Page {
    let p = CURRENT.load(Ordering::Acquire);
    if p.is_null() {
        &FALLBACK
    } else {
        // SAFETY: only `publish` stores here, with a mapping that is never unmapped.
        unsafe { &*p }
    }
}

/// The mapped page, once there is one.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(super) fn mapped() -> Option<*mut Page> {
    let p = CURRENT.load(Ordering::Acquire);
    (!p.is_null()).then_some(p)
}

/// Make `mapped` this run's page, bringing along the steps taken before it existed.
///
/// SAFETY: `mapped` points to a `Page`-sized, writable mapping that stays mapped for
/// the rest of the process.
pub(super) unsafe fn publish(mapped: *mut Page) {
    let page = &*mapped;
    for (to, from) in page.crumbs.iter().zip(&FALLBACK.crumbs) {
        to.at
            .store(from.at.load(Ordering::Relaxed), Ordering::Relaxed);
        to.text.copy_from(&from.text);
        to.seq
            .store(from.seq.load(Ordering::Relaxed), Ordering::Relaxed);
    }
    page.next
        .store(FALLBACK.next.load(Ordering::Relaxed), Ordering::Relaxed);
    CURRENT.store(mapped, Ordering::Release);
}

/// Record a step. See [`crate::crumb!`].
pub(crate) fn crumb(step: &'static str) {
    let page = current();
    let n = page.next.fetch_add(1, Ordering::Relaxed);
    let slot = &page.crumbs[(n % CRUMBS as u64) as usize];
    slot.seq.store(0, Ordering::Relaxed);
    slot.text.set(step.as_bytes());
    slot.at.store(super::now_secs(), Ordering::Relaxed);
    slot.seq.store(n + 1, Ordering::Release);
}
