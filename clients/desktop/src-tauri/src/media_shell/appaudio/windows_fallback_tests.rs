//! The fallbacks, run for real: each tier made to fail inside real captures (refused at
//! open, or open and deaf), with real tones playing, through the share's own entry point
//! (`SystemAudioSource`, as the call engine reads it) — and what takes over, how soon,
//! and what the call's status says.
//!
//! Every scenario reports how long the share went without the other application's sound
//! — from the start of the share, since a failure here happens at once or within the
//! deaf check's four seconds.

use std::sync::atomic::{AtomicBool, Ordering};

use client_core::media::ScreenAudioSource;

use super::super::super::capture::inject;
use super::*;
use crate::media_shell::appaudio::{bind, set_system, status, stopped, FORCED_FOR_TESTS};

/// Puts every injected failure, the pretended build and the forced tier back as they
/// were, however the test ends.
struct Injected;

impl Drop for Injected {
    fn drop(&mut self) {
        inject::clear();
        super::super::super::BUILD_FOR_TESTS.store(0, Ordering::Relaxed);
        FORCED_FOR_TESTS.store(0, Ordering::Relaxed);
        stopped();
    }
}

/// What one share heard of two tones over time.
struct Trace {
    /// When the other application was first heard, from the start of the share.
    first: Option<Duration>,
    /// The longest stretch, after it was first heard, without it.
    longest_hole: Duration,
    /// Its level and ours over the last two seconds, dBFS.
    other: f64,
    ours: f64,
    /// The route, as the call's status reports it, at the end.
    route: (&'static str, Option<String>),
}

/// Share system audio for `span` through the engine's own reader, 20 ms a frame.
fn share(span: Duration, other_hz: f64) -> Trace {
    let mut source = crate::media_shell::SystemAudioSource::new();
    bind(Arc::new(AtomicBool::new(false)));
    set_system(true);
    let started = Instant::now();
    let (mut first, mut last_heard, mut longest_hole) = (None, None, Duration::ZERO);
    let mut tail: Vec<i16> = Vec::new();
    let mut k = 0u32;
    while started.elapsed() < span {
        let mut frame = [0i16; SCREEN_AUDIO_SAMPLES];
        let got = source.read_frame(&mut frame);
        let now = started.elapsed();
        if got && level(&channel_all(&frame, 0), RATE, other_hz) >= PRESENT * AMPLITUDE {
            first.get_or_insert(now);
            if let Some(then) = last_heard {
                longest_hole = longest_hole.max(now - then);
            }
            last_heard = Some(now);
        }
        if span.saturating_sub(now) <= Duration::from_secs(2) {
            tail.extend_from_slice(&frame);
        }
        k += 1;
        let due = started + Duration::from_millis(20) * k;
        std::thread::sleep(due.saturating_duration_since(Instant::now()));
    }
    let route = status();
    let left = channel_all(&tail, 0);
    let trace = Trace {
        first,
        longest_hole,
        other: db(level(&left, RATE, other_hz)),
        ours: db(level(&left, RATE, OURS_HZ)),
        route,
    };
    stopped();
    // Let this session's capture side wind down before the next one starts.
    std::thread::sleep(Duration::from_secs(2));
    trace
}

fn channel_all(pcm: &[i16], ch: usize) -> Vec<f64> {
    pcm.chunks_exact(2)
        .map(|p| p[ch] as f64 / 32768.0)
        .collect()
}

fn say(what: &str, t: &Trace) {
    eprintln!(
        "fallback: {what}: route {:?} ({:?}); the other application first heard after {:?}, longest hole after that {:?}; at the end other {:.1} dBFS, ours {:.1}",
        t.route.0, t.route.1, t.first, t.longest_hole, t.other, t.ours
    );
}

/// Exclude refused at open (Windows 11's first tier): app by app takes over within the
/// same share; the other application is there, this process is not, and the status says
/// which way and why.
#[test]
fn an_exclude_capture_refused_at_open_hands_over_to_app_by_app() {
    let _engine = engine();
    let _com = Com::enter();
    if !have_output("fallback/refused") {
        return;
    }
    let _undo = Injected;
    super::super::super::BUILD_FOR_TESTS.store(26_100, Ordering::Relaxed);
    inject::REFUSE_EXCLUDE.store(true, Ordering::Relaxed);
    let other = Player::elsewhere(SHARED_HZ);
    let (_ours, _) = tone(OURS_HZ).expect("this process cannot play");
    other.wait_until_playing();
    let t = share(Duration::from_secs(5), SHARED_HZ);
    say("exclude refused at open", &t);
    assert_eq!(t.route.0, "byapp");
    assert!(
        t.route
            .1
            .as_deref()
            .is_some_and(|w| w.contains("injected failure")),
        "the reason does not say the single capture failed: {:?}",
        t.route.1
    );
    assert!(
        t.other > db(PRESENT * AMPLITUDE),
        "the other application is missing"
    );
    assert!(t.ours < t.other - 40.0, "this process is in the share");
}

/// Exclude opened but deaf — delivering silence while another application is audibly
/// playing: detected, and app by app takes over.
#[test]
fn a_deaf_exclude_capture_is_noticed_and_app_by_app_takes_over() {
    let _engine = engine();
    let _com = Com::enter();
    if !have_output("fallback/deaf") {
        return;
    }
    let _undo = Injected;
    super::super::super::BUILD_FOR_TESTS.store(26_100, Ordering::Relaxed);
    inject::DEAF_EXCLUDE.store(true, Ordering::Relaxed);
    let other = Player::elsewhere(SHARED_HZ);
    let (_ours, _) = tone(OURS_HZ).expect("this process cannot play");
    other.wait_until_playing();
    let t = share(Duration::from_secs(10), SHARED_HZ);
    say("exclude deaf", &t);
    assert_eq!(t.route.0, "byapp");
    assert!(
        t.other > db(PRESENT * AMPLITUDE),
        "the other application is missing"
    );
    assert!(t.ours < t.other - 40.0, "this process is in the share");
}

/// App by app unable to capture anything while another application audibly plays: the
/// output device and its canceller take over, and the tone arrives that way.
#[test]
fn app_by_app_capturing_nothing_hands_over_to_the_output_device() {
    let _engine = engine();
    let _com = Com::enter();
    if !have_output("fallback/byapp-deaf") {
        return;
    }
    let _undo = Injected;
    super::super::super::BUILD_FOR_TESTS.store(19_045, Ordering::Relaxed);
    inject::REFUSE_INCLUDE.store(true, Ordering::Relaxed);
    let other = Player::elsewhere(SHARED_HZ);
    other.wait_until_playing();
    let t = share(Duration::from_secs(10), SHARED_HZ);
    say("app by app capturing nothing", &t);
    assert_eq!(t.route.0, "endpoint");
    assert!(
        t.other > db(PRESENT * AMPLITUDE),
        "the other application did not arrive through the output device"
    );
}

/// One application of several failing to open: the others are captured, and the route
/// does not fail over.
#[test]
fn one_application_failing_on_app_by_app_leaves_the_others() {
    let _engine = engine();
    let _com = Com::enter();
    if !have_output("fallback/one-fails") {
        return;
    }
    let _undo = Injected;
    super::super::super::BUILD_FOR_TESTS.store(19_045, Ordering::Relaxed);
    let refused = Player::elsewhere(SHARED_HZ);
    let kept = Player::elsewhere(OTHER_HZ);
    refused.wait_until_playing();
    kept.wait_until_playing();
    inject::REFUSE_PID.store(refused.pid, Ordering::Relaxed);
    let t = share(Duration::from_secs(7), OTHER_HZ);
    say("one application refused", &t);
    assert_eq!(t.route.0, "byapp", "the route failed over: {:?}", t.route);
    assert!(
        t.other > db(PRESENT * AMPLITUDE),
        "the other application is missing"
    );
}

/// `SONA_SHARE_AUDIO=exclude`, failing: straight to the output device, not app by app,
/// as documented.
#[test]
fn a_forced_exclude_that_fails_goes_to_the_output_device() {
    let _engine = engine();
    let _com = Com::enter();
    if !have_output("fallback/forced-exclude") {
        return;
    }
    let _undo = Injected;
    FORCED_FOR_TESTS.store(3, Ordering::Relaxed);
    inject::REFUSE_EXCLUDE.store(true, Ordering::Relaxed);
    let other = Player::elsewhere(SHARED_HZ);
    other.wait_until_playing();
    let t = share(Duration::from_secs(5), SHARED_HZ);
    say("forced exclude, refused", &t);
    assert_eq!(t.route.0, "endpoint");
    assert!(
        t.other > db(PRESENT * AMPLITUDE),
        "the other application is missing"
    );
}

/// Makes this test binary report the tier it would choose, under whatever
/// `SONA_SHARE_AUDIO` it was started with.
const TIER_PROBE: &str = "SONA_TEST_TIER_PROBE";

/// Not a test: what this binary does when started as a tier probe.
#[test]
fn tier_probe() {
    if std::env::var_os(TIER_PROBE).is_none() {
        return;
    }
    bind(Arc::new(AtomicBool::new(false)));
    set_system(true);
    println!("tier: {:?}", status());
    std::process::exit(0);
}

/// `SONA_SHARE_AUDIO`, read the way the app reads it (once, from its own environment):
/// each value picks the tier the docs say.
#[test]
fn sona_share_audio_picks_the_tier_it_names() {
    let _engine = engine();
    let here = module_path!().split_once("::").map_or("", |(_, rest)| rest);
    let probe = |value: Option<&str>| -> String {
        let mut cmd = std::process::Command::new(std::env::current_exe().expect("own path"));
        cmd.args([
            &format!("{here}::tier_probe"),
            "--exact",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(TIER_PROBE, "1")
        .env_remove("SONA_SHARE_AUDIO");
        if let Some(v) = value {
            cmd.env("SONA_SHARE_AUDIO", v);
        }
        let out = cmd.output().expect("the probe did not run");
        String::from_utf8_lossy(&out.stdout)
            .split("tier: ")
            .nth(1)
            .map(|l| l.lines().next().unwrap_or("").to_string())
            .unwrap_or_default()
    };
    let auto = probe(None);
    let (endpoint, byapp, exclude) = (
        probe(Some("endpoint")),
        probe(Some("byapp")),
        probe(Some("exclude")),
    );
    eprintln!(
        "tiers on build {}: unset {auto}; endpoint {endpoint}; byapp {byapp}; exclude {exclude}",
        os_build()
    );
    assert!(endpoint.starts_with("(\"endpoint\""), "{endpoint}");
    assert!(byapp.starts_with("(\"byapp\""), "{byapp}");
    assert!(exclude.starts_with("(\"exclude\""), "{exclude}");
    let expected = if os_build() >= 22_000 {
        "exclude"
    } else {
        "byapp"
    };
    assert!(auto.starts_with(&format!("(\"{expected}\"")), "{auto}");
}
