//! "Everything except us" from one capture per application, and the facts it is built on:
//! how far a capture of one process tree reaches, whether two captures may overlap, and
//! what looking at every process and session costs.

use super::engine_behaviour::{handle_count, thread_count};
use super::*;

const CHILD_HZ: f64 = 700.0;

/// Find `parent`'s child running this binary, waiting for it to appear.
fn child_of(parent: u32) -> u32 {
    let deadline = Instant::now() + Duration::from_secs(10);
    let me = std::env::current_exe().expect("own path");
    let exe = me.file_name().map(|n| n.to_string_lossy().to_string());
    loop {
        if let Some((pid, _)) = processes()
            .iter()
            .find(|(_, p)| p.parent == parent && Some(&p.exe) == exe.as_ref())
        {
            return *pid;
        }
        assert!(Instant::now() < deadline, "{parent} never started a child");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// What a capture of `pid`'s tree hears of each tone, over two seconds.
fn hear(pid: u32, mode: Mode, tones: &[f64]) -> Result<Vec<f64>, String> {
    let mixer = Arc::new(Mixer::default());
    let tap = ProcTap::open(pid, mode, &mixer)?;
    let pcm = read_mix(&mixer, Duration::from_secs(2));
    drop(tap);
    let left = channel(&pcm, 0);
    Ok(tones.iter().map(|f| level(&left, RATE, *f)).collect())
}

/// A process, its child and its grandchild each play a tone; a capture of the head's
/// tree, and of the child's, are measured. Printed, and the answer the union is built on
/// is asserted: which generations an INCLUDE capture contains.
#[test]
fn how_far_a_capture_of_one_process_tree_reaches() {
    let _engine = engine();
    // Multithreaded, as the capture side's own thread is; cpal, asked first, would make
    // this thread single-threaded.
    let _com = Com::enter();
    if !have_output("reach") {
        return;
    }
    let tones = [SHARED_HZ, CHILD_HZ, GRANDCHILD_HZ];
    let head = Player::family(&tones);
    let child = child_of(head.pid);
    let grandchild = child_of(child);
    for pid in [head.pid, child, grandchild] {
        wait_for_session(pid, || None);
    }
    let [h, c, g] = <[f64; 3]>::try_from(
        hear(head.pid, Mode::Include, &tones).expect("capture of the head did not open"),
    )
    .unwrap();
    eprintln!(
        "reach: a capture of a process's tree: the process {:.1} dBFS, its child {:.1}, its grandchild {:.1}",
        db(h),
        db(c),
        db(g)
    );
    let [_, c2, g2] = <[f64; 3]>::try_from(
        hear(child, Mode::Include, &tones).expect("capture of the child did not open"),
    )
    .unwrap();
    eprintln!(
        "reach: a capture of the child's tree: the child {:.1} dBFS, its child {:.1}",
        db(c2),
        db(g2)
    );

    // Two captures whose trees overlap, at once: the head's (which contains the child)
    // and the child's.
    let mixer = Arc::new(Mixer::default());
    let outer = ProcTap::open(head.pid, Mode::Include, &mixer);
    let inner = ProcTap::open(child, Mode::Include, &mixer);
    eprintln!(
        "reach: the head's tree and the child's at once: {} / {}",
        outer
            .as_ref()
            .map_or_else(|e| e.clone(), |_| "opened".into()),
        inner
            .as_ref()
            .map_or_else(|e| e.clone(), |_| "opened".into())
    );
    drop((outer, inner));

    assert!(
        h >= PRESENT * AMPLITUDE && c >= PRESENT * AMPLITUDE,
        "a capture of a process's tree is missing the process or its child"
    );
    assert_eq!(
        g >= PRESENT * AMPLITUDE,
        procs::INCLUDE_REACH >= 2,
        "the union is built on a capture of a tree {} its grandchildren; measured {:.1} dBFS",
        if procs::INCLUDE_REACH >= 2 {
            "reaching"
        } else {
            "not reaching"
        },
        db(g)
    );
}

/// Looking at every process and every audio session, as each pass of the union does.
#[test]
fn what_looking_at_every_process_and_session_costs() {
    let _engine = engine();
    let _com = Com::enter();
    if !have_output("cost") {
        return;
    }
    let _a = Player::elsewhere(SHARED_HZ);
    let _b = Player::elsewhere(OTHER_HZ);
    _a.wait_until_playing();
    _b.wait_until_playing();
    let (mut procs_t, mut sessions_t, mut n_procs, mut n_sessions) =
        (Duration::ZERO, Duration::ZERO, 0, 0);
    for _ in 0..20 {
        let t = Instant::now();
        n_procs = processes().len();
        procs_t += t.elapsed();
        let t = Instant::now();
        n_sessions = sessions().map(|s| s.len()).unwrap_or(0);
        sessions_t += t.elapsed();
    }
    eprintln!(
        "cost: the process table ({n_procs} processes) {:.2} ms, the audio sessions ({n_sessions}) {:.2} ms, a pass on average",
        procs_t.as_secs_f64() * 1000.0 / 20.0,
        sessions_t.as_secs_f64() * 1000.0 / 20.0
    );
}

const LAUNCHER_HZ: f64 = 520.0;
const GAME_HZ: f64 = 780.0;
const OUR_CHILD_HZ: f64 = 1250.0;
const LATE_HZ: f64 = 1600.0;

/// The level a tone was played at, in dBFS; a tone captured twice comes out 6 dB above.
fn played() -> f64 {
    db(AMPLITUDE)
}

/// "Everything except this app", built one application at a time, as Windows 10 gets it:
/// two independent players at the level they play (each once), a launcher and the game
/// it started at theirs (one capture between them), and nothing of this process — not
/// its own playout, not a child's, not a grandchild's. Then a player started mid-share
/// is picked up, and one that exits is let go.
#[test]
fn everything_but_us_app_by_app_is_every_other_application_once_and_none_of_ours() {
    let _engine = engine();
    let _com = Com::enter();
    if !have_output("byapp") {
        return;
    }
    let a = Player::elsewhere(SHARED_HZ);
    let b = Player::elsewhere(OTHER_HZ);
    let launcher = Player::family(&[LAUNCHER_HZ, GAME_HZ]);
    let game = child_of(launcher.pid);
    let our_child = Player::child(OUR_CHILD_HZ);
    let our_grandchild = Player::grandchild(GRANDCHILD_HZ);
    let (_ours, _) = tone(OURS_HZ).expect("this process cannot play");
    for p in [&a, &b, &launcher, &our_child, &our_grandchild] {
        p.wait_until_playing();
    }
    wait_for_session(game, || None);
    wait_for_session(std::process::id(), || None);

    let mixer = Arc::new(Mixer::default());
    let mut captures = Captures::new(mixer.clone());
    let want = Want {
        everything_else: true,
        by_app: true,
        apps: Vec::new(),
    };
    let (pcm, reads, notes) = listen(&mut captures, &mixer, &want, Duration::from_secs(4));
    let pids = captures.union.pids();
    let left = channel(&pcm, 0);
    let at = |f: f64| db(level(&left, RATE, f));
    eprintln!(
        "byapp: {} of {reads} reads had audio; capturing {pids:?} (players {} {}, launcher {}, its game {}); a {:.1}, b {:.1}, launcher {:.1}, game {:.1} | ours {:.1}, our child {:.1}, our grandchild {:.1} dBFS (played at {:.1})",
        pcm.len() / SCREEN_AUDIO_SAMPLES,
        a.pid,
        b.pid,
        launcher.pid,
        game,
        at(SHARED_HZ),
        at(OTHER_HZ),
        at(LAUNCHER_HZ),
        at(GAME_HZ),
        at(OURS_HZ),
        at(OUR_CHILD_HZ),
        at(GRANDCHILD_HZ),
        played()
    );
    assert!(notes.is_empty(), "reconcile reported: {notes:?}");
    for (what, hz) in [
        ("a player", SHARED_HZ),
        ("another player", OTHER_HZ),
        ("a launcher", LAUNCHER_HZ),
        ("the game it started", GAME_HZ),
    ] {
        assert!(
            (at(hz) - played()).abs() < 1.5,
            "{what} came out at {:.1} dBFS, played at {:.1}: missing, or captured twice",
            at(hz),
            played()
        );
    }
    for (what, hz) in [
        ("this process", OURS_HZ),
        ("a child of this process", OUR_CHILD_HZ),
        ("a grandchild of this process", GRANDCHILD_HZ),
    ] {
        assert!(
            at(hz) < played() - 40.0,
            "{what} is in everything except this app: {:.1} dBFS",
            at(hz)
        );
    }
    assert!(
        pids.contains(&launcher.pid) != pids.contains(&game),
        "the launcher and its game are not one capture: {pids:?}"
    );

    // A player that starts now.
    let late = Player::elsewhere(LATE_HZ);
    let started = Instant::now();
    let mut appeared = None;
    while started.elapsed() < Duration::from_secs(5) && appeared.is_none() {
        let (pcm, _, _) = listen(&mut captures, &mixer, &want, Duration::from_millis(200));
        if level(&channel_all(&pcm, 0), RATE, LATE_HZ) >= PRESENT * AMPLITUDE {
            appeared = Some(started.elapsed());
        }
    }
    eprintln!("byapp: a player started mid-share was heard {appeared:?} after it was started");
    assert!(
        appeared.is_some_and(|t| t < Duration::from_secs(3)),
        "a player started mid-share was not picked up: {appeared:?}"
    );

    // And one that exits is let go.
    let gone = a.pid;
    drop(a);
    let (_, _, notes) = listen(&mut captures, &mixer, &want, Duration::from_millis(600));
    assert!(notes.is_empty(), "reconcile reported: {notes:?}");
    assert!(
        !captures.union.pids().contains(&gone),
        "a player that exited is still captured"
    );
    drop(late);
}

/// One channel, full scale 1.0, all of it (no warm-up to skip in a short chunk).
fn channel_all(pcm: &[i16], ch: usize) -> Vec<f64> {
    pcm.chunks_exact(2)
        .map(|p| p[ch] as f64 / 32768.0)
        .collect()
}

/// Sets the refresh interval for as long as it lives.
struct Refreshing;

impl Refreshing {
    fn every(ms: u64) -> Refreshing {
        super::super::super::capture::REFRESH_FOR_TESTS
            .store(ms, std::sync::atomic::Ordering::Relaxed);
        Refreshing
    }
}

impl Drop for Refreshing {
    fn drop(&mut self) {
        super::super::super::capture::REFRESH_FOR_TESTS
            .store(0, std::sync::atomic::Ordering::Relaxed);
    }
}

/// A ticked application under a continuous tone, its capture re-created every 1.5 s as
/// it would be every ten minutes below build 26100: no crash, nothing left behind beyond
/// what Windows keeps for the same streams, the tone there in every second — and the
/// seam measured, against re-opening a capture into a new feed.
#[test]
fn a_capture_re_created_under_a_continuous_tone_leaves_no_hole() {
    let _engine = engine();
    let _com = Com::enter();
    if !have_output("refresh") {
        return;
    }
    let shared = Player::elsewhere(SHARED_HZ);
    shared.wait_until_playing();
    let mixer = Arc::new(Mixer::default());

    // What Windows itself keeps for twelve streams of this kind.
    let base = handle_count();
    for _ in 0..12 {
        // SAFETY: COM is initialised on this thread.
        let _ = unsafe { bare_stream(shared.pid, Mode::Include, Some(Duration::from_millis(20))) };
    }
    std::thread::sleep(Duration::from_secs(1));
    let windows_keeps = handle_count().saturating_sub(base);

    let refresh = Refreshing::every(1500);
    let mut captures = Captures::new(mixer.clone());
    let want = Want {
        everything_else: false,
        by_app: false,
        apps: vec![id_of(shared.pid)],
    };
    listen(&mut captures, &mixer, &want, Duration::from_secs(1));
    let (threads, handles) = (thread_count(), handle_count());
    let tally = captures
        .taps
        .values()
        .next()
        .map(|(tap, _)| tap.tally.clone())
        .expect("the ticked application is not being captured");
    let (frames_then, then) = (
        tally.frames.load(std::sync::atomic::Ordering::Relaxed),
        Instant::now(),
    );
    // Frame by frame: was there audio, and how loud was the tone in it.
    let (mut frames, mut dry, mut longest_dry, mut run, mut dips) = (0, 0, 0, 0, 0);
    let mut seconds = Vec::new();
    for _ in 0..16 {
        let (pcm, reads, notes) = listen(&mut captures, &mixer, &want, Duration::from_secs(1));
        assert!(notes.is_empty(), "reconcile reported: {notes:?}");
        let got = pcm.len() / SCREEN_AUDIO_SAMPLES;
        frames += reads;
        dry += reads - got;
        // `listen` leaves dry reads out; a second with any is a hole somewhere in it.
        run = if got < reads { run + reads - got } else { 0 };
        longest_dry = longest_dry.max(run);
        for f in pcm.chunks(SCREEN_AUDIO_SAMPLES) {
            if level(&channel_all(f, 0), RATE, SHARED_HZ) < AMPLITUDE / 2.0 {
                dips += 1;
            }
        }
        seconds.push(db(level(&channel_all(&pcm, 0), RATE, SHARED_HZ)));
    }
    let refreshes = tally.refreshes.load(std::sync::atomic::Ordering::Relaxed);
    let delivered = tally.frames.load(std::sync::atomic::Ordering::Relaxed) - frames_then;
    let expected = then.elapsed().as_secs_f64() * RATE;
    let lost_ms = (expected - delivered as f64) / RATE * 1000.0 / refreshes.max(1) as f64;
    drop(captures);
    drop(refresh);
    std::thread::sleep(Duration::from_secs(1));
    let (threads_after, handles_after) = (thread_count(), handle_count());
    eprintln!(
        "refresh: {refreshes} re-creations in 16 s; audio missing at each seam {lost_ms:.1} ms (bridged by the feed's cushion); {dry} of {frames} engine reads found nothing (longest run {longest_dry}, i.e. {} ms), {dips} frames with the tone under half its level; per second {seconds:.1?} dBFS (a seam mid-second drags a whole-second measurement down by its phase jump, not by level); threads {threads} → {threads_after}, handles {handles} → {handles_after} (Windows keeps {windows_keeps} for 12 bare streams)",
        longest_dry * 20
    );

    // Against that: how long a capture opened anew, into a feed of its own, takes to be
    // heard at all — what a refresh would cost without the feed handed over.
    let mut first_audio = Vec::new();
    for _ in 0..5 {
        let fresh = Arc::new(Mixer::default());
        let tap = ProcTap::open(shared.pid, Mode::Include, &fresh).expect("capture did not open");
        let mut frame = [0i16; SCREEN_AUDIO_SAMPLES];
        let started = Instant::now();
        let mut n = 0u32;
        while !fresh.mix(&mut frame) && started.elapsed() < Duration::from_secs(1) {
            n += 1;
            let due = started + Duration::from_millis(20) * n;
            std::thread::sleep(due.saturating_duration_since(Instant::now()));
        }
        first_audio.push(started.elapsed().as_millis());
        drop(tap);
    }
    eprintln!("refresh: for comparison, a capture opened into a new feed is first heard after {first_audio:?} ms");

    assert!(refreshes >= 8, "only {refreshes} re-creations in 16 s");
    assert!(
        seconds.iter().all(|s| *s >= db(PRESENT * AMPLITUDE)),
        "the tone was missing from a second: {seconds:.1?}"
    );
    assert_eq!(dry, 0, "the engine found nothing to send {dry} times");
    assert!(
        dips as u64 <= 3 * refreshes,
        "{dips} disturbed frames over {refreshes} seams"
    );
    assert!(
        threads_after <= threads + 2,
        "threads: {threads} → {threads_after}"
    );
    let per_stream = windows_keeps as f64 / 12.0;
    assert!(
        (handles_after as f64) <= handles as f64 + per_stream * refreshes as f64 + 20.0,
        "handles {handles} → {handles_after} over {refreshes} re-creations, beyond the {per_stream:.1} a stream Windows keeps"
    );
}
