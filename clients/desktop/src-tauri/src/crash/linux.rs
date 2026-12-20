//! Linux: fatal-signal handlers, marks for the signals that ask a process to end, an
//! `atexit` mark, and the module census.
//!
//! **Fatal signals** (SIGSEGV, SIGBUS, SIGILL, SIGFPE, SIGABRT) write the same record the
//! Windows handlers do, then hand the signal on. What is already installed when ours
//! go in, at the top of `run()`: Rust's own SIGSEGV/SIGBUS handler (stack-overflow
//! detection), nothing for the rest. Ours keep the previous action and pass the signal
//! to it afterwards, so it runs exactly as it would have: Rust's handler (which reports
//! a stack overflow, or puts the default action back), or the default, which ends the
//! process with the signal it would have died of anyway.
//!
//! Later, WebKitGTK's JavaScriptCore puts SIGSEGV and SIGBUS handlers of its own in
//! front of ours — in the app's process, not just the web content's: it happens once the
//! UI process gets a script result back, and wry's `eval` (how Tauri delivers events to
//! the page) takes one back every time. Seen with WebKitGTK
//! 2.52 in a probe process: creating a webview adds SIGUSR1 to the caught signals, the
//! first script result adds SIGSEGV, SIGBUS and SIGXCPU. JavaScriptCore keeps the action
//! it replaced and passes on any fault that is not its own, so ours still runs: in the
//! probe, a handler installed before WebKit was reached by a read of address 0 made
//! after a script result, and the process died of SIGSEGV.
//!
//! **Stack overflow: mostly not seen.** Ours ask for the alternate signal stack Rust
//! sets up for its threads (`SA_ONSTACK`), so in the first moments of a run, before the
//! webview is up, an overflow on such a thread still reaches our handler and Rust's.
//! JavaScriptCore's handler, in front from about a second after start, is installed
//! without `SA_ONSTACK` (checked on 2.52: `SA_SIGINFO` only), so from then on an
//! overflow ends the process before any handler runs — exactly as before crash capture
//! existed. That leaves an end with no recorded cause: recorded, no notice.
//!
//! What the handlers do is async-signal-safe: stores into the mapped page, `getpid`,
//! `gettid`, `clock_gettime`, `sigaction`, `raise`.
//!
//! **A fatal signal that was sent is not a fault.** `kill -SEGV` from another process
//! (`si_code` ≤ 0, a sender that is not us) records no crash and no address — that
//! field would hold the sender's pid and uid. It is passed on as before: Rust's handler
//! lets the process survive it, and then nothing is left behind; if the default action
//! ends the process, the page says it was ended by a signal another process sent. A
//! signal the process raises on itself (`abort`) is still a crash.
//!
//! **SIGTERM, SIGHUP, SIGINT** are passed on as before; if the default action ends the
//! process, the page says which signal it was — how a logout, a shutdown, a `kill` or a
//! Ctrl-C reads as what it is at the next start rather than as a crash. One the process
//! was started ignoring (`nohup`) is left alone.
//!
//! **SIGBUS on the page itself** is the page's file failing to take a write (a full
//! disk); see `sentinel::lost_backing`, which turns it back into plain memory.
//!
//! **`atexit`** marks a process that called `exit()` without going through the app's
//! own quit path: a main-thread panic unwinding out of `main`, or a library giving up.

use std::sync::atomic::Ordering;

use libc::{c_int, c_void, siginfo_t};

use super::page::{self, KIND_SIGNAL, RUNNING};

const FATAL: [c_int; 5] = [
    libc::SIGSEGV,
    libc::SIGBUS,
    libc::SIGILL,
    libc::SIGFPE,
    libc::SIGABRT,
];
const ASKED: [c_int; 3] = [libc::SIGTERM, libc::SIGHUP, libc::SIGINT];

type Handler = extern "C" fn(c_int, *mut siginfo_t, *mut c_void);

/// The action each signal had before ours, indexed by signal number. Written by the
/// same `sigaction` call that installs ours, read only by the handlers.
struct Previous(std::cell::UnsafeCell<[libc::sigaction; 32]>);
// SAFETY: written once per signal at install (before that signal's handler can run),
// read-only afterwards.
unsafe impl Sync for Previous {}
// SAFETY: `sigaction` is plain data; all zeroes is SIG_DFL with no flags.
static PREVIOUS: Previous = Previous(std::cell::UnsafeCell::new(unsafe { std::mem::zeroed() }));

pub(super) fn install() {
    // SAFETY: installing handlers with valid `sigaction`s; `PREVIOUS` receives the old
    // ones before any of ours can run for that signal.
    unsafe {
        for (signals, handler, asked) in [
            (&FATAL[..], on_fatal as Handler, false),
            (&ASKED[..], on_asked as Handler, true),
        ] {
            for &sig in signals {
                let old = &mut (*PREVIOUS.0.get())[sig as usize];
                // A signal the process was started ignoring (`nohup` and SIGHUP) stays
                // ignored: a handler would interrupt system calls with it and stop
                // children from inheriting the ignore.
                libc::sigaction(sig, std::ptr::null(), old);
                if asked && old.sa_sigaction == libc::SIG_IGN {
                    continue;
                }
                let mut action: libc::sigaction = std::mem::zeroed();
                action.sa_sigaction = handler as usize;
                action.sa_flags = libc::SA_SIGINFO | libc::SA_ONSTACK | libc::SA_RESTART;
                libc::sigemptyset(&mut action.sa_mask);
                libc::sigaction(sig, &action, old);
            }
        }
        libc::atexit(on_exit);
    }
}

/// Is the page this process's own? A child forked from the app shares the mapping until
/// it execs, and a signal it gets in between must not be written into the parent's run.
fn ours(page: &page::Page) -> bool {
    let pid = page.pid.load(Ordering::Relaxed);
    // SAFETY: getpid cannot fail and is async-signal-safe.
    pid == 0 || pid == unsafe { libc::getpid() } as u64
}

extern "C" fn on_fatal(sig: c_int, info: *mut siginfo_t, ctx: *mut c_void) {
    // The page's own file could not take a write (the disk is full): not a crash of the
    // app, and recording one would only fault again on the same page.
    // SAFETY: the kernel hands a valid siginfo to an SA_SIGINFO handler.
    if sig == libc::SIGBUS
        && !info.is_null()
        && unsafe { super::sentinel::lost_backing((*info).si_addr() as usize) }
    {
        return;
    }
    // SAFETY: the kernel hands a valid siginfo and ucontext to an SA_SIGINFO handler.
    if unsafe { sent_by_another(info) } {
        // `kill -SEGV`: no fault, so no crash to record. If the default action then ends
        // the process, `pass_on` marks it as ended by a signal that was sent; if what
        // was there before lets it carry on (Rust's handler does), nothing is left
        // behind for a later clean exit to turn into a crash.
        // SAFETY: as above.
        unsafe { pass_on(sig, info, ctx, true) };
        return;
    }
    let page = page::current();
    // An abort straight after a main-thread panic is the toolkit giving up on a panic it
    // cannot unwind through: the panic is the cause worth keeping.
    let after_panic =
        sig == libc::SIGABRT && page.fatal.kind.load(Ordering::Relaxed) == page::KIND_PANIC;
    if ours(page) && !after_panic && super::claim_fatal() {
        // SAFETY: as above.
        unsafe { record(sig, info, ctx) };
    }
    // SAFETY: as above.
    unsafe { pass_on(sig, info, ctx, true) };
}

/// Was this signal sent by another process, rather than raised by the kernel for a
/// fault (`si_code` > 0, SI_KERNEL included) or by this process on itself (`abort`,
/// `raise`: the sender is us)?
unsafe fn sent_by_another(info: *mut siginfo_t) -> bool {
    !info.is_null() && (*info).si_code <= 0 && (*info).si_pid() != libc::getpid()
}

extern "C" fn on_asked(sig: c_int, info: *mut siginfo_t, ctx: *mut c_void) {
    // SAFETY: the kernel hands a valid siginfo and ucontext to an SA_SIGINFO handler.
    unsafe { pass_on(sig, info, ctx, false) };
}

extern "C" fn on_exit() {
    let page = page::current();
    if ours(page) && page.state.load(Ordering::Relaxed) == RUNNING {
        page.exited.store(1, Ordering::Relaxed);
    }
}

unsafe fn record(sig: c_int, info: *mut siginfo_t, ctx: *mut c_void) {
    let f = &page::current().fatal;
    f.kind.store(KIND_SIGNAL, Ordering::Relaxed);
    f.code.store(sig as u64, Ordering::Relaxed);
    if !info.is_null() {
        f.detail
            .store((*info).si_code as i64 as u64, Ordering::Relaxed);
        // Only a fault the kernel raised has an address; for a raised signal the same
        // field holds the sender's pid and uid.
        if (*info).si_code > 0 {
            f.fault.store((*info).si_addr() as u64, Ordering::Relaxed);
        }
    }
    let pc = program_counter(ctx);
    f.addr.store(pc as u64, Ordering::Relaxed);
    f.thread
        .store(libc::syscall(libc::SYS_gettid) as u64, Ordering::Relaxed);
    let mut now: libc::timespec = std::mem::zeroed();
    libc::clock_gettime(libc::CLOCK_REALTIME, &mut now);
    f.at.store(now.tv_sec as u64, Ordering::Relaxed);
    f.stage.store(1, Ordering::Release);
    let mut name = [0u8; 40];
    match super::modules::find(pc, &mut name) {
        Some((len, start)) => {
            f.module.set(&name[..len]);
            f.offset.store((pc - start) as u64, Ordering::Relaxed);
        }
        None => f.offset.store(pc as u64, Ordering::Relaxed),
    }
    f.stage.store(2, Ordering::Release);
}

unsafe fn program_counter(ctx: *mut c_void) -> usize {
    if ctx.is_null() {
        return 0;
    }
    let uc = &*(ctx as *const libc::ucontext_t);
    #[cfg(target_arch = "x86_64")]
    {
        uc.uc_mcontext.gregs[libc::REG_RIP as usize] as usize
    }
    #[cfg(target_arch = "aarch64")]
    {
        uc.uc_mcontext.pc as usize
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        let _ = uc;
        0
    }
}

/// Do what was there before us. For the default action: put it back and raise the
/// signal again. It is blocked while this handler runs, so it waits, and is delivered —
/// with the default action — as the handler returns. That is needed for a signal that
/// was sent rather than caused by an instruction (a `kill`, `abort`, or a terminal's
/// Ctrl-C, whose `si_code` is SI_KERNEL), which returning would otherwise swallow; for a
/// fault it only gets there before the instruction faults again.
unsafe fn pass_on(sig: c_int, info: *mut siginfo_t, ctx: *mut c_void, fatal: bool) {
    let previous = &(*PREVIOUS.0.get())[sig as usize];
    let handler = previous.sa_sigaction;
    if handler == libc::SIG_IGN && !fatal {
        return;
    }
    if handler == libc::SIG_DFL || handler == libc::SIG_IGN {
        // An ignored fault would come straight back here forever; die of it instead.
        let mut dfl: libc::sigaction = std::mem::zeroed();
        dfl.sa_sigaction = libc::SIG_DFL;
        libc::sigemptyset(&mut dfl.sa_mask);
        libc::sigaction(sig, &dfl, std::ptr::null_mut());
        // Marked only here, where the signal is certain to end the process: what it ended
        // with, if no crash was recorded (a signal that asks a process to end, or one
        // another process sent).
        let page = page::current();
        if ours(page) && page.state.load(Ordering::Relaxed) == RUNNING {
            page.signal.store(sig as u64, Ordering::Relaxed);
        }
        libc::raise(sig);
        return;
    }
    if previous.sa_flags & libc::SA_SIGINFO != 0 {
        let f: extern "C" fn(c_int, *mut siginfo_t, *mut c_void) = std::mem::transmute(handler);
        f(sig, info, ctx);
    } else {
        let f: extern "C" fn(c_int) = std::mem::transmute(handler);
        f(sig);
    }
}

/// Every loaded object's address range and file name, into the lookup table.
pub(super) fn census() {
    let mut all: Vec<(usize, usize, String)> = Vec::new();
    unsafe extern "C" fn each(
        info: *mut libc::dl_phdr_info,
        _size: usize,
        data: *mut c_void,
    ) -> c_int {
        let all = &mut *(data as *mut Vec<(usize, usize, String)>);
        let info = &*info;
        let base = info.dlpi_addr as usize;
        let (mut lo, mut hi) = (usize::MAX, 0usize);
        for i in 0..info.dlpi_phnum as usize {
            let ph = &*info.dlpi_phdr.add(i);
            if ph.p_type == libc::PT_LOAD {
                lo = lo.min(base + ph.p_vaddr as usize);
                hi = hi.max(base + (ph.p_vaddr + ph.p_memsz) as usize);
            }
        }
        if lo < hi {
            let path = if info.dlpi_name.is_null() {
                String::new()
            } else {
                std::ffi::CStr::from_ptr(info.dlpi_name)
                    .to_string_lossy()
                    .into_owned()
            };
            all.push((lo, hi, path));
        }
        0
    }
    // SAFETY: the callback only reads what the loader hands it and pushes to `all`.
    unsafe {
        libc::dl_iterate_phdr(Some(each), (&mut all as *mut Vec<_>).cast());
    }
    // The main program comes first with an empty name.
    let exe = std::env::current_exe()
        .ok()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
        .unwrap_or_else(|| "sona".into());
    for (_, _, path) in &mut all {
        *path = if path.is_empty() {
            exe.clone()
        } else {
            super::modules::file_name(path).to_string()
        };
    }
    super::modules::replace(&all);
}
