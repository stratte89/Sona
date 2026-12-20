//! Crash capture, crashing for real.
//!
//! Each test starts this test binary again as a child ([`crash_child`]) that installs
//! the handlers and arms a sentinel in a scratch directory, exactly as the app does at
//! startup, and then ends in one particular way: a clean exit, a panic on the main
//! thread or a worker, `abort`, a read through a null pointer, a heap double free
//! (Windows), SIGTERM (Linux), or being killed while the parent looks on. The parent
//! then checks how the child ended — its exit code or signal — and runs the next-start
//! logic ([`super::examine`]) on the directory the child left behind, printing the
//! record so a CI log shows what a user would see.

use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

const MODE: &str = "SONA_CRASH_CHILD";
const DIR: &str = "SONA_CRASH_DIR";
const ARMED: &str = "crash child: armed";
#[cfg(target_os = "linux")]
const STILL_HERE: &str = "crash child: carried on";
#[cfg(windows)]
const SEEN_IS: &str = "first-chance exceptions seen: ";

fn child_args() -> Vec<String> {
    let here = module_path!().split_once("::").map_or("", |(_, rest)| rest);
    vec![
        format!("{here}::crash_child"),
        "--exact".into(),
        "--nocapture".into(),
        "--test-threads=1".into(),
    ]
}

/// Not a test: what this binary does when started as a crashing child. Run as part of
/// the suite it returns at once.
#[test]
fn crash_child() {
    let Ok(mode) = std::env::var(MODE) else {
        return;
    };
    let dir = PathBuf::from(std::env::var(DIR).expect(DIR));
    quiet_crash_reporting();
    #[cfg(target_os = "linux")]
    if mode == "sent-segv-fatal" {
        // No Rust handler before ours: the default action is what follows.
        // SAFETY: setting a disposition.
        unsafe { libc::signal(libc::SIGSEGV, libc::SIG_DFL) };
    }
    #[cfg(target_os = "linux")]
    if mode == "hup-ignored" {
        // As `nohup` starts a process.
        // SAFETY: setting a disposition.
        unsafe { libc::signal(libc::SIGHUP, libc::SIG_IGN) };
    }
    super::install();
    super::arm(&dir, "9.9.9-test");
    crate::crumb!("test: armed");
    println!("{ARMED}");
    let _ = std::io::Write::flush(&mut std::io::stdout());
    match mode.as_str() {
        "clean" => {
            super::ending_cleanly();
            std::process::exit(0);
        }
        "hold" => {
            std::thread::sleep(Duration::from_secs(120));
            std::process::exit(0);
        }
        #[cfg(target_os = "linux")]
        "sent-segv-fatal" => {
            std::thread::sleep(Duration::from_secs(60));
            std::process::exit(0);
        }
        #[cfg(target_os = "linux")]
        "sent-segv-survived" => {
            // Wait for the parent to have sent SIGSEGV and to say so, then quit cleanly.
            let mut line = String::new();
            let _ = std::io::stdin().read_line(&mut line);
            println!("{STILL_HERE}");
            super::ending_cleanly();
            std::process::exit(0);
        }
        "abort" => {
            crate::crumb!("test: about to abort");
            std::process::abort();
        }
        "null" => {
            crate::crumb!("test: about to read through a null pointer");
            // SAFETY: none — this is the crash.
            let v = unsafe { std::ptr::read_volatile(std::ptr::null::<u32>()) };
            println!("read {v} from address 0?");
        }
        "panic-main" => {
            crate::crumb!("test: about to panic on the main thread");
            panic!("deliberate panic on the main thread");
        }
        "panic-callback" => {
            // What a toolkit callback is: a function the panic cannot unwind out of, so
            // Rust aborts once the hook has run.
            extern "C" fn callback() {
                panic!("deliberate panic in a callback");
            }
            crate::crumb!("test: about to panic in a callback");
            callback();
        }
        "panic-worker" => {
            crate::crumb!("test: about to panic on a worker");
            let worker = std::thread::Builder::new()
                .name("crash-test-worker".into())
                .spawn(|| panic!("deliberate panic on a worker"))
                .unwrap();
            assert!(worker.join().is_err());
            super::ending_cleanly();
            std::process::exit(0);
        }
        #[cfg(target_os = "linux")]
        "term" => {
            crate::crumb!("test: about to be sent SIGTERM");
            // SAFETY: sending ourselves a signal.
            unsafe { libc::raise(libc::SIGTERM) };
            std::thread::sleep(Duration::from_secs(10));
        }
        #[cfg(target_os = "linux")]
        "ctrl-c" => {
            // SIGINT as a terminal's Ctrl-C delivers it: si_code SI_KERNEL, which is
            // positive like a fault's, not the SI_USER / SI_TKILL of kill() or raise().
            // SAFETY: queueing a signal to this thread with a siginfo we filled in.
            unsafe {
                let mut info: libc::siginfo_t = std::mem::zeroed();
                info.si_signo = libc::SIGINT;
                info.si_code = 0x80; // SI_KERNEL
                libc::syscall(
                    libc::SYS_rt_tgsigqueueinfo,
                    libc::getpid(),
                    libc::syscall(libc::SYS_gettid),
                    libc::SIGINT,
                    &info,
                );
            }
            std::thread::sleep(Duration::from_secs(10));
            println!("Ctrl-C was swallowed");
        }
        #[cfg(target_os = "linux")]
        "hup-ignored" => {
            // SAFETY: sending ourselves a signal the process ignores.
            unsafe { libc::raise(libc::SIGHUP) };
            println!("{STILL_HERE}");
            super::ending_cleanly();
            std::process::exit(0);
        }
        #[cfg(target_os = "linux")]
        "lost-backing" => {
            // The file under the page cut short, so touching the page is a SIGBUS — as a
            // write to it is when the disk is full.
            let file = std::fs::OpenOptions::new()
                .write(true)
                .open(dir.join(super::sentinel::FILE))
                .unwrap();
            file.set_len(0).unwrap();
            crate::crumb!("test: after the page lost its file");
            println!("{STILL_HERE}");
            super::ending_cleanly();
            std::process::exit(0);
        }
        #[cfg(windows)]
        "heap" => {
            use windows::Win32::System::Memory::{GetProcessHeap, HeapAlloc, HeapFree, HEAP_FLAGS};
            crate::crumb!("test: about to free a heap block twice");
            // SAFETY: none — the second free is the crash.
            unsafe {
                let heap = GetProcessHeap().unwrap();
                let block = HeapAlloc(heap, HEAP_FLAGS(0), 64);
                let _ = HeapFree(heap, HEAP_FLAGS(0), Some(block));
                let _ = HeapFree(heap, HEAP_FLAGS(0), Some(block));
            }
            println!("a double free went unnoticed");
        }
        #[cfg(windows)]
        "handled" => {
            use std::sync::atomic::Ordering;
            use windows::Win32::System::Diagnostics::Debug::OutputDebugStringA;
            use windows::Win32::System::Memory::IsBadReadPtr;
            crate::crumb!("test: raising exceptions that get handled");
            let before = super::windows::SEEN.load(Ordering::Relaxed);
            // SAFETY: both raise an exception and catch it themselves: OutputDebugString
            // raises DBG_PRINTEXCEPTION_C for a debugger to see; IsBadReadPtr probes an
            // unmapped page and catches the access violation.
            unsafe {
                OutputDebugStringA(windows::core::s!("sona crash test: handled exception"));
                let bad = IsBadReadPtr(Some(0x1000 as *const std::ffi::c_void), 4);
                assert!(bad.as_bool(), "the probe of an unmapped page did not fault");
            }
            let seen = super::windows::SEEN.load(Ordering::Relaxed) - before;
            println!("{SEEN_IS}{seen}");
            super::ending_cleanly();
            std::process::exit(0);
        }
        other => panic!("no such child mode: {other}"),
    }
    std::process::exit(3);
}

/// A crashing child must not open a crash dialog (Windows) or fill the core dump store
/// (Linux: a core limit of exactly 1 makes the kernel skip piping one to a handler).
fn quiet_crash_reporting() {
    #[cfg(windows)]
    // SAFETY: a process-wide flag.
    unsafe {
        use windows::Win32::System::Diagnostics::Debug::{
            SetErrorMode, SEM_FAILCRITICALERRORS, SEM_NOGPFAULTERRORBOX,
        };
        SetErrorMode(SEM_FAILCRITICALERRORS | SEM_NOGPFAULTERRORBOX);
    }
    #[cfg(target_os = "linux")]
    // SAFETY: lowering our own limit.
    unsafe {
        let one = libc::rlimit {
            rlim_cur: 1,
            rlim_max: 1,
        };
        libc::setrlimit(libc::RLIMIT_CORE, &one);
    }
}

struct Ran {
    status: ExitStatus,
    stdout: String,
    stderr: String,
    dir: PathBuf,
}

impl Ran {
    fn says(&self) -> String {
        format!(
            "child {:?}\n--- stdout\n{}\n--- stderr\n{}",
            self.status, self.stdout, self.stderr
        )
    }

    /// What the next start makes of the directory the child left, printed.
    fn next_start(&self) -> Option<(String, bool)> {
        let out = super::examine(&self.dir).expect("the child is gone; nothing holds it");
        match &out {
            Some((entry, notice)) => {
                println!("--- record at the next start (notice: {notice})\n{entry}")
            }
            None => println!("--- nothing to report at the next start"),
        }
        out
    }

    fn log(&self) -> String {
        let log = std::fs::read_to_string(self.dir.join(super::report::LOG)).unwrap_or_default();
        println!("--- {}\n{log}", super::report::LOG);
        log
    }
}

impl Drop for Ran {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn scratch(mode: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "sona-crash-live-{mode}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn spawn(mode: &str, dir: &Path) -> Child {
    Command::new(std::env::current_exe().expect("own path"))
        .args(child_args())
        .env(MODE, mode)
        .env(DIR, dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("the child did not start")
}

fn drain(pipe: Option<impl Read + Send + 'static>) -> std::thread::JoinHandle<String> {
    std::thread::spawn(move || {
        let mut s = String::new();
        if let Some(mut p) = pipe {
            let _ = p.read_to_string(&mut s);
        }
        s
    })
}

fn wait(child: &mut Child, mode: &str) -> ExitStatus {
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        if let Some(status) = child.try_wait().expect("wait") {
            return status;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            panic!("the '{mode}' child neither crashed nor exited in two minutes");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn run(mode: &str) -> Ran {
    let dir = scratch(mode);
    let mut child = spawn(mode, &dir);
    let out = drain(child.stdout.take());
    let err = drain(child.stderr.take());
    let status = wait(&mut child, mode);
    let ran = Ran {
        status,
        stdout: out.join().unwrap_or_default(),
        stderr: err.join().unwrap_or_default(),
        dir,
    };
    println!("=== child '{mode}' ended: {:?}", ran.status);
    ran
}

#[cfg(windows)]
fn ntstatus(s: &ExitStatus) -> u32 {
    s.code().unwrap_or(0) as u32
}

#[cfg(unix)]
fn signal(s: &ExitStatus) -> Option<i32> {
    std::os::unix::process::ExitStatusExt::signal(s)
}

#[test]
fn a_clean_exit_leaves_nothing_to_report() {
    let r = run("clean");
    assert!(r.status.success(), "{}", r.says());
    assert_eq!(r.next_start(), None, "{}", r.says());
    assert!(!r.log().contains("=="), "{}", r.says());
}

#[test]
fn abort_is_left_for_the_sentinel() {
    let r = run("abort");
    let (entry, notice) = r
        .next_start()
        .unwrap_or_else(|| panic!("no record\n{}", r.says()));
    assert!(entry.contains("Sona 9.9.9-test"), "{entry}");
    assert!(entry.contains(" test: about to abort\n"), "{entry}");
    // Windows: a fail-fast, which no in-process handler sees. Recorded, with its last
    // step, but with no cause on record it raises no notice.
    #[cfg(windows)]
    {
        assert_eq!(ntstatus(&r.status), 0xC000_0409, "{}", r.says());
        assert!(entry.contains("Ended without a clean exit"), "{entry}");
        assert!(!notice, "no cause on record, no notice");
    }
    // Linux: SIGABRT, which the signal handler does see.
    #[cfg(target_os = "linux")]
    {
        assert_eq!(signal(&r.status), Some(libc::SIGABRT), "{}", r.says());
        assert!(notice, "a crash the handler recorded raises the notice");
        assert!(
            entry.contains("Crashed: signal 6 SIGABRT (abort)"),
            "{entry}"
        );
    }
}

#[test]
fn a_null_read_is_recorded_by_the_handler() {
    let r = run("null");
    let (entry, notice) = r
        .next_start()
        .unwrap_or_else(|| panic!("no record\n{}", r.says()));
    assert!(notice);
    let exe = std::env::current_exe().unwrap();
    let exe = exe.file_name().unwrap().to_string_lossy();
    #[cfg(windows)]
    {
        assert_eq!(ntstatus(&r.status), 0xC000_0005, "{}", r.says());
        assert!(
            entry.contains("Crashed: exception 0xC0000005 (access violation: reading address 0x0)"),
            "{entry}"
        );
        print_stack(&entry);
    }
    #[cfg(target_os = "linux")]
    {
        assert_eq!(signal(&r.status), Some(libc::SIGSEGV), "{}", r.says());
        assert!(
            entry.contains("Crashed: signal 11 SIGSEGV (invalid memory access at address 0x0)"),
            "{entry}"
        );
    }
    assert!(
        entry.contains(&format!("  at {exe}+0x")),
        "module should be {exe}: {entry}"
    );
    assert!(
        entry.contains("test: about to read through a null pointer"),
        "{entry}"
    );
}

#[cfg(windows)]
#[test]
fn heap_corruption_is_recorded_by_the_vectored_handler() {
    let r = run("heap");
    assert_eq!(ntstatus(&r.status), 0xC000_0374, "{}", r.says());
    let (entry, notice) = r
        .next_start()
        .unwrap_or_else(|| panic!("no record\n{}", r.says()));
    assert!(notice);
    assert!(
        entry.contains("Crashed: exception 0xC0000374 (heap corruption)"),
        "{entry}"
    );
    assert!(entry.contains("  at ntdll.dll+0x"), "{entry}");
    assert!(
        entry.contains("test: about to free a heap block twice"),
        "{entry}"
    );
    print_stack(&entry);
}

/// The stack is best-effort (the `at` line is the crash site, and is asserted): say
/// whether one was captured, and whether it starts at the crash site, without failing
/// on it.
#[cfg(windows)]
fn print_stack(entry: &str) {
    let at = entry
        .lines()
        .find_map(|l| l.strip_prefix("  at "))
        .unwrap_or("?");
    match entry.lines().find_map(|l| l.strip_prefix("  stack: ")) {
        Some(s) if s.starts_with(at) => println!("stack: captured, starting at the crash site"),
        Some(s) if s.contains('+') => println!("stack: captured, not starting at the crash site"),
        Some(why) => println!("stack: {why}"),
        None => println!("stack: no line (no walk was made)"),
    }
}

#[cfg(windows)]
#[test]
fn handled_first_chance_exceptions_are_left_alone() {
    let r = run("handled");
    assert!(r.status.success(), "{}", r.says());
    let seen: u64 = r
        .stdout
        .lines()
        .find_map(|l| l.strip_prefix(SEEN_IS))
        .and_then(|n| n.trim().parse().ok())
        .unwrap_or_else(|| panic!("the child did not say\n{}", r.says()));
    println!("the vectored handler was called {seen} times, and returned at once each time");
    // The handler was called for them — it is in the chain — and recorded nothing.
    assert!(
        seen >= 2,
        "the vectored handler saw {seen} of the two exceptions"
    );
    assert_eq!(r.next_start(), None, "{}", r.says());
    assert!(!r.log().contains("Crashed"), "{}", r.says());
}

#[test]
fn a_panic_on_the_main_thread_is_the_cause() {
    let r = run("panic-main");
    assert_eq!(
        r.status.code(),
        Some(101),
        "the test harness's failure code\n{}",
        r.says()
    );
    let log = r.log();
    assert!(log.contains("Panic on the main thread"), "{log}");
    assert!(
        log.contains("src/crash/live_tests.rs:")
            && log.contains(": deliberate panic on the main thread"),
        "{log}"
    );
    let (entry, notice) = r
        .next_start()
        .unwrap_or_else(|| panic!("no record\n{}", r.says()));
    assert!(notice);
    assert!(
        entry.contains("Stopped after a panic on the main thread"),
        "{entry}"
    );
    assert!(entry.contains("src/crash/live_tests.rs:"), "{entry}");
}

/// The toolkit case: a main-thread panic inside a callback that cannot unwind, which
/// Rust ends with an abort. The abort must not hide the panic as the cause.
#[test]
fn a_panic_that_cannot_unwind_is_still_the_cause() {
    let r = run("panic-callback");
    #[cfg(windows)]
    assert_eq!(
        ntstatus(&r.status),
        0xC000_0409,
        "a fail-fast\n{}",
        r.says()
    );
    #[cfg(target_os = "linux")]
    assert_eq!(signal(&r.status), Some(libc::SIGABRT), "{}", r.says());
    assert!(
        r.log().contains("deliberate panic in a callback"),
        "{}",
        r.says()
    );
    let (entry, notice) = r
        .next_start()
        .unwrap_or_else(|| panic!("no record\n{}", r.says()));
    assert!(notice);
    assert!(
        entry.contains("Stopped after a panic on the main thread"),
        "{entry}"
    );
}

#[test]
fn a_panic_on_a_worker_is_recorded_as_non_fatal() {
    let r = run("panic-worker");
    assert!(r.status.success(), "{}", r.says());
    let log = r.log();
    assert!(
        log.contains("Panic on thread 'crash-test-worker' (non-fatal: that thread stopped, Sona kept running)"),
        "{log}"
    );
    assert!(log.contains("deliberate panic on a worker"), "{log}");
    assert_eq!(r.next_start(), None, "the run itself ended cleanly");
}

#[cfg(target_os = "linux")]
#[test]
fn sigterm_reads_as_asked_to_end_not_as_a_crash() {
    let r = run("term");
    assert_eq!(signal(&r.status), Some(libc::SIGTERM), "{}", r.says());
    let (entry, notice) = r
        .next_start()
        .unwrap_or_else(|| panic!("no record\n{}", r.says()));
    assert!(!notice, "a logout or shutdown is not worth a notice");
    assert!(
        entry.contains("Ended by SIGTERM before quitting"),
        "{entry}"
    );
}

/// A terminal's Ctrl-C (si_code SI_KERNEL) still ends the process, as it did before the
/// handlers: the handler re-raises rather than assume a positive code means a fault.
#[cfg(target_os = "linux")]
#[test]
fn ctrl_c_from_a_terminal_still_ends_the_app() {
    let r = run("ctrl-c");
    assert_eq!(signal(&r.status), Some(libc::SIGINT), "{}", r.says());
    let (entry, notice) = r
        .next_start()
        .unwrap_or_else(|| panic!("no record\n{}", r.says()));
    assert!(!notice);
    assert!(entry.contains("Ended by SIGINT before quitting"), "{entry}");
}

/// Start a child in `mode`, wait until it has armed, and send it `sig` from this
/// process: a signal sent by another process, as `kill -SEGV <pid>` is.
#[cfg(target_os = "linux")]
fn armed_and_sent(mode: &str, sig: libc::c_int) -> (Child, PathBuf) {
    let dir = scratch(mode);
    let mut child = spawn(mode, &dir);
    let stdout = child.stdout.take().unwrap();
    let mut lines = BufReader::new(stdout).lines();
    loop {
        match lines.next() {
            Some(Ok(line)) if line.contains(ARMED) => break,
            Some(_) => {}
            None => panic!("the '{mode}' child never armed"),
        }
    }
    // Whatever else it prints, keep the pipe drained.
    std::thread::spawn(move || lines.for_each(drop));
    // SAFETY: signalling our own child.
    assert_eq!(unsafe { libc::kill(child.id() as libc::pid_t, sig) }, 0);
    (child, dir)
}

/// `kill -SEGV` from another process, with Rust's handler behind ours as in the app:
/// the process survives it (as before crash capture), and after a clean quit the next
/// start reports nothing — no crash, no "crashed while closing".
#[cfg(target_os = "linux")]
#[test]
fn a_sent_sigsegv_that_is_survived_leaves_nothing_behind() {
    let (mut child, dir) = armed_and_sent("sent-segv-survived", libc::SIGSEGV);
    std::thread::sleep(Duration::from_millis(500));
    {
        use std::io::Write;
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(b"go\n").unwrap();
    }
    let status = wait(&mut child, "sent-segv-survived");
    let ran = Ran {
        status,
        stdout: String::new(),
        stderr: String::new(),
        dir,
    };
    assert!(
        ran.status.success(),
        "it should have survived: {:?}",
        ran.status
    );
    assert_eq!(ran.next_start(), None);
    assert!(!ran.log().contains("Crashed"));
}

/// `kill -SEGV` where the default action follows: the process dies of it, and the record
/// says it was sent by another process — no crash, no address, no notice.
#[cfg(target_os = "linux")]
#[test]
fn a_sent_sigsegv_that_ends_the_process_is_not_a_crash() {
    let (mut child, dir) = armed_and_sent("sent-segv-fatal", libc::SIGSEGV);
    let status = wait(&mut child, "sent-segv-fatal");
    let ran = Ran {
        status,
        stdout: String::new(),
        stderr: String::new(),
        dir,
    };
    assert_eq!(signal(&ran.status), Some(libc::SIGSEGV), "{:?}", ran.status);
    let (entry, notice) = ran.next_start().expect("a record");
    assert!(!notice, "sent, not a fault: no notice");
    assert!(
        entry.contains("Ended by signal 11 (SIGSEGV), sent by another process"),
        "{entry}"
    );
    assert!(
        !entry.contains("Crashed") && !entry.contains("address"),
        "{entry}"
    );
}

/// Started ignoring SIGHUP (`nohup`): it stays ignored.
#[cfg(target_os = "linux")]
#[test]
fn an_ignored_sighup_stays_ignored() {
    let r = run("hup-ignored");
    assert!(r.status.success(), "{}", r.says());
    assert!(r.stdout.contains(STILL_HERE), "{}", r.says());
    assert_eq!(r.next_start(), None);
}

/// The page's file can no longer take a write (simulated by cutting it short): the
/// SIGBUS that follows is absorbed, the app carries on, and the next start reports
/// nothing rather than a run that "ended badly".
#[cfg(target_os = "linux")]
#[test]
fn a_page_that_loses_its_file_does_not_take_the_app_down() {
    let r = run("lost-backing");
    assert!(r.status.success(), "{}", r.says());
    assert!(r.stdout.contains(STILL_HERE), "{}", r.says());
    assert_eq!(r.next_start(), None, "{}", r.says());
}

/// What a second launch does while the first is alive: the next-start logic finds the
/// sentinel taken, reports nothing and changes nothing. When the first is killed, the
/// same logic reports it.
#[test]
fn a_live_run_is_neither_reported_nor_overwritten() {
    let dir = scratch("hold");
    let mut child = spawn("hold", &dir);
    let stdout = child.stdout.take().unwrap();
    let err = drain(child.stderr.take());
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            let _ = tx.send(line);
        }
    });
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        match rx.recv_timeout(Duration::from_millis(200)) {
            Ok(line) if line.contains(ARMED) => break,
            _ if Instant::now() > deadline => {
                let _ = child.kill();
                panic!("the holder never armed");
            }
            _ => {}
        }
    }
    let path = dir.join(super::sentinel::FILE);
    let before = std::fs::read(&path).unwrap();
    assert_eq!(
        super::examine(&dir),
        Err(()),
        "a live run must read as busy"
    );
    assert_eq!(
        std::fs::read(&path).unwrap(),
        before,
        "and its page must be untouched"
    );
    assert!(
        !dir.join(super::report::LOG).exists(),
        "and nothing reported"
    );

    child.kill().unwrap();
    let status = child.wait().unwrap();
    println!("=== holder killed: {status:?}");
    let stderr = err.join().unwrap_or_default();
    let ran = Ran {
        status,
        stdout: String::new(),
        stderr,
        dir,
    };
    let (entry, notice) = ran
        .next_start()
        .unwrap_or_else(|| panic!("no record of the killed run\n{}", ran.says()));
    assert!(!notice, "killed from outside: recorded, no notice");
    assert!(entry.contains("Ended without a clean exit"), "{entry}");
    assert!(entry.contains("test: armed"), "{entry}");
    // Reported once: the page is consumed.
    assert_eq!(ran.next_start(), None);
}
