//! What the audio engine actually delivers to a process loopback capture, observed on a
//! real machine: the format and cadence `capture` assumes, a target that is silent or
//! has no audio at all, a target that exits mid-capture, and many starts and stops.
//!
//! Mostly observations, printed for the log; the assertions are only for what the code
//! depends on.

use std::sync::atomic::Ordering;

use super::*;

/// Everything a [`Tally`] holds, at one moment.
#[derive(Clone, Copy, Debug, Default)]
struct Seen {
    packets: u64,
    frames: u64,
    heard: u64,
    silent: u64,
    gaps: u64,
    idle: u64,
    smallest: u32,
    largest: u32,
}

impl Seen {
    fn of(t: &Tally) -> Seen {
        let get = |a: &std::sync::atomic::AtomicU64| a.load(Ordering::Relaxed);
        let smallest = t.smallest.load(Ordering::Relaxed);
        Seen {
            packets: get(&t.packets),
            frames: get(&t.frames),
            heard: get(&t.heard),
            silent: get(&t.silent),
            gaps: get(&t.gaps),
            idle: get(&t.idle),
            smallest: if smallest == u32::MAX { 0 } else { smallest },
            largest: t.largest.load(Ordering::Relaxed),
        }
    }

    fn since(self, then: Seen) -> Seen {
        Seen {
            packets: self.packets - then.packets,
            frames: self.frames - then.frames,
            heard: self.heard - then.heard,
            silent: self.silent - then.silent,
            gaps: self.gaps - then.gaps,
            idle: self.idle - then.idle,
            ..self
        }
    }
}

/// The format the stream was opened with, and what arrives: 48 kHz of frames per second
/// of wall time, in packets of what size, how often, with what flags — and a 440 Hz
/// tone coming out at 440 Hz on both channels, which a wrong rate, channel count or
/// sample format could not do.
#[test]
fn format_and_cadence_of_a_capture() {
    let _engine = engine();
    // Multithreaded, as the capture side's own thread is; cpal, asked first, would make
    // this thread single-threaded.
    let _com = Com::enter();
    if !have_output("format") {
        return;
    }
    let shared = Player::elsewhere(SHARED_HZ);
    shared.wait_until_playing();
    let mixer = Arc::new(Mixer::default());
    let tap = ProcTap::open(shared.pid, Mode::Include, &mixer).expect("capture did not open");
    let opened = Instant::now();
    let pcm = read_mix(&mixer, Duration::from_secs(3));
    let secs = opened.elapsed().as_secs_f64();
    let seen = Seen::of(&tap.tally);
    let converted = tap.tally.converted.load(Ordering::Relaxed);
    drop(tap);
    let (left, right) = (channel(&pcm, 0), channel(&pcm, 1));
    // Where 440 Hz would land if the engine delivered 44.1 kHz into a 48 kHz reading.
    let misread = SHARED_HZ * RATE / 44_100.0;
    let (l, r, wrong) = (
        level(&left, RATE, SHARED_HZ),
        level(&right, RATE, SHARED_HZ),
        level(&left, RATE, misread),
    );
    let fps = seen.frames as f64 / secs;
    eprintln!(
        "format: opened {} the engine's conversion; over {secs:.2} s: {} packets ({:.1}/s) of {}–{} frames (mean {:.0}), {fps:.0} frames/s, {} audible, {} silent, {} after a gap, {} idle waits; 440 Hz left {:.1} dBFS, right {:.1}, at {misread:.0} Hz {:.1}",
        if converted { "with" } else { "WITHOUT" },
        seen.packets,
        seen.packets as f64 / secs,
        seen.smallest,
        seen.largest,
        seen.frames as f64 / seen.packets.max(1) as f64,
        seen.heard,
        seen.silent,
        seen.gaps,
        seen.idle,
        db(l),
        db(r),
        db(wrong),
    );
    assert!(
        (fps - RATE).abs() < RATE * 0.05,
        "{fps:.0} frames a second, not 48 000: the stream is not running at the rate it was opened at"
    );
    assert!(
        l >= PRESENT * AMPLITUDE && r >= PRESENT * AMPLITUDE,
        "the tone is not where 48 kHz 16-bit stereo puts it: left {:.1}, right {:.1} dBFS",
        db(l),
        db(r)
    );
}

/// A ticked application that is quiet — playing digital silence, or with no audio stream
/// at all, as a paused player may be — must still open: a tick is not lost for pausing.
/// What the engine sends meanwhile is printed.
#[test]
fn a_target_that_plays_silence_or_nothing() {
    let _engine = engine();
    // Multithreaded, as the capture side's own thread is; cpal, asked first, would make
    // this thread single-threaded.
    let _com = Com::enter();
    if !have_output("silence") {
        return;
    }
    let silent = Player::elsewhere(0.0);
    let mute = Player::elsewhere(-1.0);
    silent.wait_until_playing();
    std::thread::sleep(Duration::from_millis(500));
    let mixer = Arc::new(Mixer::default());
    for (what, player) in [
        ("plays digital silence", &silent),
        ("has no audio stream", &mute),
    ] {
        let tap = ProcTap::open(player.pid, Mode::Include, &mixer)
            .unwrap_or_else(|e| panic!("a target that {what} could not be captured: {e}"));
        let pcm = read_mix(&mixer, Duration::from_secs(2));
        let seen = Seen::of(&tap.tally);
        eprintln!(
            "silence: a target that {what}: {seen:?}; {} samples mixed, loudest {}; ended: {}",
            pcm.len(),
            pcm.iter().map(|v| v.unsigned_abs()).max().unwrap_or(0),
            tap.ended()
        );
        assert!(
            !tap.ended(),
            "the capture of a target that {what} ended: {}",
            tap.error()
        );
        assert_eq!(seen.heard, 0, "sound was heard from a target that {what}");
    }
}

/// The shared application exits. What the engine does with the capture afterwards is
/// printed; what a share depends on is asserted: nothing is heard from it, and
/// `reconcile` notices within a pass and reports the application gone.
#[test]
fn a_target_that_exits() {
    let _engine = engine();
    // Multithreaded, as the capture side's own thread is; cpal, asked first, would make
    // this thread single-threaded.
    let _com = Com::enter();
    if !have_output("exit") {
        return;
    }
    let mixer = Arc::new(Mixer::default());

    // The engine: a bare capture, its target killed under it.
    let mut first = Player::elsewhere(SHARED_HZ);
    first.wait_until_playing();
    let bare = ProcTap::open(first.pid, Mode::Include, &mixer).expect("capture did not open");
    read_mix(&mixer, Duration::from_secs(1));
    let before = Seen::of(&bare.tally);
    assert!(
        before.heard > 0,
        "nothing was heard before the exit: {before:?}"
    );
    first.kill();
    read_mix(&mixer, Duration::from_secs(2));
    let after = Seen::of(&bare.tally).since(before);
    eprintln!(
        "exit: in the 2 s after its target exited a capture got {after:?}; ended: {}",
        if bare.ended() {
            bare.error()
        } else {
            "no".into()
        }
    );
    drop(bare);

    // A share: the same, through `reconcile`.
    let mut second = Player::elsewhere(SHARED_HZ);
    second.wait_until_playing();
    let mut captures = Captures::new(mixer.clone());
    let id = id_of(second.pid);
    let want = Want {
        everything_else: false,
        by_app: false,
        apps: vec![id.clone()],
    };
    let (pcm, _, notes) = listen(&mut captures, &mixer, &want, Duration::from_secs(1));
    assert!(
        notes.is_empty() && !pcm.is_empty(),
        "nothing to begin with: {notes:?}"
    );
    second.kill();
    let killed = Instant::now();
    let mut noticed = None;
    while noticed.is_none() && killed.elapsed() < Duration::from_secs(3) {
        if captures.reconcile(&want).gone.contains(&id) {
            noticed = Some(killed.elapsed());
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    eprintln!("exit: reconcile reported the application gone after {noticed:?}");
    // One packet, not none: the count before the kill and the kill itself are two
    // moments, and a 10 ms packet of the still-playing tone can land between them. On
    // Windows 10 it did, once in fourteen runs.
    assert!(
        after.heard <= 1,
        "sound was heard from a process that had exited: {after:?}"
    );
    assert!(
        noticed.is_some_and(|t| t < Duration::from_secs(1)),
        "an application that exited was not reported gone within a second: {noticed:?}"
    );
}

/// One process tree captured twice at once, and captured again the moment its capture
/// is dropped. The first is only printed: Server 2022 refuses it, Server 2025 allows it,
/// and nothing here does it on purpose. The second must work everywhere — it is an
/// application unticked and ticked again.
#[test]
fn one_target_captured_twice_and_again_at_once() {
    let _engine = engine();
    // Multithreaded, as the capture side's own thread is; cpal, asked first, would make
    // this thread single-threaded.
    let _com = Com::enter();
    if !have_output("again") {
        return;
    }
    let shared = Player::elsewhere(SHARED_HZ);
    shared.wait_until_playing();
    let mixer = Arc::new(Mixer::default());
    let first = ProcTap::open(shared.pid, Mode::Include, &mixer).expect("capture did not open");
    let second = ProcTap::open(shared.pid, Mode::Include, &mixer);
    eprintln!(
        "again: a second capture of a process tree already being captured: {}",
        match &second {
            Ok(_) => "opened".to_string(),
            Err(e) => format!("refused ({e})"),
        }
    );
    drop(second);
    drop(first);
    let mut failed = Vec::new();
    for _ in 0..10 {
        match ProcTap::open(shared.pid, Mode::Include, &mixer) {
            Ok(tap) => {
                std::thread::sleep(Duration::from_millis(30));
                drop(tap);
            }
            Err(e) => failed.push(e),
        }
    }
    assert!(
        failed.is_empty(),
        "a capture opened the moment the one before it was dropped failed: {failed:?}"
    );
}

/// Fifty captures opened and dropped, alternating one application and everything but
/// this process: none hangs, none fails, and no thread or handle is left behind.
#[test]
fn fifty_starts_and_stops_leave_nothing_behind() {
    let _engine = engine();
    // Multithreaded, as the capture side's own thread is; cpal, asked first, would make
    // this thread single-threaded.
    let _com = Com::enter();
    if !have_output("fifty") {
        return;
    }
    let shared = Player::elsewhere(SHARED_HZ);
    shared.wait_until_playing();
    let mixer = Arc::new(Mixer::default());
    // One round first, so that whatever the engine sets up once per process is not
    // counted as a leak.
    drop(ProcTap::open(shared.pid, Mode::Include, &mixer));
    drop(ProcTap::open(std::process::id(), Mode::Exclude, &mixer));
    std::thread::sleep(Duration::from_millis(500));
    // Activation on its own, and then the same streams with nothing of ours around them,
    // so that what Windows keeps can be told apart from what this code keeps.
    let bare = handle_count();
    for _ in 0..50 {
        // SAFETY: COM is initialised on this thread (`_com`).
        drop(unsafe { activate(shared.pid, Mode::Include) });
    }
    let activated = handle_count();
    for i in 0..50 {
        let (pid, mode) = if i % 2 == 0 {
            (shared.pid, Mode::Include)
        } else {
            (std::process::id(), Mode::Exclude)
        };
        // SAFETY: as above.
        let _ = unsafe { bare_stream(pid, mode, Some(Duration::from_millis(20))) };
    }
    std::thread::sleep(Duration::from_secs(1));
    let streamed = handle_count();
    let windows_keeps = streamed.saturating_sub(activated);
    eprintln!(
        "fifty: handles: fifty activations alone {bare} → {activated}; fifty bare streams started and stopped {activated} → {streamed}"
    );
    let (threads, handles) = (thread_count(), handle_count());
    let (mut slowest, mut total, mut failed) = (Duration::ZERO, Duration::ZERO, Vec::new());
    for i in 0..50 {
        let (pid, mode) = if i % 2 == 0 {
            (shared.pid, Mode::Include)
        } else {
            (std::process::id(), Mode::Exclude)
        };
        let started = Instant::now();
        match ProcTap::open(pid, mode, &mixer) {
            Ok(tap) => {
                let took = started.elapsed();
                slowest = slowest.max(took);
                total += took;
                std::thread::sleep(Duration::from_millis(20));
                drop(tap);
            }
            Err(e) => failed.push(format!("{mode:?}: {e}")),
        }
    }
    // A capture thread sees its stop flag within one 200 ms wait.
    std::thread::sleep(Duration::from_secs(1));
    let mut frame = [0i16; SCREEN_AUDIO_SAMPLES];
    mixer.mix(&mut frame); // prunes the closed feeds
    let (threads_after, handles_after) = (thread_count(), handle_count());
    eprintln!(
        "fifty: opening took {:.0} ms on average, {:.0} ms at worst; threads {threads} → {threads_after}, handles {handles} → {handles_after}; failures {failed:?}",
        total.as_secs_f64() * 1000.0 / (50 - failed.len()).max(1) as f64,
        slowest.as_secs_f64() * 1000.0
    );
    assert!(failed.is_empty(), "captures failed to open: {failed:?}");
    assert!(
        slowest < Duration::from_secs(5),
        "a capture took {slowest:?} to open"
    );
    assert!(
        threads_after <= threads + 2,
        "capture threads were left running: {threads} → {threads_after}"
    );
    assert!(
        handles_after <= handles + windows_keeps + 20,
        "handles leaked beyond the {windows_keeps} Windows itself kept for the same streams: {handles} → {handles_after}"
    );
}

/// Threads of this process.
pub(super) fn thread_count() -> usize {
    let me = std::process::id();
    let mut n = 0;
    // SAFETY: the snapshot is iterated with a correctly sized entry and closed once.
    unsafe {
        let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) else {
            return 0;
        };
        let mut entry = THREADENTRY32 {
            dwSize: std::mem::size_of::<THREADENTRY32>() as u32,
            ..Default::default()
        };
        if Thread32First(snap, &mut entry).is_ok() {
            loop {
                if entry.th32OwnerProcessID == me {
                    n += 1;
                }
                if Thread32Next(snap, &mut entry).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snap);
    }
    n
}

/// Handles this process holds.
pub(super) fn handle_count() -> u32 {
    let mut n = 0u32;
    // SAFETY: a count into a local.
    unsafe {
        let _ = GetProcessHandleCount(GetCurrentProcess(), &mut n);
    }
    n
}
