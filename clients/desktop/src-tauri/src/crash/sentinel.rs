//! The sentinel: `sona-running` in the data directory, held for as long as a run lives.
//!
//! **Who owns it.** A run takes the file exclusively — an exclusive `flock` on Linux, a
//! share mode that admits readers only on Windows — and the operating system lets go of
//! that the instant the process ends, however it ends. So "can I take it?" answers "is
//! the run that wrote this still alive?" without trusting a process id that may have
//! been reused. A second launch normally never gets here (the single-instance plugin
//! hands off to the first and exits before the app's setup runs), but the plugin has
//! windows of its own (on Windows it carries on as a first instance if it finds the
//! mutex but not yet the window), and a launch that finds the file taken must neither
//! report a live run as dead nor overwrite its page. It does neither: [`claim`] says
//! [`Claim::Busy`] and touches nothing.
//!
//! **What it holds.** The run's [`Page`], mapped. At the next start the bytes are read
//! back before the page is reset for the new run.

use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::sync::atomic::Ordering;

use super::page::{Page, MAGIC, PAGE_BYTES, RUNNING};

pub(super) const FILE: &str = "sona-running";

pub(super) enum Claim {
    /// Another live process holds it.
    Busy,
    /// Ours now; `previous` is what the last run left, if it left a page.
    Claimed {
        file: File,
        previous: Option<Box<Page>>,
    },
    Failed(String),
}

pub(super) fn claim(dir: &Path) -> Claim {
    let path = dir.join(FILE);
    let mut file = match open_exclusive(&path) {
        Ok(Some(f)) => f,
        Ok(None) => return Claim::Busy,
        Err(e) => return Claim::Failed(e.to_string()),
    };
    let mut bytes = Vec::new();
    let previous = match file
        .by_ref()
        .take(2 * PAGE_BYTES as u64)
        .read_to_end(&mut bytes)
    {
        Ok(_) => Page::from_bytes(&bytes),
        Err(_) => None,
    };
    Claim::Claimed { file, previous }
}

/// Open for read/write, creating it, and take it exclusively. `Ok(None)`: taken.
#[cfg(target_os = "linux")]
fn open_exclusive(path: &Path) -> std::io::Result<Option<File>> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(path)?;
    // SAFETY: a valid descriptor we own.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        let e = std::io::Error::last_os_error();
        return match e.raw_os_error() {
            Some(libc::EWOULDBLOCK) => Ok(None),
            _ => Err(e),
        };
    }
    Ok(Some(file))
}

#[cfg(windows)]
fn open_exclusive(path: &Path) -> std::io::Result<Option<File>> {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_SHARE_READ: u32 = 1;
    const ERROR_SHARING_VIOLATION: i32 = 32;
    match std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .share_mode(FILE_SHARE_READ)
        .open(path)
    {
        Ok(f) => Ok(Some(f)),
        Err(e) if e.raw_os_error() == Some(ERROR_SHARING_VIOLATION) => Ok(None),
        Err(e) => Err(e),
    }
}

#[cfg(not(any(target_os = "linux", windows)))]
fn open_exclusive(_path: &Path) -> std::io::Result<Option<File>> {
    Err(std::io::Error::other("no crash sentinel on this platform"))
}

/// Forget the previous run's page: what it said has been reported. The file stays
/// claimed. (The app does not need this: it overwrites the page with its own.)
#[cfg(test)]
pub(super) fn consume(mut file: &File) {
    use std::io::{Seek, Write};
    // The magic first: whatever else fails, the page no longer reads as one.
    let _ = file.seek(std::io::SeekFrom::Start(0));
    let _ = file.write_all(&[0u8; 8]);
    let _ = file.set_len(0);
}

/// Reset the file to a fresh page for this run and map it. The pointer stays valid for
/// the life of the process: it is never unmapped, so a breadcrumb or a handler on
/// another thread can never write into a mapping that has just gone away.
///
/// The old page is cleared through the mapping rather than by truncating the file:
/// Windows may refuse to truncate a file that a process which has just died still had
/// mapped, until its pages have been written back.
pub(super) fn begin(file: &File, version: &str) -> Result<*mut Page, String> {
    reserve(file)?;
    let ptr = map(file)?;
    // SAFETY: a writable mapping of a whole page that nothing else in this process has
    // seen yet; zeroed before it is used as a `Page`.
    let page = unsafe {
        std::ptr::write_bytes(ptr.cast::<u8>(), 0, PAGE_BYTES);
        &*ptr
    };
    page.pid.store(std::process::id() as u64, Ordering::Relaxed);
    let now = super::now_secs();
    page.started.store(now, Ordering::Relaxed);
    page.alive.store(now, Ordering::Relaxed);
    page.boot.store(boot_marker(), Ordering::Relaxed);
    page.version.set(version.as_bytes());
    page.state.store(RUNNING, Ordering::Relaxed);
    page.magic.store(MAGIC, Ordering::Release);
    flush(ptr);
    Ok(ptr)
}

/// Make the file a page long with its disk space already set aside.
///
/// On Linux a page of a shared file mapping is given its disk block only when it is
/// first written; with the disk full that write is a SIGBUS — at every start, since the
/// block is never allocated. So the space is allocated here, where running out is an
/// error to report rather than a crash, and on btrfs the file is made no-copy-on-write
/// first (it can only be while empty), so later writes go back to the same blocks
/// instead of needing new ones. [`lost_backing`] is the backstop if one still fails.
#[cfg(target_os = "linux")]
fn reserve(file: &File) -> Result<(), String> {
    use std::os::fd::AsRawFd;
    const FS_NOCOW_FL: libc::c_int = 0x0080_0000;
    let fd = file.as_raw_fd();
    // SAFETY: ioctls and fallocate on a descriptor we own; the flag ioctls take an int.
    unsafe {
        if file.metadata().map(|m| m.len()).unwrap_or(0) == 0 {
            let mut flags: libc::c_int = 0;
            if libc::ioctl(fd, libc::FS_IOC_GETFLAGS, &mut flags) == 0 {
                flags |= FS_NOCOW_FL;
                let _ = libc::ioctl(fd, libc::FS_IOC_SETFLAGS, &flags);
            }
        }
        match libc::posix_fallocate(fd, 0, PAGE_BYTES as libc::off_t) {
            0 => {}
            e => return Err(std::io::Error::from_raw_os_error(e).to_string()),
        }
    }
    MAPPED_FD.store(fd, Ordering::Relaxed);
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn reserve(file: &File) -> Result<(), String> {
    if file.metadata().map(|m| m.len()).unwrap_or(0) != PAGE_BYTES as u64 {
        file.set_len(PAGE_BYTES as u64).map_err(|e| e.to_string())?;
    }
    Ok(())
}

#[cfg(target_os = "linux")]
static MAPPED_FD: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

/// Called by the SIGBUS handler with the faulting address. If it is in this run's page,
/// the file under the page could not take a write (the disk filled up, or the file was
/// cut short under us): the page is swapped for plain memory so the app carries on, and
/// the file is marked as holding no page, so the next start does not report this run as
/// one that ended badly. Crash capture is off for the rest of the run. Returns whether
/// it was ours.
///
/// SAFETY: async-signal-safe — `mmap` and `pwrite` are system calls; nothing is read
/// from the page, whose backing may be gone.
#[cfg(target_os = "linux")]
pub(super) unsafe fn lost_backing(addr: usize) -> bool {
    let Some(base) = super::page::mapped() else {
        return false;
    };
    let base = base as usize;
    if addr < base || addr >= base + PAGE_BYTES {
        return false;
    }
    let p = libc::mmap(
        base as *mut libc::c_void,
        PAGE_BYTES,
        libc::PROT_READ | libc::PROT_WRITE,
        libc::MAP_FIXED | libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
        -1,
        0,
    );
    if p == libc::MAP_FAILED {
        return false;
    }
    let page = &*(base as *const Page);
    page.pid.store(libc::getpid() as u64, Ordering::Relaxed);
    page.state.store(RUNNING, Ordering::Relaxed);
    let zero = [0u8; 8];
    libc::pwrite(
        MAPPED_FD.load(Ordering::Relaxed),
        zero.as_ptr().cast(),
        8,
        0,
    );
    true
}

#[cfg(target_os = "linux")]
fn map(file: &File) -> Result<*mut Page, String> {
    use std::os::fd::AsRawFd;
    // SAFETY: mapping a page-long file we hold open, shared, read/write.
    let p = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            PAGE_BYTES,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            file.as_raw_fd(),
            0,
        )
    };
    if p == libc::MAP_FAILED {
        return Err(std::io::Error::last_os_error().to_string());
    }
    Ok(p.cast())
}

#[cfg(windows)]
fn map(file: &File) -> Result<*mut Page, String> {
    use std::os::windows::io::AsRawHandle;
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::Memory::{
        CreateFileMappingW, MapViewOfFile, FILE_MAP_WRITE, PAGE_READWRITE,
    };
    // SAFETY: a mapping of a page-long file we hold open read/write. The section handle
    // is closed once the view exists: the view keeps the section alive by itself, and a
    // handle left open would keep the file referenced after the view is gone.
    unsafe {
        let section = CreateFileMappingW(
            HANDLE(file.as_raw_handle()),
            None,
            PAGE_READWRITE,
            0,
            PAGE_BYTES as u32,
            PCWSTR::null(),
        )
        .map_err(|e| e.to_string())?;
        let view = MapViewOfFile(section, FILE_MAP_WRITE, 0, 0, PAGE_BYTES);
        let failed = view.Value.is_null().then(std::io::Error::last_os_error);
        let _ = windows::Win32::Foundation::CloseHandle(section);
        match failed {
            Some(e) => Err(e.to_string()),
            None => Ok(view.Value.cast()),
        }
    }
}

#[cfg(not(any(target_os = "linux", windows)))]
fn map(_file: &File) -> Result<*mut Page, String> {
    Err("no crash sentinel on this platform".into())
}

/// Undo [`begin`]'s mapping, which the app itself never does. For the test that plays
/// a holder letting go.
///
/// SAFETY: nothing may touch the page afterwards.
#[cfg(test)]
pub(super) unsafe fn unmap(ptr: *mut Page) {
    #[cfg(target_os = "linux")]
    libc::munmap(ptr.cast(), PAGE_BYTES);
    #[cfg(windows)]
    let _ = windows::Win32::System::Memory::UnmapViewOfFile(
        windows::Win32::System::Memory::MEMORY_MAPPED_VIEW_ADDRESS { Value: ptr.cast() },
    );
}

/// Ask for the page to reach the disk soon (not wait for it): the start of a run, and
/// its clean end, are worth having on disk before a power cut.
pub(super) fn flush(ptr: *const Page) {
    #[cfg(target_os = "linux")]
    // SAFETY: `ptr` is the start of our page-long mapping.
    unsafe {
        libc::msync(ptr as *mut libc::c_void, PAGE_BYTES, libc::MS_ASYNC);
    }
    #[cfg(windows)]
    // SAFETY: as above.
    unsafe {
        let _ = windows::Win32::System::Memory::FlushViewOfFile(ptr.cast(), PAGE_BYTES);
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    let _ = ptr;
}

/// Which boot of the machine this is, so the next start can tell "the app died" from
/// "the machine went down with the app on it".
///
/// Linux: a hash of `/proc/sys/kernel/random/boot_id`, which is new every boot.
/// Windows: the boot time in Unix seconds (now minus the tick count, which keeps
/// counting through sleep and hibernation), compared with a tolerance in
/// [`rebooted_since`].
pub(super) fn boot_marker() -> u64 {
    #[cfg(target_os = "linux")]
    {
        let id = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").unwrap_or_default();
        // FNV-1a: stable across builds, which `DefaultHasher` does not promise.
        id.trim().bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| {
            (h ^ b as u64).wrapping_mul(0x0100_0000_01b3)
        })
    }
    #[cfg(windows)]
    {
        // SAFETY: no arguments, no failure mode.
        let up = unsafe { windows::Win32::System::SystemInformation::GetTickCount64() } / 1000;
        super::now_secs().saturating_sub(up)
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        0
    }
}

/// Has the machine restarted since `previous` was running?
pub(super) fn rebooted_since(previous: &Page) -> bool {
    let then = previous.boot.load(Ordering::Relaxed);
    if then == 0 {
        return false;
    }
    let now = boot_marker();
    if cfg!(windows) {
        // Same boot: the two computed boot times agree to within clock adjustments.
        // A new boot started after the old run did.
        now > then + 120 && now > previous.started.load(Ordering::Relaxed)
    } else {
        now != then
    }
}
