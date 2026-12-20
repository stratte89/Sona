//! Crash capture, the parts that need no crash: the page, the classification of an
//! ending, the record text, and the claim on the sentinel. Nothing here installs a
//! handler or maps a page into this process's globals — that happens only in the child
//! processes of `live_tests`.

use std::sync::atomic::Ordering;

use super::page::{Page, CLEAN, KIND_EXCEPTION, KIND_PANIC, KIND_SIGNAL, MAGIC, RUNNING};
use super::report::{self, Ending};
use super::sentinel;

fn scratch(name: &str) -> std::path::PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "sona-crash-unit-{name}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn page_running() -> Page {
    let p = Page::new();
    p.magic.store(MAGIC, Ordering::Relaxed);
    p.state.store(RUNNING, Ordering::Relaxed);
    p.started.store(1_764_900_000, Ordering::Relaxed);
    p.alive.store(1_764_900_000 + 600, Ordering::Relaxed);
    p.version.set(b"0.1.68");
    p
}

fn push_step(p: &Page, at: u64, text: &'static str) {
    let n = p.next.fetch_add(1, Ordering::Relaxed);
    let s = &p.crumbs[(n % super::page::CRUMBS as u64) as usize];
    s.text.set(text.as_bytes());
    s.at.store(at, Ordering::Relaxed);
    s.seq.store(n + 1, Ordering::Release);
}

#[test]
fn text_is_cut_to_fit_and_reads_back() {
    let t = super::page::Text::<2>::new();
    t.set(b"short");
    assert_eq!(t.get(), "short");
    t.set(b"exactly-fifteen-and-more");
    assert_eq!(t.get(), "exactly-fifteen", "15 bytes and a NUL");
    let mut buf = [0u8; 4];
    assert_eq!(t.copy_to(&mut buf), 4);
    assert_eq!(&buf, b"exac");
}

#[test]
fn steps_come_back_oldest_first_and_only_the_last_ones() {
    let p = page_running();
    let names: [&'static str; 20] = [
        "s0", "s1", "s2", "s3", "s4", "s5", "s6", "s7", "s8", "s9", "s10", "s11", "s12", "s13",
        "s14", "s15", "s16", "s17", "s18", "s19",
    ];
    for (i, n) in names.iter().enumerate() {
        push_step(&p, 1_764_900_000 + i as u64, n);
    }
    let steps = p.steps(6);
    let texts: Vec<&str> = steps.iter().map(|(_, t)| t.as_str()).collect();
    assert_eq!(texts, ["s14", "s15", "s16", "s17", "s18", "s19"]);
    // The ring holds 16: the oldest four are gone.
    assert_eq!(p.steps(100).len(), 16);
    assert_eq!(p.steps(100)[0].1, "s4");
}

#[test]
fn a_page_survives_the_trip_through_bytes() {
    let p = page_running();
    push_step(
        &p,
        1_764_900_010,
        "share-audio: activating process loopback",
    );
    // SAFETY: reading a `Page` as its bytes: it is plain integers, no padding.
    let bytes = unsafe {
        std::slice::from_raw_parts(
            (&p as *const Page).cast::<u8>(),
            std::mem::size_of::<Page>(),
        )
    };
    let back = Page::from_bytes(bytes).expect("a valid page");
    assert_eq!(back.version.get(), "0.1.68");
    assert_eq!(
        back.steps(1)[0].1,
        "share-audio: activating process loopback"
    );
    // A page from another layout, or a short file, is nothing.
    let mut other = bytes.to_vec();
    other[7] = b'2';
    assert!(Page::from_bytes(&other).is_none());
    assert!(Page::from_bytes(&bytes[..100]).is_none());
}

/// Every kind of end: how it is classified, and whether it raises the notice. The
/// notice needs a cause on record — a handler's crash record, or a panic that ended the
/// process. Everything else is recorded and stays quiet.
#[test]
fn each_kind_of_end_and_whether_it_raises_the_notice() {
    let page = |set: &dyn Fn(&Page)| {
        let p = page_running();
        set(&p);
        p
    };
    let fault = |kind: u64, code: u64| {
        move |p: &Page| {
            p.fatal.kind.store(kind, Ordering::Relaxed);
            p.fatal.code.store(code, Ordering::Relaxed);
            p.fatal.stage.store(2, Ordering::Relaxed);
        }
    };
    let cases: Vec<(&str, Page, bool, Option<Ending>, bool)> = vec![
        (
            "clean exit",
            page(&|p| p.state.store(CLEAN, Ordering::Relaxed)),
            false,
            None,
            false,
        ),
        (
            "exception (Windows handler)",
            page(&fault(KIND_EXCEPTION, 0xC000_0374)),
            false,
            Some(Ending::Crashed),
            true,
        ),
        (
            "fault signal (Linux handler)",
            page(&fault(KIND_SIGNAL, 11)),
            false,
            Some(Ending::Crashed),
            true,
        ),
        (
            "a crash record beats a reboot after it",
            page(&fault(KIND_SIGNAL, 6)),
            true,
            Some(Ending::Crashed),
            true,
        ),
        (
            "crash after the clean mark",
            page(&|p| {
                fault(KIND_SIGNAL, 11)(p);
                p.state.store(CLEAN, Ordering::Relaxed);
            }),
            false,
            Some(Ending::Crashed),
            true,
        ),
        (
            "panic that ended the process",
            page(&|p| {
                p.fatal.kind.store(KIND_PANIC, Ordering::Relaxed);
                p.fatal.stage.store(1, Ordering::Relaxed);
            }),
            false,
            Some(Ending::Panicked),
            true,
        ),
        (
            "SIGTERM",
            page(&|p| p.signal.store(15, Ordering::Relaxed)),
            false,
            Some(Ending::Asked(15)),
            false,
        ),
        (
            "Ctrl-C",
            page(&|p| p.signal.store(2, Ordering::Relaxed)),
            false,
            Some(Ending::Asked(2)),
            false,
        ),
        (
            "SIGSEGV sent by another process",
            page(&|p| p.signal.store(11, Ordering::Relaxed)),
            false,
            Some(Ending::Sent(11)),
            false,
        ),
        (
            "exit() without the quit path",
            page(&|p| p.exited.store(1, Ordering::Relaxed)),
            false,
            Some(Ending::Exited),
            false,
        ),
        (
            "machine restarted",
            page(&|_| {}),
            true,
            Some(Ending::WithMachine),
            false,
        ),
        // A logout on Linux (GDK's _exit), Task Manager, an installer, a fail-fast, kill -9.
        (
            "no cause recorded",
            page(&|_| {}),
            false,
            Some(Ending::Unknown),
            false,
        ),
    ];
    for (what, p, rebooted, ending, notice) in cases {
        let got = report::classify(&p, rebooted);
        assert_eq!(got, ending, "{what}");
        assert_eq!(
            got.as_ref().is_some_and(Ending::notice),
            notice,
            "{what}: notice"
        );
        if let Some(how) = &got {
            let text = report::ended_entry(&p, how);
            assert_eq!(
                text.contains("Crashed while closing"),
                what == "crash after the clean mark",
                "{what}: {text}"
            );
        }
    }
}

#[test]
fn an_end_with_no_recorded_cause_does_not_claim_one() {
    let text = report::ended_entry(&page_running(), &Ending::Unknown);
    assert!(text.contains("no cause was recorded. Possible:"), "{text}");
    assert!(!text.contains("Crashed"), "{text}");
    let sent = page_running();
    sent.signal.store(11, Ordering::Relaxed);
    let text = report::ended_entry(&sent, &Ending::Sent(11));
    assert!(
        text.contains("signal 11 (SIGSEGV), sent by another process"),
        "{text}"
    );
    assert!(
        !text.contains("address"),
        "a sent signal has no fault address: {text}"
    );
}

#[test]
fn a_crash_record_reads_well() {
    let p = page_running();
    push_step(
        &p,
        1_764_900_000 + 1330,
        "share-audio: activating process loopback",
    );
    push_step(
        &p,
        1_764_900_000 + 1332,
        "share-audio: starting process loopback capture",
    );
    p.set_noted(&["AudioDevProps2.dll".into(), "NahimicOSD.dll".into()]);
    let f = &p.fatal;
    f.kind.store(KIND_EXCEPTION, Ordering::Relaxed);
    f.code.store(0xC000_0374, Ordering::Relaxed);
    f.thread.store(4120, Ordering::Relaxed);
    f.at.store(1_764_900_000 + 1347, Ordering::Relaxed);
    f.module.set(b"ntdll.dll");
    f.offset.store(0x10c2a9, Ordering::Relaxed);
    f.frame[0].module.set(b"ntdll.dll");
    f.frame[0].offset.store(0x10c2a9, Ordering::Relaxed);
    f.frame[1].module.set(b"sona.exe");
    f.frame[1].offset.store(0x4a1b2, Ordering::Relaxed);
    f.frames.store(2, Ordering::Relaxed);
    f.stage.store(4, Ordering::Relaxed);
    let text = report::ended_entry(&p, &Ending::Crashed);
    println!("{text}");
    assert!(text.starts_with("== 2025-12-05 02:22:27 UTC · Sona 0.1.68 · "));
    assert!(text.contains("Crashed: exception 0xC0000374 (heap corruption), thread 4120"));
    assert!(text.contains("  at ntdll.dll+0x10c2a9\n"));
    assert!(text.contains("  stack: ntdll.dll+0x10c2a9 < sona.exe+0x4a1b2\n"));
    assert!(text.contains("  ran 22m 27s (started 2025-12-05 02:00:00 UTC)\n"));
    assert!(text.contains("    +00:22:12 share-audio: starting process loopback capture\n"));
    assert!(text.contains("AudioDevProps2.dll, NahimicOSD.dll"));
    // A walk that found nothing, and one that faulted, each say so; neither hides the
    // crash site.
    f.frames.store(0, Ordering::Relaxed);
    let text = report::ended_entry(&p, &Ending::Crashed);
    assert!(
        text.contains(
            "  at ntdll.dll+0x10c2a9\n  stack: not captured (the walk found no frames)\n"
        ),
        "{text}"
    );
    f.stage.store(3, Ordering::Relaxed);
    let text = report::ended_entry(&p, &Ending::Crashed);
    assert!(
        text.contains("  stack: the walk stopped with a fault of its own\n"),
        "{text}"
    );
}

#[test]
fn access_violations_and_signals_say_what_was_touched() {
    assert_eq!(
        report::exception_text(0xC000_0005, 1, 0),
        "exception 0xC0000005 (access violation: reading address 0x0)"
    );
    assert_eq!(
        report::exception_text(0xC000_0005, 9, 0x1234),
        "exception 0xC0000005 (access violation: executing address 0x1234)"
    );
    let p = page_running();
    p.fatal.kind.store(KIND_SIGNAL, Ordering::Relaxed);
    p.fatal.code.store(11, Ordering::Relaxed);
    p.fatal.detail.store(1, Ordering::Relaxed); // SEGV_MAPERR: the kernel, for a fault
    p.fatal.stage.store(1, Ordering::Relaxed);
    let text = report::ended_entry(&p, &Ending::Crashed);
    assert!(text.contains("signal 11 SIGSEGV (invalid memory access at address 0x0)"));
    // Raised by the process itself (si_code <= 0): there is no fault address to give.
    p.fatal.detail.store(-6i64 as u64, Ordering::Relaxed); // SI_TKILL
    let text = report::ended_entry(&p, &Ending::Crashed);
    assert!(
        text.contains("signal 11 SIGSEGV (invalid memory access)"),
        "{text}"
    );
}

#[test]
fn dates_and_spans() {
    assert_eq!(report::date(0), "1970-01-01 00:00:00 UTC");
    assert_eq!(report::date(951_782_400), "2000-02-29 00:00:00 UTC");
    assert_eq!(report::date(1_798_761_599), "2026-12-31 23:59:59 UTC");
    assert_eq!(report::span(9), "9s");
    assert_eq!(report::span(242), "4m 02s");
    assert_eq!(report::span(7509), "2h 05m 09s");
}

#[test]
fn panic_text_keeps_literals_and_drops_values() {
    assert_eq!(
        report::panic_message(Some("called `Option::unwrap()` on a `None` value"), None),
        "called `Option::unwrap()` on a `None` value",
        "a literal is ours, whole"
    );
    assert_eq!(
        report::panic_message(None, Some("decrypt failed: peer alice sent garbage")),
        "decrypt failed …"
    );
    assert_eq!(
        report::panic_message(None, Some("byte index 4 is out of bounds of `hello there`")),
        "byte index 4 is out of bounds of …"
    );
    assert_eq!(
        report::panic_message(None, Some("index out of bounds")),
        "index out of bounds"
    );
    assert_eq!(report::panic_message(None, None), "(no message)");
}

#[test]
fn source_paths_lose_the_builders_home() {
    assert_eq!(report::trim_path("src/crash/mod.rs"), "src/crash/mod.rs");
    assert_eq!(
        report::trim_path(
            "/home/someone/.cargo/registry/src/index.crates.io-1949cf8c6b5b557f/tokio-1.48.0/src/runtime/park.rs"
        ),
        "tokio-1.48.0/src/runtime/park.rs"
    );
    assert_eq!(
        report::trim_path("C:\\Users\\someone\\proj\\src\\lib.rs"),
        "proj/src/lib.rs"
    );
    assert_eq!(
        report::trim_path("/rustc/ac68faa20abcdef/library/core/src/option.rs"),
        "library/core/src/option.rs"
    );
}

#[test]
fn the_log_splits_back_into_entries_and_stays_small() {
    let dir = scratch("log");
    for i in 0..400 {
        report::append(
            &dir,
            &format!("== entry {i}\nCrashed: something\n  with a line of detail that pads it out somewhat\n"),
        );
    }
    let size = std::fs::metadata(dir.join(report::LOG)).unwrap().len();
    assert!(size <= 64 * 1024, "capped, is {size}");
    let latest = report::latest(&dir, 3);
    assert_eq!(latest.len(), 3);
    assert!(
        latest[0].starts_with("== entry 399"),
        "newest first: {}",
        latest[0]
    );
    assert!(latest[2].starts_with("== entry 397"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_notice_is_handed_over_once() {
    let dir = scratch("notice");
    assert_eq!(report::take_unseen(&dir), None);
    report::set_unseen(&dir, "Sona did not close properly last time.");
    assert_eq!(
        report::take_unseen(&dir).as_deref(),
        Some("Sona did not close properly last time.")
    );
    assert_eq!(report::take_unseen(&dir), None);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A second claim while the first is held — what a second launch would do — is told the
/// file is busy, and the holder's page is left exactly as it was. Once the holder lets
/// go, the next claim reads the page back. (The same across processes is in
/// `live_tests::a_live_run_is_neither_reported_nor_overwritten`.)
#[test]
fn a_held_sentinel_is_busy_and_untouched() {
    let dir = scratch("claim");
    let sentinel::Claim::Claimed { file, previous } = sentinel::claim(&dir) else {
        panic!("first claim");
    };
    assert!(previous.is_none(), "nothing there yet");
    let ptr = sentinel::begin(&file, "0.1.68").expect("mapped");
    // SAFETY: a fresh page-long mapping; this test is its only user.
    let page = unsafe { &*ptr };
    push_step(page, super::now_secs(), "test: holding");
    let before = std::fs::read(dir.join(sentinel::FILE)).unwrap();

    assert!(matches!(sentinel::claim(&dir), sentinel::Claim::Busy));
    assert_eq!(std::fs::read(dir.join(sentinel::FILE)).unwrap(), before);

    // What the end of the holding process does: the mapping goes (on Linux the lock
    // lives as long as the mapping does), then the file.
    // SAFETY: nothing uses `page` past here.
    unsafe { sentinel::unmap(ptr) };
    drop(file);
    // Retried briefly: a child that another test in this process is starting holds a
    // copy of every descriptor from its fork until its exec, and with it the lock.
    let mut tries = 0;
    let previous = loop {
        match sentinel::claim(&dir) {
            sentinel::Claim::Claimed { previous, .. } => break previous,
            sentinel::Claim::Busy if tries < 50 => {
                tries += 1;
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            sentinel::Claim::Busy => panic!("still busy a second after the holder let go"),
            sentinel::Claim::Failed(e) => panic!("claim after the holder let go: {e}"),
        }
    };
    let previous = previous.expect("the page it left");
    assert_eq!(previous.version.get(), "0.1.68");
    assert_eq!(previous.steps(1)[0].1, "test: holding");
    assert_eq!(report::classify(&previous, false), Some(Ending::Unknown));
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(windows)]
#[test]
fn an_image_with_no_name_is_named_by_where_it_is() {
    let mut buf = [0u8; 40];
    let n = super::windows::image_at(0x7ff6_a1b2_0000, &mut buf);
    assert_eq!(&buf[..n], b"image@0x7ff6a1b20000");
    let mut short = [0u8; 10];
    assert_eq!(
        super::windows::image_at(0x7ff6_a1b2_0000, &mut short),
        10,
        "cut, not overrun"
    );
}

#[test]
fn modules_of_interest_are_matched_by_name_or_vendor_folder() {
    use super::modules::of_interest;
    assert!(of_interest(
        "C:\\ProgramData\\A-Volute\\A-Volute.28054DF1F58B4\\Modules\\ScheduledModules\\x64\\AudioDevProps2.dll"
    ));
    assert!(of_interest(
        "C:\\ProgramData\\A-Volute\\A-Volute.SonicStudio3\\Modules\\ScheduledModules\\x64\\ProductInfo.dll"
    ));
    assert!(of_interest("C:\\Windows\\System32\\SS3DevProps.dll"));
    assert!(!of_interest("C:\\Windows\\System32\\ntdll.dll"));
    assert!(!of_interest("C:\\Program Files\\Other\\ProductInfo.dll"));
}
