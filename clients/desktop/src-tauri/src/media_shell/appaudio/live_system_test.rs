//! System audio on Linux against a real sound server: every other application, one by
//! one, is the default for a one-way share too, and the output device with its echo
//! canceller only the fallback. `#[ignore]`d and opt-in like [`super::live_test`], whose
//! private-rig guard and players it uses, and run the same way, one at a time:
//!
//! ```sh
//! XDG_RUNTIME_DIR=<rig>/aud/run PULSE_COOKIE=<rig>/aud/home/.config/pulse/cookie \
//!   SONA_APPAUDIO_LIVE=1 cargo test --release --lib -- --ignored --nocapture \
//!   --test-threads=1 appaudio::live_system
//! ```
//!
//! Everything reads through [`SystemAudioSource`], the engine's own entry point, at the
//! engine's cadence — so which route a frame came from is production's decision, and
//! the fallbacks are held to what the far end would actually receive.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use client_core::media::{ScreenAudioSource, SCREEN_AUDIO_SAMPLES};

use super::live_test::{private_rig, pulse_host_tone, tone_level, FarEnd, Player, Sink};
use super::pulse::inject;
use super::*;
use crate::media_shell::SystemAudioSource;

/// Every injected fault off and no route forced, however the test that set them ends —
/// a test that panics with the output device forced would otherwise run the next one on
/// it.
pub(super) struct Reset(#[allow(dead_code)] inject::Reset);

impl Reset {
    pub(super) fn new() -> Reset {
        FORCED_FOR_TESTS.store(0, Ordering::Relaxed);
        Reset(inject::Reset)
    }
}

impl Drop for Reset {
    fn drop(&mut self) {
        FORCED_FOR_TESTS.store(0, Ordering::Relaxed);
    }
}

pub(super) fn live() -> bool {
    if std::env::var("SONA_APPAUDIO_LIVE").is_err() {
        eprintln!("skipped: set SONA_APPAUDIO_LIVE=1 (and point it at a private sound server)");
        return false;
    }
    if let Err(why) = private_rig() {
        panic!("refusing to play anything: {why}");
    }
    true
}

/// Interleaved 48 kHz stereo `i16` to a WAV file.
fn write_wav(name: &str, pcm: &[i16]) -> PathBuf {
    use std::io::Write;
    let path = std::env::temp_dir().join(name);
    let mut f = std::fs::File::create(&path).unwrap();
    let data = (pcm.len() * 2) as u32;
    f.write_all(b"RIFF").unwrap();
    f.write_all(&(36 + data).to_le_bytes()).unwrap();
    f.write_all(b"WAVEfmt ").unwrap();
    for v in [16u32] {
        f.write_all(&v.to_le_bytes()).unwrap();
    }
    for v in [1u16, 2] {
        f.write_all(&v.to_le_bytes()).unwrap();
    }
    for v in [48_000u32, 192_000] {
        f.write_all(&v.to_le_bytes()).unwrap();
    }
    for v in [4u16, 16] {
        f.write_all(&v.to_le_bytes()).unwrap();
    }
    f.write_all(b"data").unwrap();
    f.write_all(&data.to_le_bytes()).unwrap();
    let body: Vec<u8> = pcm.iter().flat_map(|s| s.to_le_bytes()).collect();
    f.write_all(&body).unwrap();
    path
}

/// A tone of amplitude `amp`, both channels, `secs` long.
fn tone(freq: f64, amp: f64, secs: f64) -> Vec<i16> {
    (0..(secs * 48_000.0) as usize)
        .flat_map(|i| {
            let v = (amp * (std::f64::consts::TAU * freq * i as f64 / 48_000.0).sin()) as i16;
            [v, v]
        })
        .collect()
}

/// White noise at about −12 dBFS, the same on both channels, deterministic: any 4800
/// samples of it say where in the file they came from.
fn noise(seed: u32, secs: f64) -> Vec<i16> {
    let mut x = seed;
    (0..(secs * 48_000.0) as usize)
        .flat_map(|_| {
            x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let v = (((x >> 8) as f64 / 8_388_608.0 - 1.0) * 14_000.0) as i16;
            [v, v]
        })
        .collect()
}

/// Any player of any file, not a child of this process (a child's audio is ours).
fn play(how: &str, path: &Path) -> Player {
    let out = Command::new("sh")
        .arg("-c")
        .arg(format!(
            "setsid {how} {} >/dev/null 2>&1 & echo $!",
            path.display()
        ))
        .stderr(Stdio::null())
        .output()
        .expect("sh is needed for this test");
    Player(
        String::from_utf8_lossy(&out.stdout)
            .trim()
            .parse()
            .expect("the player did not start"),
    )
}

/// An 880 Hz tone into the rig's microphone, played on a sink of its own so that the
/// microphone is the only place a capture could find it. If it ever turns up in a
/// share, the share has the microphone in it (or another sink's sound).
fn microphone_tone() -> (Sink, Player) {
    let sink = Sink::add("sona-test-micfeed");
    std::thread::sleep(Duration::from_millis(400));
    let player = Player::start_on("SonaTestMic", 880.0, "sona-test-micfeed");
    std::thread::sleep(Duration::from_millis(800));
    let linked = ["FL", "FR"].map(|ch| {
        Command::new("pw-link")
            .arg(format!("SonaTestMic:output_{ch}"))
            .arg(format!("sona-test-source:input_{ch}"))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    });
    // A plain PulseAudio has no links to make: the microphone becomes the feed's monitor
    // instead — which is also the case a capture that ignored `direct_on_input` would
    // land on (the default source, where that is a monitor). Gone with the sink.
    if !linked.iter().all(|l| *l) {
        let _ = Command::new("pactl")
            .args(["set-default-source", "sona-test-micfeed.monitor"])
            .status();
    }
    (sink, player)
}

/// What the share sends, one engine tick at a time, as the engine sends it — a frame
/// of silence where there is none — with the route each tick was read from.
pub(super) fn ticks(src: &mut SystemAudioSource, span: Duration) -> (Vec<i16>, Vec<Route>) {
    let (mut pcm, mut routes) = (Vec::new(), Vec::new());
    let started = Instant::now();
    let mut k = 0u32;
    while started.elapsed() < span {
        let mut frame = [0i16; SCREEN_AUDIO_SAMPLES];
        // Asked just before the read, as the read itself asks.
        routes.push(route());
        if !src.read_frame(&mut frame) {
            frame = [0; SCREEN_AUDIO_SAMPLES];
        }
        pcm.extend_from_slice(&frame);
        k += 1;
        let due = started + Duration::from_millis(20) * k;
        std::thread::sleep(due.saturating_duration_since(Instant::now()));
    }
    (pcm, routes)
}

pub(super) fn frames(pcm: &[i16]) -> impl Iterator<Item = &[i16]> {
    pcm.chunks(SCREEN_AUDIO_SAMPLES)
}

/// The loudest any single 20 ms frame carries `freq`.
fn worst(pcm: &[i16], freq: f64) -> f64 {
    frames(pcm).map(|f| tone_level(f, freq)).fold(0.0, f64::max)
}

fn db(ratio: f64) -> f64 {
    20.0 * ratio.max(1e-9).log10()
}

/// Our own captures still open on the server, and capture threads still alive here.
fn captures_left() -> (usize, usize) {
    let listed = Command::new("pactl")
        .args(["list", "source-outputs"])
        .output()
        .map(|o| {
            String::from_utf8_lossy(&o.stdout)
                .matches("Screen share audio")
                .count()
        })
        .unwrap_or(0);
    let threads = std::fs::read_dir("/proc/self/task")
        .map(|d| {
            d.flatten()
                .filter(|t| {
                    std::fs::read_to_string(t.path().join("comm"))
                        .is_ok_and(|c| c.trim() == "sona-apptap")
                })
                .count()
        })
        .unwrap_or(0);
    (listed, threads)
}

/// A call with a share starting: what `call::engine` does, in its order.
pub(super) fn share_starts() -> Arc<AtomicBool> {
    let flag = Arc::new(AtomicBool::new(false));
    bind(flag.clone());
    set_system(true);
    flag
}

/// The default, one-way: they talk and do not share; I share with system audio. What
/// goes out is the other application at the level it plays at, and nothing of ours — not
/// the call through ALSA, not a second stream of ours through cpal's PulseAudio host —
/// and nothing of the microphone, including after the application exits, which is when a
/// session manager goes looking for something else to connect its capture to. Hanging up
/// mid-share leaves no capture behind.
#[test]
#[ignore = "plays tones into the sound server; needs SONA_APPAUDIO_LIVE=1 and a private rig"]
fn one_way_system_audio_is_every_other_application_and_nothing_of_ours() {
    if !live() {
        return;
    }
    let _reset = Reset::new();
    let (_feed, _mic) = microphone_tone();
    let mut other = Player::start("SonaTestOther", 440.0);
    let far = FarEnd::play(660.0, 0.0);
    let second = pulse_host_tone(1320.0);
    std::thread::sleep(Duration::from_millis(800));

    let flag = share_starts();
    let mut src = SystemAudioSource::new();
    assert_eq!(
        route(),
        Route::Mixed,
        "a one-way share's system audio is still the output device"
    );
    assert_eq!(status(), ("byapp", None::<String>));
    assert!(flag.load(Ordering::Relaxed));
    let (pcm, routes) = ticks(&mut src, Duration::from_secs(3));
    let first = frames(&pcm).position(|f| f.iter().any(|s| *s != 0));
    let tail = &pcm[pcm.len() / 3..];
    let (want, voice, pulse_host, mic) = (
        tone_level(tail, 440.0),
        tone_level(tail, 660.0),
        tone_level(tail, 1320.0),
        worst(&pcm, 880.0),
    );
    eprintln!(
        "one-way, system audio: first audio after {} ms; the other app {want:.1} (played at 8000, {:+.2} dB) | ours: voice {voice:.2}, pulse host {pulse_host:.2} | microphone, loudest frame {mic:.2}",
        first.map_or(-1, |f| f as i64 * 20),
        db(want / 8000.0)
    );
    assert!(routes.iter().all(|r| *r == Route::Mixed), "left app by app");
    assert!(
        (want / 8000.0 - 1.0).abs() < 0.06,
        "the other application is not at the level it plays at: {want:.0}"
    );
    assert!(
        voice.max(pulse_host) < 5.0,
        "the call's own playout is in the share: voice {voice:.1}, pulse host {pulse_host:.1}"
    );
    // Per 20 ms frame: a Hann window still lets a loud 440 Hz tone read about 30 at 660
    // or 880 Hz, so a frame is judged against 100 (−38 dB of the tone), the whole
    // stretch against 5.
    assert!(mic < 100.0, "the microphone is in the share: {mic:.1}");

    other.kill();
    let (pcm, _) = ticks(&mut src, Duration::from_secs(3));
    let (mic, left) = (worst(&pcm, 880.0), worst(&pcm[pcm.len() / 2..], 440.0));
    eprintln!("after the application exited: microphone, loudest frame {mic:.2}; the application in the last 1.5 s {left:.2}");
    assert!(
        mic < 100.0,
        "the microphone took the exited application's place: {mic:.1}"
    );
    assert!(left < 5.0, "the exited application is still being sent");

    // Hang up while sharing: the playout goes first, then nobody reads any more.
    drop(far);
    drop(second);
    drop(src);
    std::thread::sleep(crate::media_shell::CAPTURE_LINGER + Duration::from_secs(1));
    let (listed, threads) = captures_left();
    stopped();
    eprintln!(
        "after hanging up mid-share: {listed} captures on the server, {threads} capture threads"
    );
    assert_eq!((listed, threads), (0, 0), "a capture outlived the call");
}

/// Where in `file` (one channel) the first sample the share carried came from: how much
/// of the application's sound, from its very first sample, never reached the share.
/// `None` if it is not in the capture at all.
fn lost_at_start(pcm: &[i16], file: &[i16]) -> Option<(usize, usize)> {
    let cap: Vec<f64> = pcm.chunks(2).map(|p| p[0] as f64).collect();
    let src: Vec<f64> = file.chunks(2).map(|p| p[0] as f64).collect();
    // The noise is ±14 000; the output device's capture is never quite zero before it.
    let s0 = cap.iter().position(|v| v.abs() > 200.0)?;
    // Past the 2 ms fade-in a feed starts with.
    const SKIP: usize = 200;
    const LEN: usize = 4800;
    let w = cap.get(s0 + SKIP..s0 + SKIP + LEN)?;
    let wn = w.iter().map(|v| v * v).sum::<f64>().sqrt();
    let (mut best, mut at) = (0.0f64, 0usize);
    for k in 0..48_000usize.min(src.len().saturating_sub(LEN)) {
        let s = &src[k..k + LEN];
        let dot: f64 = s.iter().zip(w).map(|(a, b)| a * b).sum();
        let sn = s.iter().map(|v| v * v).sum::<f64>().sqrt();
        let r = dot / (wn * sn).max(1e-9);
        if r > best {
            (best, at) = (r, k);
        }
    }
    (best > 0.9).then(|| (at.saturating_sub(SKIP), s0))
}

/// An application that starts playing mid-share: how soon is it in what is sent, and how
/// much of its beginning is lost — through three kinds of player (a PulseAudio client at
/// its default latency and at 10 ms, PipeWire's own), on this route and, for comparison,
/// on the output device, which hears everything from the first sample by construction.
#[test]
#[ignore = "plays noise into the sound server; needs SONA_APPAUDIO_LIVE=1 and a private rig"]
fn an_application_that_starts_mid_share_is_picked_up_from_its_first_moment() {
    if !live() {
        return;
    }
    let _reset = Reset::new();
    let file = noise(4242, 3.0);
    let path = write_wav("sona-appaudio-noise.wav", &file);
    // The call plays, silently: the far end is there but says nothing, so that on the
    // output device the canceller has nothing to take out and nothing turns it down.
    let _far = FarEnd::play(0.0, 0.0);
    let players = [
        ("paplay", "paplay --client-name=SonaTestLate"),
        (
            "paplay, 10 ms",
            "paplay --latency-msec=10 --client-name=SonaTestLate",
        ),
        ("pw-play", "pw-play"),
    ];
    // PipeWire's own player needs a PipeWire; on a plain PulseAudio it is not a player.
    let pipewire = Command::new("pw-cli")
        .args(["info", "0"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    let players: Vec<_> = players
        .into_iter()
        .filter(|(name, _)| pipewire || *name != "pw-play")
        .collect();
    let mut worst_lost = 0usize;
    for endpoint in [false, true] {
        FORCED_FOR_TESTS.store(if endpoint { 1 } else { 0 }, Ordering::Relaxed);
        for (name, how) in players.iter().copied() {
            let _flag = share_starts();
            let mut src = SystemAudioSource::new();
            let _ = ticks(&mut src, Duration::from_millis(1500));
            let _p = play(how, &path);
            let (pcm, routes) = ticks(&mut src, Duration::from_secs(2));
            let spawned_to_heard = frames(&pcm)
                .position(|f| f.iter().any(|s| *s != 0))
                .map(|f| f as u128 * 20);
            let lost = lost_at_start(&pcm, &file);
            eprintln!(
                "{:<8} {:<14} first sound {:>4} ms after the player was started; lost at its start: {}",
                if endpoint { "endpoint" } else { "byapp" },
                name,
                spawned_to_heard.map_or("never".into(), |ms| ms.to_string()),
                lost.map_or("NOT FOUND".into(), |(n, _)| format!(
                    "{n} samples ({:.1} ms)",
                    n as f64 / 48.0
                ))
            );
            assert!(
                routes.iter().all(|r| *r
                    == if endpoint {
                        Route::Endpoint
                    } else {
                        Route::Mixed
                    }),
                "the route moved"
            );
            let (n, _) = lost.expect("the application never reached the share");
            if !endpoint {
                worst_lost = worst_lost.max(n);
            }
            stopped();
            drop(src);
            std::thread::sleep(Duration::from_millis(1800));
        }
    }
    FORCED_FOR_TESTS.store(0, Ordering::Relaxed);
    // Measured 0–11 ms over the runs written up in docs/CALL_AUDIO.md; twice that is a
    // pickup that got slower, not run-to-run spread.
    assert!(
        worst_lost <= 960,
        "more than 20 ms of an application's start was lost: {worst_lost} samples"
    );
}

/// Every capture refused, as a server without `direct_on_input` would: the share falls
/// back to the output device and its canceller within a second, says why in the call
/// settings, carries the other application — and the next session tries app by app
/// again.
#[test]
#[ignore = "plays tones into the sound server; needs SONA_APPAUDIO_LIVE=1 and a private rig"]
fn refused_captures_fall_back_to_the_output_device_and_a_new_session_tries_again() {
    if !live() {
        return;
    }
    let _reset = Reset::new();
    let _other = Player::start("SonaTestOther", 440.0);
    // The far end says nothing: a far end that is a pure tone never gives the canceller
    // a delay to lock on, and its floor would hold the fallback 20 dB down throughout —
    // a property of the tone, not of the fallback being measured here.
    let _far = FarEnd::play(0.0, 0.0);
    std::thread::sleep(Duration::from_millis(800));
    inject::REFUSE.store(true, Ordering::Relaxed);
    let _flag = share_starts();
    let mut src = SystemAudioSource::new();
    let (pcm, routes) = ticks(&mut src, Duration::from_secs(4));
    let moved = routes.iter().position(|r| *r == Route::Endpoint);
    let (word, why) = status();
    let heard = frames(&pcm)
        .position(|f| tone_level(f, 440.0) > 4000.0)
        .map(|f| f * 20);
    let tail = &pcm[pcm.len() * 3 / 4..];
    eprintln!(
        "refused: on the output device after {:?} ms, the other app first in the share at {heard:?} ms ({:.0} over the last second); call settings: {word} ({why:?})",
        moved.map(|f| f * 20),
        tone_level(tail, 440.0)
    );
    assert!(
        moved.is_some_and(|f| f <= 75)
            && routes[moved.unwrap()..]
                .iter()
                .all(|r| *r == Route::Endpoint),
        "did not settle on the output device within 1.5 s"
    );
    assert_eq!(word, "endpoint");
    assert!(why.is_some_and(|w| w.contains("refused")));
    assert!(
        tone_level(tail, 440.0) > 6000.0,
        "the fallback carries nothing"
    );

    inject::REFUSE.store(false, Ordering::Relaxed);
    drop(src);
    let mut src = SystemAudioSource::new();
    let (pcm, routes) = ticks(&mut src, Duration::from_secs(2));
    eprintln!(
        "next session: app by app {} of {} ticks, the other app {:.0}",
        routes.iter().filter(|r| **r == Route::Mixed).count(),
        routes.len(),
        tone_level(&pcm[pcm.len() / 2..], 440.0)
    );
    stopped();
    assert!(routes.iter().all(|r| *r == Route::Mixed));
}

/// Every capture accepted and then fed nothing — attached, never linked. Silence that
/// looks exactly like a quiet machine; given up after four seconds with the other
/// application running, for the output device. And the converse: a route that has
/// delivered is never given up because what it captures goes silent.
#[test]
#[ignore = "plays tones into the sound server; needs SONA_APPAUDIO_LIVE=1 and a private rig"]
fn deaf_captures_fall_back_and_silence_never_demotes_a_working_route() {
    if !live() {
        return;
    }
    let _reset = Reset::new();
    // Silent, as in the refused case above, so that the fallback's level is its own.
    let _far = FarEnd::play(0.0, 0.0);
    // Two seconds of tone, then nine of digital silence from a player that keeps
    // playing: a running stream that has nothing audible in it.
    let mut file = tone(440.0, 8000.0, 2.0);
    file.extend(std::iter::repeat_n(0i16, 2 * 48_000 * 9));
    let path = write_wav("sona-appaudio-tone-then-silence.wav", &file);
    let quiet = play("paplay --client-name=SonaTestQuiet", &path);
    std::thread::sleep(Duration::from_millis(600));
    let _flag = share_starts();
    let mut src = SystemAudioSource::new();
    let (pcm, routes) = ticks(&mut src, Duration::from_secs(9));
    eprintln!(
        "working route, its application silent from 2 s: app by app {} of {} ticks, tone in the first 1.5 s {:.0}",
        routes.iter().filter(|r| **r == Route::Mixed).count(),
        routes.len(),
        tone_level(&pcm[..pcm.len() / 6], 440.0)
    );
    assert!(
        routes.iter().all(|r| *r == Route::Mixed),
        "a route that had delivered was given up for silence"
    );
    stopped();
    drop(src);
    drop(quiet);
    std::thread::sleep(Duration::from_millis(1800));

    let _other = Player::start("SonaTestOther", 440.0);
    std::thread::sleep(Duration::from_millis(600));
    inject::DEAF.store(true, Ordering::Relaxed);
    let _flag = share_starts();
    let mut src = SystemAudioSource::new();
    let (pcm, routes) = ticks(&mut src, Duration::from_secs(8));
    let moved = routes.iter().position(|r| *r == Route::Endpoint);
    let silent = frames(&pcm)
        .take_while(|f| f.iter().all(|s| *s == 0))
        .count()
        * 20;
    let (word, why) = status();
    eprintln!(
        "deaf: silent for the first {silent} ms, on the output device after {:?} ms; the other app over the last 2 s {:.0}; call settings: {word} ({why:?})",
        moved.map(|f| f * 20),
        tone_level(&pcm[pcm.len() * 3 / 4..], 440.0)
    );
    stopped();
    assert!(
        moved.is_some_and(|f| f <= 300),
        "a deaf route was kept for more than six seconds"
    );
    assert!(tone_level(&pcm[pcm.len() * 3 / 4..], 440.0) > 6000.0);
    assert!(why.is_some_and(|w| w.contains("delivered nothing")));
}

/// The call's own playout cannot be found to be left out. From the start of a share:
/// nothing is captured — silence, never something that might be us — until the grace
/// is over, then the output device. Mid-share: what was already being captured goes on
/// through the grace. Either way, the moment it is found again: app by app, in the same
/// session.
#[test]
#[ignore = "plays tones into the sound server; needs SONA_APPAUDIO_LIVE=1 and a private rig"]
fn a_playout_that_cannot_be_found_falls_back_and_comes_back() {
    if !live() {
        return;
    }
    let _reset = Reset::new();
    let _other = Player::start("SonaTestOther", 440.0);
    let _far = FarEnd::play(660.0, 0.0);
    std::thread::sleep(Duration::from_millis(800));
    for from_the_start in [true, false] {
        let _flag = share_starts();
        let mut src = SystemAudioSource::new();
        inject::HIDE_PLAYOUT.store(from_the_start, Ordering::Relaxed);
        let (lead, _) = ticks(&mut src, Duration::from_secs(1));
        inject::HIDE_PLAYOUT.store(true, Ordering::Relaxed);
        let (pcm, routes) = ticks(&mut src, Duration::from_secs(6));
        let moved = routes.iter().position(|r| *r == Route::Endpoint);
        // Ours, in what was taken app by app: the frames read from the output device
        // after the fallback carry the far end by design (a pure tone the canceller
        // cannot lock on), and are that route's business.
        // A frame read in the very moment the route changes may be either's.
        let settled = |i: usize| {
            routes[i] == Route::Mixed
                && routes
                    .get(i.wrapping_sub(1))
                    .is_none_or(|r| *r == Route::Mixed)
                && routes.get(i + 1).is_none_or(|r| *r == Route::Mixed)
        };
        let ours = frames(&pcm)
            .enumerate()
            .filter(|(i, _)| settled(*i))
            .map(|(_, f)| tone_level(f, 660.0))
            .fold(worst(&lead, 660.0), f64::max);
        let gaps = frames(&pcm)
            .enumerate()
            .filter(|(i, f)| *i > 0 && tone_level(f, 440.0) < 100.0)
            .count();
        inject::HIDE_PLAYOUT.store(false, Ordering::Relaxed);
        let (back, routes_back) = ticks(&mut src, Duration::from_secs(4));
        let returned = routes_back.iter().position(|r| *r == Route::Mixed);
        eprintln!(
            "playout hidden {}: on the output device after {:?} ms, {gaps} frames without the other app; back app by app {:?} ms after it was found; ours in app-by-app audio {:.2} (loudest frame {:.1})",
            if from_the_start { "from the start" } else { "mid-share" },
            moved.map(|f| f * 20 + 1000),
            returned.map(|f| f * 20),
            tone_level(&back[back.len() / 2..], 660.0),
            worst(&back[back.len() / 2..], 660.0).max(if from_the_start { 0.0 } else { ours })
        );
        stopped();
        drop(src);
        std::thread::sleep(Duration::from_millis(1800));
        assert!(moved.is_some_and(|f| f <= 4 * 50), "never fell back");
        assert!(
            returned.is_some_and(|f| f <= 3 * 50),
            "did not come back once the playout was found"
        );
        assert!(
            tone_level(&back[back.len() / 2..], 660.0) < 5.0
                && worst(&back[back.len() / 2..], 660.0) < 100.0,
            "ours is in the share after it came back"
        );
        if !from_the_start {
            assert!(ours < 100.0, "ours got in while it was hidden");
        }
    }
}

/// What "system audio" is now: the applications on the call's sink. Another sink's
/// application is not in it — the output device's monitor never carried it either — and
/// neither is a stream that re-plays the call's sink onto another one, which carries
/// the call itself: here a loopback, as an effects host or a combined sink would.
#[test]
#[ignore = "plays tones into the sound server; needs SONA_APPAUDIO_LIVE=1 and a private rig"]
fn other_sinks_and_replays_of_ours_are_not_in_the_share() {
    if !live() {
        return;
    }
    let _reset = Reset::new();
    let _sink2 = Sink::add("sona-test-sink2");
    std::thread::sleep(Duration::from_millis(400));
    let loopback = Command::new("pactl")
        .args([
            "load-module",
            "module-loopback",
            "source=sona-test-sink.monitor",
            "sink=sona-test-sink2",
            "latency_msec=20",
        ])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default();
    let _here = Player::start_on("SonaTestHere", 440.0, "sona-test-sink");
    let _there = Player::start_on("SonaTestThere", 1760.0, "sona-test-sink2");
    let _far = FarEnd::play(660.0, 0.0);
    std::thread::sleep(Duration::from_millis(1000));
    let _flag = share_starts();
    let mut src = SystemAudioSource::new();
    let (pcm, routes) = ticks(&mut src, Duration::from_secs(3));
    let tail = &pcm[pcm.len() / 3..];
    let [here, there, voice] = [440.0, 1760.0, 660.0].map(|f| tone_level(tail, f));
    eprintln!(
        "loopback module {loopback:?}: the call's sink {here:.1}; another sink {there:.1}; ours, through the loopback onto the other sink {voice:.2}"
    );
    let _ = Command::new("pactl")
        .args(["unload-module", &loopback])
        .status();
    stopped();
    assert!(routes.iter().all(|r| *r == Route::Mixed));
    assert!(here > 7500.0 && there < 5.0 && voice < 5.0);
}

/// CPU time used, in seconds: this process, and the rig's sound server.
fn cpu() -> (f64, f64) {
    let ticks = |stat: &str| -> f64 {
        stat.rsplit_once(')')
            .map(|(_, rest)| {
                let f: Vec<&str> = rest.split_whitespace().collect();
                f.get(11).and_then(|u| u.parse::<f64>().ok()).unwrap_or(0.0)
                    + f.get(12).and_then(|s| s.parse::<f64>().ok()).unwrap_or(0.0)
            })
            .unwrap_or(0.0)
            / 100.0
    };
    let me = ticks(&std::fs::read_to_string("/proc/self/stat").unwrap_or_default());
    let runtime = std::env::var("XDG_RUNTIME_DIR").unwrap_or_default();
    let mut server = 0.0;
    for p in std::fs::read_dir("/proc").into_iter().flatten().flatten() {
        let comm = std::fs::read_to_string(p.path().join("comm")).unwrap_or_default();
        if !matches!(
            comm.trim(),
            "pipewire" | "pipewire-pulse" | "wireplumber" | "pulseaudio"
        ) {
            continue;
        }
        let env = std::fs::read(p.path().join("environ")).unwrap_or_default();
        let ours = env
            .split(|b| *b == 0)
            .any(|kv| kv == format!("XDG_RUNTIME_DIR={runtime}").as_bytes());
        if ours {
            server += ticks(&std::fs::read_to_string(p.path().join("stat")).unwrap_or_default());
        }
    }
    (me, server)
}

/// A browser opens a stream per tab: many streams at once, each captured once and at its
/// level (distinct tones, each played at 1000), and what that costs this process and the
/// sound server against one capture of the output device. Then more streams than a
/// share may hold connections for (`linux::MOST_TAPS`): system audio is the output device,
/// with every one of them in it, rather than a share with some applications missing.
#[test]
#[ignore = "plays tones into the sound server; needs SONA_APPAUDIO_LIVE=1 and a private rig"]
fn many_streams_are_each_captured_once_and_what_that_costs() {
    if !live() {
        return;
    }
    let _reset = Reset::new();
    let _far = FarEnd::play(0.0, 0.0);
    let n: usize = std::env::var("SONA_MANY_STREAMS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(20);
    let freqs: Vec<f64> = (0..30).map(|k| 300.0 + 100.0 * k as f64).collect();
    let player = |f: f64| {
        let path = write_wav(
            &format!("sona-appaudio-many-{f}.wav"),
            &tone(f, 1000.0, 60.0),
        );
        play(&format!("paplay --client-name=SonaTestTab{f}"), &path)
    };
    let mut players: Vec<Player> = freqs[..n].iter().map(|f| player(*f)).collect();
    std::thread::sleep(Duration::from_millis(1500));
    let mut seen = Vec::new();
    for (playing, endpoint) in [(n, false), (n, true), (freqs.len(), false)] {
        while players.len() < playing {
            players.push(player(freqs[players.len()]));
            std::thread::sleep(Duration::from_millis(100));
        }
        std::thread::sleep(Duration::from_millis(1000));
        FORCED_FOR_TESTS.store(if endpoint { 1 } else { 0 }, Ordering::Relaxed);
        let _flag = share_starts();
        let mut src = SystemAudioSource::new();
        let _ = ticks(&mut src, Duration::from_secs(2));
        let (me0, server0, t0) = (cpu().0, cpu().1, Instant::now());
        let (pcm, routes) = ticks(&mut src, Duration::from_secs(10));
        let (me1, server1) = cpu();
        let secs = t0.elapsed().as_secs_f64();
        let levels: Vec<f64> = freqs[..playing]
            .iter()
            .map(|f| tone_level(&pcm[pcm.len() / 2..], *f))
            .collect();
        let (lo, hi) = levels
            .iter()
            .fold((f64::MAX, 0.0f64), |(a, b), l| (a.min(*l), b.max(*l)));
        // Second by second, for any tone off its level: a gap, or a steady loss?
        let off: Vec<String> = freqs
            .iter()
            .zip(&levels)
            .filter(|(_, l)| (**l - 1000.0).abs() > 60.0)
            .map(|(f, l)| {
                let per_second: Vec<String> = pcm
                    .chunks(2 * 48_000)
                    .map(|c| format!("{:.0}", tone_level(c, *f)))
                    .collect();
                format!("{f} Hz {l:.0} [{}]", per_second.join(" "))
            })
            .collect();
        let mixed = routes.iter().filter(|r| **r == Route::Mixed).count();
        let (word, why) = status();
        eprintln!(
            "{playing} streams, {}: app by app {mixed} of {} ticks, call settings {word} ({why:?}); each tone {lo:.0}..{hi:.0} (played at 1000){}; CPU this process {:.1} %, sound server {:.1} %",
            if endpoint { "forced to the output device" } else { "default" },
            routes.len(),
            if off.is_empty() { String::new() } else { format!(", off: {}", off.join("; ")) },
            100.0 * (me1 - me0) / secs,
            100.0 * (server1 - server0) / secs
        );
        stopped();
        drop(src);
        std::thread::sleep(Duration::from_millis(1800));
        seen.push((playing, endpoint, mixed, routes.len(), lo, hi, why));
    }
    FORCED_FOR_TESTS.store(0, Ordering::Relaxed);
    let (_, _, mixed, all, lo, hi, _) = &seen[0];
    assert!(
        mixed == all && *lo > 940.0 && *hi < 1060.0,
        "app by app, a stream is missing, doubled or broken up: {lo:.0}..{hi:.0}"
    );
    let (_, _, mixed, _, lo, _, why) = &seen[2];
    assert!(
        *mixed == 0 && why.as_deref().is_some_and(|w| w.contains("more than can be captured")),
        "thirty streams were taken app by app ({mixed} ticks) or fell back for another reason ({why:?})"
    );
    assert!(
        *lo > 940.0,
        "the output device lost an application: {lo:.0}"
    );
}

/// How much later the share's audio leaves this machine app by app than it did from the
/// output device: one click every half second from another application, read at the
/// engine's cadence on each route in turn while the same stream plays on. The clicks'
/// phase against the engine's clock is the latency, up to a constant both share.
#[test]
#[ignore = "plays clicks into the sound server; needs SONA_APPAUDIO_LIVE=1 and a private rig"]
fn how_much_later_the_share_audio_is_than_from_the_output_device() {
    if !live() {
        return;
    }
    let _reset = Reset::new();
    let _far = FarEnd::play(0.0, 0.0);
    let mut file = vec![0i16; 2 * 48_000 * 120];
    for k in 0..240 {
        for i in 0..16 {
            file[2 * (k * 24_000 + i)] = 20_000;
            file[2 * (k * 24_000 + i) + 1] = 20_000;
        }
    }
    let path = write_wav("sona-appaudio-clicks.wav", &file);
    let _clicks = play("paplay --client-name=SonaTestClicks", &path);
    std::thread::sleep(Duration::from_millis(800));
    let mut phases: Vec<(bool, Vec<f64>)> = Vec::new();
    for endpoint in [false, true, false, true, false, true] {
        FORCED_FOR_TESTS.store(if endpoint { 1 } else { 0 }, Ordering::Relaxed);
        let _flag = share_starts();
        let mut src = SystemAudioSource::new();
        let _ = ticks(&mut src, Duration::from_secs(2));
        // One clock for every route: the clicks' phase is taken against it.
        static EPOCH: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
        let epoch = *EPOCH.get_or_init(Instant::now);
        let started = Instant::now();
        let (pcm, _) = ticks(&mut src, Duration::from_secs(8));
        let base = started.duration_since(epoch).as_secs_f64() * 1000.0;
        let mut seen = Vec::new();
        let mut last = None::<usize>;
        for (i, p) in pcm.chunks(2).enumerate() {
            if p[0] > 10_000 && last.is_none_or(|l| i > l + 4800) {
                last = Some(i);
                seen.push((base + i as f64 / 48.0).rem_euclid(500.0));
            }
        }
        phases.push((endpoint, seen));
        stopped();
        drop(src);
        std::thread::sleep(Duration::from_millis(1800));
    }
    FORCED_FOR_TESTS.store(0, Ordering::Relaxed);
    let median = |v: &[f64]| {
        let mut v = v.to_vec();
        v.sort_by(|a, b| a.total_cmp(b));
        v.get(v.len() / 2).copied().unwrap_or(f64::NAN)
    };
    let mut by_route = [Vec::new(), Vec::new()];
    for (endpoint, seen) in &phases {
        let (lo, hi) = seen
            .iter()
            .fold((f64::MAX, 0.0f64), |(a, b), p| (a.min(*p), b.max(*p)));
        eprintln!(
            "{}: {} clicks, phase median {:.1} ms (spread {:.1}..{:.1})",
            if *endpoint {
                "output device"
            } else {
                "app by app   "
            },
            seen.len(),
            median(seen),
            lo,
            hi
        );
        by_route[*endpoint as usize].extend_from_slice(seen);
    }
    let later = (median(&by_route[0]) - median(&by_route[1]) + 250.0).rem_euclid(500.0) - 250.0;
    eprintln!("app by app is {later:+.1} ms against the output device");
    assert!(
        by_route.iter().all(|v| v.len() >= 20),
        "clicks went missing"
    );
}
