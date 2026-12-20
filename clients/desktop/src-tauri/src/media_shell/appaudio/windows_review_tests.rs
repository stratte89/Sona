//! What an independent review of this code found, each held to real captures: system
//! audio switched on and off over a ticked application, a capture that dies late in its
//! re-creation cycle, one that will not stop, a re-creation that fails, and a process
//! snapshot that cannot be taken.

use std::sync::atomic::{AtomicBool, Ordering};

use client_core::media::ScreenAudioSource;

use super::super::super::capture::{inject, REFRESH_FOR_TESTS};
use super::super::super::union::REFUSALS;
use super::*;
use crate::media_shell::appaudio::{bind, set_apps, set_system, stopped};

/// Undoes injected failures, the pretended build and the refresh interval.
struct Injected;

impl Drop for Injected {
    fn drop(&mut self) {
        inject::clear();
        super::super::super::BUILD_FOR_TESTS.store(0, Ordering::Relaxed);
        REFRESH_FOR_TESTS.store(0, Ordering::Relaxed);
        stopped();
    }
}

fn level_of(frame: &[i16], hz: f64) -> f64 {
    let x: Vec<f64> = frame
        .chunks_exact(2)
        .map(|p| p[0] as f64 / 32768.0)
        .collect();
    level(&x, RATE, hz)
}

/// A ticked application, with system audio switched on and off over it six times on the
/// app-by-app route: its sound throughout, at its level — not lost to a capture refused
/// because the tick's own capture of the same tree was still open, not doubled — and
/// never refused.
#[test]
fn switching_system_audio_over_a_ticked_application_keeps_it() {
    let _engine = engine();
    let _com = Com::enter();
    if !have_output("review/switch") {
        return;
    }
    let _undo = Injected;
    super::super::super::BUILD_FOR_TESTS.store(19_045, Ordering::Relaxed);
    let player = Player::elsewhere(SHARED_HZ);
    player.wait_until_playing();
    let refusals = REFUSALS.load(Ordering::Relaxed);
    let mut source = crate::media_shell::SystemAudioSource::new();
    bind(Arc::new(AtomicBool::new(false)));
    set_apps(vec![id_of(player.pid)]).expect("the player could not be ticked");
    let started = Instant::now();
    let (mut k, mut last_heard, mut hole, mut loudest) = (0u32, None, Duration::ZERO, 0f64);
    let mut window: Vec<i16> = Vec::new();
    while started.elapsed() < Duration::from_secs(14) {
        let second = started.elapsed().as_secs();
        set_system(second >= 2 && second % 4 < 2);
        let mut frame = [0i16; SCREEN_AUDIO_SAMPLES];
        if source.read_frame(&mut frame) {
            window.extend_from_slice(&frame);
        }
        // Judged a fifth of a second at a time.
        if k % 10 == 9 {
            let now = started.elapsed();
            let l = level_of(&window, SHARED_HZ);
            if l >= PRESENT * AMPLITUDE {
                if let Some(then) = last_heard {
                    hole = hole.max(now - then);
                }
                last_heard = Some(now);
                loudest = loudest.max(l);
            }
            window.clear();
        }
        k += 1;
        let due = started + Duration::from_millis(20) * k;
        std::thread::sleep(due.saturating_duration_since(Instant::now()));
    }
    let refused = REFUSALS.load(Ordering::Relaxed) - refusals;
    eprintln!(
        "review/switch: longest stretch without the ticked application {hole:?}, loudest fifth of a second {:.1} dBFS (played at {:.1}), refusals {refused}",
        db(loudest),
        db(AMPLITUDE)
    );
    assert_eq!(refused, 0, "a capture was refused while switching");
    assert!(
        hole < Duration::from_millis(1000),
        "the ticked application went missing for {hole:?}"
    );
    assert!(
        db(loudest) < db(AMPLITUDE) + 1.5,
        "the ticked application was sent twice: {:.1} dBFS",
        db(loudest)
    );
}

/// Through `reconcile`, with a ticked application, for `span`; what it reported.
fn passes(captures: &mut Captures, mixer: &Mixer, want: &Want, span: Duration) -> Vec<Outcome> {
    let started = Instant::now();
    let mut seen = Vec::new();
    while started.elapsed() < span {
        seen.push(captures.reconcile(want));
        let mut frame = [0i16; SCREEN_AUDIO_SAMPLES];
        for _ in 0..12 {
            mixer.mix(&mut frame);
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    seen
}

fn ticked(pid: u32) -> Want {
    Want {
        everything_else: false,
        by_app: false,
        apps: vec![id_of(pid)],
    }
}

/// A stream that breaks late in its re-creation cycle is an ended capture: reported, not
/// revived into a feed the mix has dropped.
#[test]
fn a_capture_that_dies_is_reported_not_revived_by_a_refresh() {
    let _engine = engine();
    let _com = Com::enter();
    if !have_output("review/dies") {
        return;
    }
    let _undo = Injected;
    let player = Player::elsewhere(SHARED_HZ);
    player.wait_until_playing();
    REFRESH_FOR_TESTS.store(2000, Ordering::Relaxed);
    // 1.2 s in: past nothing yet, and well before 1.6 s, when a dead (so "quiet")
    // capture would have come due for re-creation.
    inject::FAIL_STREAM_AFTER.store(120, Ordering::Relaxed);
    let mixer = Arc::new(Mixer::default());
    let mut captures = Captures::new(mixer.clone());
    let want = ticked(player.pid);
    let seen = passes(&mut captures, &mixer, &want, Duration::from_secs(3));
    let failed: Vec<_> = seen.iter().flat_map(|o| o.failed.clone()).collect();
    eprintln!("review/dies: reported {failed:?}");
    assert!(
        failed
            .iter()
            .any(|(_, why)| why.contains("the stream broke")),
        "a capture that died was never reported: {failed:?}"
    );
}

/// A capture that will not stop is left behind after a second, not waited on for ever.
#[test]
fn a_capture_that_will_not_stop_is_left_behind() {
    let _engine = engine();
    let _com = Com::enter();
    if !have_output("review/stuck") {
        return;
    }
    let _undo = Injected;
    let player = Player::elsewhere(SHARED_HZ);
    player.wait_until_playing();
    let mixer = Arc::new(Mixer::default());
    let tap = ProcTap::open(player.pid, Mode::Include, &mixer).expect("capture did not open");
    inject::SLOW_STOP.store(true, Ordering::Relaxed);
    let asked = Instant::now();
    drop(tap);
    let took = asked.elapsed();
    eprintln!("review/stuck: dropping a capture that takes 5 s to stop returned after {took:?}");
    inject::SLOW_STOP.store(false, Ordering::Relaxed);
    std::thread::sleep(Duration::from_secs(5));
    assert!(took < Duration::from_millis(1500), "waited {took:?}");
}

/// A re-creation that fails costs one fresh start, not the application.
#[test]
fn a_failed_refresh_is_one_fresh_start_not_a_lost_application() {
    let _engine = engine();
    let _com = Com::enter();
    if !have_output("review/refresh") {
        return;
    }
    let _undo = Injected;
    let player = Player::elsewhere(SHARED_HZ);
    player.wait_until_playing();
    REFRESH_FOR_TESTS.store(1500, Ordering::Relaxed);
    inject::REFUSE_REFRESH.store(true, Ordering::Relaxed);
    let mixer = Arc::new(Mixer::default());
    let mut captures = Captures::new(mixer.clone());
    let want = ticked(player.pid);
    let seen = passes(&mut captures, &mixer, &want, Duration::from_secs(4));
    let failed: Vec<_> = seen.iter().flat_map(|o| o.failed.clone()).collect();
    let (pcm, _, _) = listen(&mut captures, &mixer, &want, Duration::from_secs(1));
    let l = level(&channel(&pcm, 0), RATE, SHARED_HZ);
    eprintln!(
        "review/refresh: injected refusal consumed: {}; failures {failed:?}; afterwards {:.1} dBFS",
        !inject::REFUSE_REFRESH.load(Ordering::Relaxed),
        db(l)
    );
    assert!(
        !inject::REFUSE_REFRESH.load(Ordering::Relaxed),
        "no re-creation happened"
    );
    assert!(
        failed.is_empty(),
        "a failed re-creation lost the application: {failed:?}"
    );
    assert!(l >= PRESENT * AMPLITUDE, "the application is not back");
}

/// A process snapshot that cannot be taken is no information: nothing is reported gone,
/// nothing is dropped, and the list of applications is an error rather than everything
/// with nothing told apart as ours.
#[test]
fn a_failed_snapshot_is_no_information_not_everything_gone() {
    let _engine = engine();
    let _com = Com::enter();
    if !have_output("review/snapshot") {
        return;
    }
    let _undo = Injected;
    let player = Player::elsewhere(SHARED_HZ);
    player.wait_until_playing();
    let mixer = Arc::new(Mixer::default());
    let mut captures = Captures::new(mixer.clone());
    let want = ticked(player.pid);
    passes(&mut captures, &mixer, &want, Duration::from_millis(500));
    inject::FAIL_SNAPSHOT.store(true, Ordering::Relaxed);
    let seen = passes(&mut captures, &mixer, &want, Duration::from_secs(1));
    let listed = candidates();
    inject::FAIL_SNAPSHOT.store(false, Ordering::Relaxed);
    let reported: Vec<_> = seen
        .iter()
        .filter(|o| !o.gone.is_empty() || !o.failed.is_empty())
        .map(|o| format!("{o:?}"))
        .collect();
    eprintln!(
        "review/snapshot: with no snapshot: reported {reported:?}, still capturing {}, the list {:?}",
        captures.taps.len(),
        listed.as_ref().map(|r| r.len())
    );
    assert!(reported.is_empty(), "{reported:?}");
    assert_eq!(
        captures.taps.len(),
        1,
        "the ticked application's capture was dropped"
    );
    assert!(
        listed.is_err(),
        "the list was offered without a process table"
    );
}
