//! Windows: the exception handlers, and the module census.
//!
//! Two handlers, because neither sees everything:
//!
//! * **A vectored handler for heap corruption only.** When the heap manager finds itself
//!   corrupted (a double free, a write past a block) it raises `0xC0000374` in a way the
//!   unhandled-exception filter never sees — Crashpad, Mozilla and EmbarkStudios'
//!   `crash-handler` all add a vectored handler for exactly this code. But a vectored
//!   handler is called for *every* first-chance exception in the process, including the
//!   many that COM, RPC, WebView2 and `OutputDebugString` raise and handle as a matter of
//!   course, so it returns at once for any other code.
//! * **The unhandled-exception filter** for the ordinary fatal ones (access violation,
//!   illegal instruction, …), chained to whatever filter was there before. A stack
//!   overflow reaches it only if Windows can still dispatch the exception on what is
//!   left of the stack; that case has not been tested.
//!
//! Both write the record into the run's page and return "continue search", so Windows
//! Error Reporting and the Event Log see the crash exactly as they did before. Neither
//! sees a fail-fast (`0xC0000409`, which is also what Rust's `abort` is): no in-process
//! handler is called for one. The sentinel covers that.
//!
//! **What the handler may do.** It runs on a thread whose heap may be corrupt, possibly
//! holding the heap lock or the loader lock. So: no allocation, no locks, no formatting,
//! nothing that returns a `windows::core::Result` (building its error can call into
//! COM). It does stores into the mapped page and calls three things:
//!
//! * `GetCurrentThreadId` and `GetSystemTimeAsFileTime` — reads of per-thread and shared
//!   memory;
//! * `VirtualQuery`, for an address missing from the census table: a system call that
//!   takes no user-mode lock, and says whether the address is in a mapped image and
//!   where that image starts. The image's name then comes from its own export directory,
//!   read straight out of its mapped headers. Not `GetModuleHandleEx` /
//!   `GetModuleFileName`: both take the loader lock, and Firefox found the very injected
//!   module this is meant to spot (`NahimicOSD.dll`) hooking `GetModuleHandleExW`;
//! * for the stack, which is best-effort — the `at` line is the crash site and is what
//!   matters; the stack is a bonus — one of two walks (see [`stack`]), skipped for a
//!   stack overflow, where there is no stack to spare:
//!   - in the unhandled-exception filter, `RtlLookupFunctionEntry` and
//!     `RtlVirtualUnwind` from the exception's own `CONTEXT`. Neither allocates or takes
//!     the loader lock: the first reads the loader's table of function tables (the
//!     shared lock on dynamically registered tables is only taken for an address
//!     outside every loaded image, i.e. JIT code), the second is arithmetic on the
//!     image's unwind data and reads of the stack. More to the point, they are what the
//!     dispatcher has just run over these very frames, from this very `CONTEXT`, to
//!     reach the outermost frame whose filter calls this one — a walk known to have
//!     succeeded. Reads stay inside the thread's committed stack;
//!   - in the vectored handler, which runs before the dispatcher has walked anything,
//!     and as the fallback: `RtlCaptureStackBackTrace`, which walks from the handler
//!     itself and contains its own faults — on failure it returns no frames.
//!
//! Whichever handler runs first claims the record; anything after that — including an
//! exception raised by the handler itself — returns at once, so a fault in here cannot
//! loop, and the record keeps whatever stage it reached.

use std::ffi::c_void;
use std::sync::atomic::{AtomicUsize, Ordering};

use windows::Win32::System::Memory::{VirtualQuery, MEMORY_BASIC_INFORMATION, MEM_IMAGE};

use super::page::{self, Fatal, FRAMES, KIND_EXCEPTION};

const HEAP_CORRUPTION: u32 = 0xC000_0374;
const STACK_OVERFLOW: u32 = 0xC000_00FD;
const ACCESS_VIOLATION: u32 = 0xC000_0005;
const IN_PAGE_ERROR: u32 = 0xC000_0006;
const CONTINUE_SEARCH: i32 = 0;

#[repr(C)]
struct ExceptionRecord {
    code: u32,
    flags: u32,
    next: *const ExceptionRecord,
    address: *mut c_void,
    params: u32,
    info: [usize; 15],
}

#[repr(C)]
struct Pointers {
    record: *const ExceptionRecord,
    context: *const c_void,
}

type Filter = unsafe extern "system" fn(*const Pointers) -> i32;
type Vectored = unsafe extern "system" fn(*mut Pointers) -> i32;

// Declared here rather than taken from the `windows` crate, whose versions sit behind a
// feature (`Win32_System_Kernel`) nothing else in the build turns on.
#[link(name = "kernel32")]
extern "system" {
    fn AddVectoredExceptionHandler(first: u32, handler: Vectored) -> *mut c_void;
    fn SetUnhandledExceptionFilter(filter: Option<Filter>) -> Option<Filter>;
    fn GetCurrentThreadId() -> u32;
    fn GetSystemTimeAsFileTime(time: *mut u64);
    fn RtlCaptureStackBackTrace(
        skip: u32,
        count: u32,
        frames: *mut *mut c_void,
        hash: *mut u32,
    ) -> u16;
    #[cfg(target_arch = "x86_64")]
    fn RtlLookupFunctionEntry(pc: u64, image_base: *mut u64, history: *mut c_void)
        -> *const c_void;
    #[cfg(target_arch = "x86_64")]
    fn RtlVirtualUnwind(
        handler_type: u32,
        image_base: u64,
        pc: u64,
        function: *const c_void,
        context: *mut c_void,
        handler_data: *mut *mut c_void,
        establisher_frame: *mut u64,
        context_pointers: *mut c_void,
    ) -> *mut c_void;
}

static PREVIOUS: AtomicUsize = AtomicUsize::new(0);
/// Every call of the vectored handler, for the test that shows ordinary first-chance
/// exceptions go through it untouched.
#[cfg(test)]
pub(super) static SEEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub(super) fn install() {
    // SAFETY: both handlers are `extern "system"` functions with the signatures Windows
    // calls them with, and live for the life of the process.
    unsafe {
        AddVectoredExceptionHandler(1, vectored);
        let previous = SetUnhandledExceptionFilter(Some(filter));
        PREVIOUS.store(previous.map_or(0, |f| f as usize), Ordering::Relaxed);
    }
}

unsafe extern "system" fn vectored(info: *mut Pointers) -> i32 {
    #[cfg(test)]
    SEEN.fetch_add(1, Ordering::Relaxed);
    if info.is_null() || (*info).record.is_null() || (*(*info).record).code != HEAP_CORRUPTION {
        return CONTINUE_SEARCH;
    }
    // No context for the stack: the dispatcher has not walked these frames yet.
    record(&*(*info).record, std::ptr::null());
    CONTINUE_SEARCH
}

unsafe extern "system" fn filter(info: *const Pointers) -> i32 {
    if !info.is_null() && !(*info).record.is_null() {
        record(&*(*info).record, (*info).context);
    }
    let previous = PREVIOUS.load(Ordering::Relaxed);
    if previous != 0 && previous != filter as Filter as usize {
        let previous: Filter = std::mem::transmute::<usize, Filter>(previous);
        return previous(info);
    }
    CONTINUE_SEARCH
}

/// `context`: the exception's `CONTEXT`, when the dispatcher has already unwound the
/// stack from it (the unhandled-exception filter), or null.
unsafe fn record(rec: &ExceptionRecord, context: *const c_void) {
    if !super::claim_fatal() {
        return;
    }
    let f = &page::current().fatal;
    f.kind.store(KIND_EXCEPTION, Ordering::Relaxed);
    f.code.store(rec.code as u64, Ordering::Relaxed);
    f.addr.store(rec.address as u64, Ordering::Relaxed);
    if (rec.code == ACCESS_VIOLATION || rec.code == IN_PAGE_ERROR) && rec.params >= 2 {
        f.detail.store(rec.info[0] as u64 + 1, Ordering::Relaxed);
        f.fault.store(rec.info[1] as u64, Ordering::Relaxed);
    }
    f.thread
        .store(GetCurrentThreadId() as u64, Ordering::Relaxed);
    let mut filetime = 0u64;
    GetSystemTimeAsFileTime(&mut filetime);
    // 100 ns ticks since 1601.
    f.at.store(
        (filetime / 10_000_000).saturating_sub(11_644_473_600),
        Ordering::Relaxed,
    );
    f.stage.store(1, Ordering::Release);

    let mut name = [0u8; 40];
    let (len, offset) = locate(rec.address as usize, &mut name);
    f.module.set(&name[..len]);
    f.offset.store(offset, Ordering::Relaxed);
    f.stage.store(2, Ordering::Release);

    if rec.code != STACK_OVERFLOW {
        // 3 while walking, 4 once done: a record left at 3 says the walk itself faulted
        // (the handler then stopped where it was), as opposed to finishing with nothing.
        f.stage.store(3, Ordering::Release);
        stack(rec.address as usize, context, f);
        f.stage.store(4, Ordering::Release);
    }
}

/// The frames of the crashing thread, from the faulting one outwards, as far as can be
/// had safely: from the exception's `CONTEXT` when there is one, else (or if that gives
/// nothing) from here. A record with no stack is still a complete record.
unsafe fn stack(fault: usize, context: *const c_void, f: &Fatal) {
    #[cfg(target_arch = "x86_64")]
    if !context.is_null() && from_context(context, f) > 0 {
        return;
    }
    let _ = context;
    from_here(fault, f);
}

fn keep(f: &Fatal, kept: usize, addr: usize) {
    let mut name = [0u8; 40];
    // SAFETY: `locate` only reads memory it has checked is a mapped image.
    let (len, offset) = unsafe { locate(addr, &mut name) };
    f.frame[kept].module.set(&name[..len]);
    f.frame[kept].offset.store(offset, Ordering::Relaxed);
    f.frames.store(kept as u64 + 1, Ordering::Release);
}

/// Unwind from the exception's `CONTEXT`, as the dispatcher did to reach the filter
/// (see the module comment). Stops at the frame limit, at a zero return address, when
/// the stack pointer would leave the thread's committed stack, or if an unwind fails to
/// move it up. Returns the number of frames kept.
#[cfg(target_arch = "x86_64")]
unsafe fn from_context(context: *const c_void, f: &Fatal) -> usize {
    // x64 `CONTEXT`: 0x4d0 bytes, 16-aligned; Rsp at 0x98, Rip at 0xf8.
    const SIZE: usize = 0x4d0;
    const RSP: usize = 0x98;
    const RIP: usize = 0xf8;
    #[repr(C, align(16))]
    struct Context([u8; SIZE]);
    let mut ctx = Context([0; SIZE]);
    std::ptr::copy_nonoverlapping(context.cast::<u8>(), ctx.0.as_mut_ptr(), SIZE);
    let get = |c: &Context, at: usize| {
        std::ptr::read_unaligned(c.0.as_ptr().add(at).cast::<u64>()) as usize
    };
    // The committed stack, from the thread's own TEB: StackBase at gs:[8], StackLimit at
    // gs:[16]. Everything between is readable.
    let (base, limit): (usize, usize);
    std::arch::asm!(
        "mov {0}, gs:[0x08]",
        "mov {1}, gs:[0x10]",
        out(reg) base,
        out(reg) limit,
        options(nostack, readonly, preserves_flags)
    );
    let mut kept = 0;
    while kept < FRAMES {
        let (pc, sp) = (get(&ctx, RIP), get(&ctx, RSP));
        if pc == 0 || sp < limit || sp + 8 > base {
            break;
        }
        keep(f, kept, pc);
        kept += 1;
        let mut image = 0u64;
        let function = RtlLookupFunctionEntry(pc as u64, &mut image, std::ptr::null_mut());
        if function.is_null() {
            // A leaf function: it saved nothing, the return address is on top.
            let ret = std::ptr::read(sp as *const u64);
            std::ptr::write_unaligned(ctx.0.as_mut_ptr().add(RIP).cast::<u64>(), ret);
            std::ptr::write_unaligned(ctx.0.as_mut_ptr().add(RSP).cast::<u64>(), sp as u64 + 8);
        } else {
            let mut data = std::ptr::null_mut();
            let mut frame = 0u64;
            RtlVirtualUnwind(
                0, // UNW_FLAG_NHANDLER
                image,
                pc as u64,
                function,
                ctx.0.as_mut_ptr().cast(),
                &mut data,
                &mut frame,
                std::ptr::null_mut(),
            );
        }
        if get(&ctx, RSP) <= sp {
            break;
        }
    }
    kept
}

/// The stack walked from inside the handler, by `RtlCaptureStackBackTrace`.
///
/// It starts with the handler and the dispatcher; unwinding through
/// `KiUserExceptionDispatcher` lands on the faulting address itself, which is where the
/// kept part begins (it was, for an access violation and for heap corruption, on Server
/// 2022 and 2025). If it is not found, the whole trace is kept rather than nothing. It
/// can come back empty: it returns no frames when any step of its walk fails, as it did
/// once in the unhandled-exception filter on a Windows 10 22H2 guest (19045).
unsafe fn from_here(fault: usize, f: &Fatal) {
    let mut trace = [std::ptr::null_mut::<c_void>(); 48];
    let n = RtlCaptureStackBackTrace(
        0,
        trace.len() as u32,
        trace.as_mut_ptr(),
        std::ptr::null_mut(),
    ) as usize;
    let n = n.min(trace.len());
    let mut from = 0;
    while from < n && trace[from] as usize != fault {
        from += 1;
    }
    if from == n {
        from = 0;
    }
    let mut kept = 0;
    let mut at = from;
    while at < n && kept < FRAMES {
        keep(f, kept, trace[at] as usize);
        kept += 1;
        at += 1;
    }
}

/// The module holding `addr`, as (name length written into `name`, offset into it). A
/// zero length means no module: the offset is then the address itself.
unsafe fn locate(addr: usize, name: &mut [u8]) -> (usize, u64) {
    if let Some((len, start)) = super::modules::find(addr, name) {
        return (len, (addr - start) as u64);
    }
    let mut mbi = MEMORY_BASIC_INFORMATION::default();
    let got = VirtualQuery(
        Some(addr as *const c_void),
        &mut mbi,
        std::mem::size_of::<MEMORY_BASIC_INFORMATION>(),
    );
    if got == 0 || mbi.Type != MEM_IMAGE || mbi.AllocationBase.is_null() {
        return (0, addr as u64);
    }
    let base = mbi.AllocationBase as usize;
    let mut len = export_name(base, name);
    if len == 0 {
        // A loaded image with no name to read (an .exe, or a DLL that exports nothing):
        // name it by where it is loaded, so the offset still reads as one.
        len = image_at(base, name);
    }
    (len, (addr - base) as u64)
}

/// "image@0x7ff6a1b20000" into `out`, without allocating.
pub(super) fn image_at(base: usize, out: &mut [u8]) -> usize {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut n = 0;
    for &b in b"image@0x" {
        if n < out.len() {
            out[n] = b;
            n += 1;
        }
    }
    let digits = (usize::BITS - base.leading_zeros()).div_ceil(4).max(1);
    for i in (0..digits).rev() {
        if n < out.len() {
            out[n] = HEX[(base >> (i * 4)) & 0xf];
            n += 1;
        }
    }
    n
}

/// The name a DLL was linked under, from its export directory: memory inside the mapped
/// image, which heap corruption cannot have touched. 0 if it has none (an .exe).
unsafe fn export_name(base: usize, out: &mut [u8]) -> usize {
    let p = base as *const u8;
    let u16_at = |o: usize| std::ptr::read_unaligned(p.add(o).cast::<u16>()) as usize;
    let u32_at = |o: usize| std::ptr::read_unaligned(p.add(o).cast::<u32>()) as usize;
    if u16_at(0) != 0x5A4D {
        return 0; // "MZ"
    }
    let nt = u32_at(0x3C);
    if nt > 1024 || u32_at(nt) != 0x4550 {
        return 0; // "PE\0\0"
    }
    let opt = nt + 24;
    let (count_at, dirs_at) = match u16_at(opt) {
        0x20B => (opt + 108, opt + 112),
        0x10B => (opt + 92, opt + 96),
        _ => return 0,
    };
    let image = u32_at(opt + 56);
    if u32_at(count_at) == 0 {
        return 0;
    }
    let exports = u32_at(dirs_at);
    if exports == 0 || exports + 40 > image {
        return 0;
    }
    let name_at = u32_at(exports + 12);
    if name_at == 0 || name_at >= image {
        return 0;
    }
    let mut n = 0;
    while n + 1 < out.len() && name_at + n < image {
        let b = *p.add(name_at + n);
        if b == 0 {
            break;
        }
        out[n] = b;
        n += 1;
    }
    n
}

/// Take the census: every loaded module into the lookup table, and the ones of interest
/// onto the page.
pub(super) fn census() -> Vec<String> {
    use windows::Win32::Foundation::{CloseHandle, ERROR_BAD_LENGTH};
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Module32FirstW, Module32NextW, MODULEENTRY32W, TH32CS_SNAPMODULE,
    };
    let mut all = Vec::new();
    let mut noted = Vec::new();
    // SAFETY: a snapshot of our own process, walked with a correctly sized entry, and
    // closed.
    unsafe {
        // "If the function fails with ERROR_BAD_LENGTH, retry the function until it
        // succeeds": a module was loading while the snapshot was taken.
        let mut snap = None;
        for _ in 0..8 {
            match CreateToolhelp32Snapshot(TH32CS_SNAPMODULE, 0) {
                Ok(s) => {
                    snap = Some(s);
                    break;
                }
                Err(e) if e.code() == ERROR_BAD_LENGTH.to_hresult() => continue,
                Err(_) => break,
            }
        }
        let Some(snap) = snap else {
            return noted;
        };
        let mut entry = MODULEENTRY32W {
            dwSize: std::mem::size_of::<MODULEENTRY32W>() as u32,
            ..Default::default()
        };
        let mut ok = Module32FirstW(snap, &mut entry).is_ok();
        while ok {
            let wide = |w: &[u16]| {
                let end = w.iter().position(|&c| c == 0).unwrap_or(w.len());
                String::from_utf16_lossy(&w[..end])
            };
            let name = wide(&entry.szModule);
            let path = wide(&entry.szExePath);
            let start = entry.modBaseAddr as usize;
            all.push((start, start + entry.modBaseSize as usize, name.clone()));
            if super::modules::of_interest(&path) && !noted.contains(&name) {
                noted.push(name);
            }
            ok = Module32NextW(snap, &mut entry).is_ok();
        }
        let _ = CloseHandle(snap);
    }
    super::modules::replace(&all);
    noted
}
