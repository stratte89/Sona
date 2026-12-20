//! Per-application capture against a real sound server: `#[ignore]`d and opt-in.
//!
//! It plays two tones, and on an ordinary desktop they would come out of the speakers,
//! so it only runs with `SONA_APPAUDIO_LIVE=1` and is meant for the private, silent
//! PipeWire that `scripts/local-e2e/up.sh` starts:
//!
//! ```sh
//! XDG_RUNTIME_DIR=<rig>/aud/run PULSE_COOKIE=<rig>/aud/home/.config/pulse/cookie \
//!   SONA_APPAUDIO_LIVE=1 cargo test --lib -- --ignored --nocapture --test-threads=1 appaudio::live
//! ```
//!
//! One at a time, hence `--test-threads=1`: the tests share one sound server and each
//! other's tone players would land in each other's captures — run together, the guard
//! against the microphone fails for a reason that has nothing to do with the code.
//!
//! What it holds the capture to is the property the whole feature rests on: a share of
//! one application carries that application **and nothing else — above all not the
//! microphone**, and never the call itself. A 440 Hz player is shared; an 880 Hz player is wired into the rig's
//! microphone. 880 Hz must never appear, including in the moments after the shared
//! player is killed, which is exactly when a session manager goes looking for
//! something else to connect a capture to.

use std::io::Write;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use client_core::media::SCREEN_AUDIO_SAMPLES;

use super::*;

/// Refuse anything but a private, silent sound server — the audio half of
/// `scripts/local-e2e/up.sh`: our own runtime directory, a default sink named
/// `sona-test-sink`, and no hardware at all. Every test that plays through a server
/// asks this first; an environment switch alone is one variable away from somebody's
/// speakers.
pub(crate) fn private_rig() -> Result<String, String> {
    let runtime = std::env::var("XDG_RUNTIME_DIR").unwrap_or_default();
    if runtime.is_empty() || runtime.starts_with("/run/user/") {
        return Err(format!("XDG_RUNTIME_DIR={runtime:?} is the desktop's own"));
    }
    if std::env::var_os("PULSE_SERVER").is_some() || std::env::var_os("PIPEWIRE_REMOTE").is_some() {
        return Err("PULSE_SERVER / PIPEWIRE_REMOTE point somewhere else".into());
    }
    let pactl = |args: &[&str]| {
        Command::new("pactl")
            .args(args)
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
            .map_err(|e| format!("pactl: {e}"))
    };
    let info = pactl(&["info"])?;
    let server = info
        .lines()
        .find_map(|l| l.strip_prefix("Server String: "))
        .unwrap_or("")
        .trim()
        .to_string();
    if !server.starts_with(&runtime) {
        return Err(format!("the server is {server:?}, not under {runtime}"));
    }
    if !info
        .lines()
        .any(|l| l.trim() == "Default Sink: sona-test-sink")
    {
        return Err(format!("{server} has no default sink named sona-test-sink"));
    }
    let devices = pactl(&["list", "short", "sinks"])? + &pactl(&["list", "short", "sources"])?;
    if devices.contains("alsa_") || devices.contains("bluez_") {
        return Err(format!("{server} can see real audio hardware"));
    }
    Ok(server)
}

/// Strength of `freq` in interleaved stereo `pcm` (left channel), as an amplitude.
///
/// Hann-windowed, and that is not a nicety. Over a 20 ms frame a full-scale 440 Hz tone
/// measured with a bare rectangular window reads about 3 % at 880 Hz — pure spectral
/// leakage — which is the same size as the fault this test exists to catch. The first
/// version of the assertion below fired on exactly that.
pub(super) fn tone_level(pcm: &[i16], freq: f64) -> f64 {
    let n = pcm.len() / 2;
    let (mut re, mut im, mut gain) = (0.0, 0.0, 0.0);
    for (i, pair) in pcm.chunks_exact(2).enumerate() {
        let w = 0.5 - 0.5 * (std::f64::consts::TAU * i as f64 / n.max(1) as f64).cos();
        let a = std::f64::consts::TAU * freq * i as f64 / 48_000.0;
        re += w * pair[0] as f64 * a.cos();
        im += w * pair[0] as f64 * a.sin();
        gain += w;
    }
    2.0 * (re * re + im * im).sqrt() / gain.max(1.0)
}

pub(super) fn wav(freq: f64, secs: usize) -> std::path::PathBuf {
    let path = std::env::temp_dir().join(format!("sona-appaudio-{freq}.wav"));
    let n = 48_000 * secs;
    let mut f = std::fs::File::create(&path).unwrap();
    let data = (n * 4) as u32;
    f.write_all(b"RIFF").unwrap();
    f.write_all(&(36 + data).to_le_bytes()).unwrap();
    f.write_all(b"WAVEfmt ").unwrap();
    f.write_all(&16u32.to_le_bytes()).unwrap();
    f.write_all(&1u16.to_le_bytes()).unwrap(); // PCM
    f.write_all(&2u16.to_le_bytes()).unwrap();
    f.write_all(&48_000u32.to_le_bytes()).unwrap();
    f.write_all(&192_000u32.to_le_bytes()).unwrap();
    f.write_all(&4u16.to_le_bytes()).unwrap();
    f.write_all(&16u16.to_le_bytes()).unwrap();
    f.write_all(b"data").unwrap();
    f.write_all(&data.to_le_bytes()).unwrap();
    let mut body = Vec::with_capacity(n * 4);
    for i in 0..n {
        let v = (8000.0 * (std::f64::consts::TAU * freq * i as f64 / 48_000.0).sin()) as i16;
        body.extend_from_slice(&v.to_le_bytes());
        body.extend_from_slice(&v.to_le_bytes());
    }
    f.write_all(&body).unwrap();
    path
}

/// A tone player that is **not** a child of this process — a child's audio is ours as
/// far as the list is concerned, and is rightly never offered.
pub(super) struct Player(pub(super) u32);

impl Player {
    pub(super) fn start(name: &str, freq: f64) -> Player {
        let out = Command::new("sh")
            .arg("-c")
            .arg(format!(
                "setsid paplay --client-name={name} {} >/dev/null 2>&1 & echo $!",
                wav(freq, 60).display()
            ))
            .stderr(Stdio::null())
            .output()
            .expect("sh and paplay are needed for this test");
        Player(
            String::from_utf8_lossy(&out.stdout)
                .trim()
                .parse()
                .expect("the player did not start"),
        )
    }

    /// The same, playing into `sink` rather than the default one.
    pub(super) fn start_on(name: &str, freq: f64, sink: &str) -> Player {
        let out = Command::new("sh")
            .arg("-c")
            .arg(format!(
                "setsid paplay --device={sink} --client-name={name} {} >/dev/null 2>&1 & echo $!",
                wav(freq, 60).display()
            ))
            .stderr(Stdio::null())
            .output()
            .expect("sh and paplay are needed for this test");
        Player(
            String::from_utf8_lossy(&out.stdout)
                .trim()
                .parse()
                .expect("the player did not start"),
        )
    }

    pub(super) fn kill(&mut self) {
        if self.0 != 0 {
            let _ = Command::new("kill").arg(self.0.to_string()).status();
            self.0 = 0;
        }
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        self.kill();
    }
}

/// Read the mix for `span` at the engine's cadence, returning everything it produced.
pub(super) fn listen(reader: &mut Reader, span: Duration) -> Vec<i16> {
    let mut all = Vec::new();
    let started = Instant::now();
    let mut tick = 0u32;
    while started.elapsed() < span {
        let mut frame = [0i16; SCREEN_AUDIO_SAMPLES];
        if reader.read(&mut frame) {
            all.extend_from_slice(&frame);
        }
        tick += 1;
        let due = started + Duration::from_millis(20) * tick;
        std::thread::sleep(due.saturating_duration_since(Instant::now()));
    }
    all
}

#[test]
#[ignore = "plays tones into the sound server; needs SONA_APPAUDIO_LIVE=1 and a private rig"]
fn a_shared_application_is_all_that_is_shared_and_never_the_microphone() {
    if std::env::var("SONA_APPAUDIO_LIVE").is_err() {
        eprintln!("skipped: set SONA_APPAUDIO_LIVE=1 (and point it at a private sound server)");
        return;
    }
    if let Err(why) = private_rig() {
        panic!("refusing to play anything: {why}");
    }
    let mut shared = Player::start("SonaTestShared", 440.0);
    let _other = Player::start("SonaTestOther", 880.0);
    std::thread::sleep(Duration::from_millis(800));
    // Put the other player on the microphone, so that "fell back to the default
    // source" is audible as 880 Hz instead of being indistinguishable from silence.
    for ch in ["FL", "FR"] {
        let _ = Command::new("pw-link")
            .arg(format!("SonaTestOther:output_{ch}"))
            .arg(format!("sona-test-source:input_{ch}"))
            .status();
    }

    let flag = Arc::new(AtomicBool::new(false));
    bind(flag.clone());
    let offered = list();
    assert!(offered.supported, "{:?}", offered.reason);
    eprintln!("offered: {:#?}", offered.apps);
    let id_of = |name: &str| {
        offered
            .apps
            .iter()
            .find(|a| a.name == name)
            .unwrap_or_else(|| panic!("{name} is playing and was not offered"))
            .id
            .clone()
    };
    let (shared_id, other_id) = (id_of("SonaTestShared"), id_of("SonaTestOther"));
    assert!(
        !offered
            .apps
            .iter()
            .any(|a| a.id.starts_with(&format!("{}:", std::process::id()))),
        "this process was offered as something to share"
    );

    // ── One application: it, and only it ──
    set_apps(vec![shared_id.clone()]).unwrap();
    assert!(
        flag.load(Ordering::Relaxed),
        "ticking an application turns the track on"
    );
    let mut reader = Reader::new();
    let pcm = listen(&mut reader, Duration::from_secs(2));
    let (want, leak) = (tone_level(&pcm, 440.0), tone_level(&pcm, 880.0));
    eprintln!(
        "one app: {} samples, 440 Hz {want:.0}, 880 Hz {leak:.0}",
        pcm.len()
    );
    assert!(
        pcm.len() > 48_000 * 2,
        "under a second of audio in two: {}",
        pcm.len()
    );
    assert!(
        want > 6000.0,
        "the shared application is barely there: {want:.0}"
    );
    assert!(
        leak < 100.0,
        "something that was not shared is in the share: {leak:.0}"
    );

    // ── A second one, ticked mid-share ──
    set_apps(vec![shared_id.clone(), other_id.clone()]).unwrap();
    let pcm = listen(&mut reader, Duration::from_secs(2));
    let tail = &pcm[pcm.len() / 2..];
    let (a, b) = (tone_level(tail, 440.0), tone_level(tail, 880.0));
    eprintln!("two apps: 440 Hz {a:.0}, 880 Hz {b:.0}");
    assert!(
        a > 6000.0 && b > 6000.0,
        "both should be in the mix: {a:.0} / {b:.0}"
    );

    // ── And unticked again ──
    set_apps(vec![shared_id.clone()]).unwrap();
    let pcm = listen(&mut reader, Duration::from_secs(2));
    let tail = &pcm[pcm.len() / 2..];
    assert!(
        tone_level(tail, 880.0) < 100.0,
        "an unticked application is still being sent"
    );

    // ── The shared application dies. Whatever the server does next, the microphone
    //    (880 Hz) must not reach the mix — not for one frame. ──
    shared.kill();
    let pcm = listen(&mut reader, Duration::from_secs(5));
    let worst = pcm
        .chunks(SCREEN_AUDIO_SAMPLES)
        .map(|f| tone_level(f, 880.0))
        .fold(0.0, f64::max);
    eprintln!(
        "after the application exited: {} samples came out, loudest 880 Hz frame {worst:.0}",
        pcm.len()
    );
    assert!(
        worst < 200.0,
        "the microphone was sent in place of an application that had exited ({worst:.0})"
    );
    let now = list();
    assert!(
        !now.apps.iter().any(|a| a.id == shared_id),
        "an application that exited is still listed: {:#?}",
        now.apps
    );
    assert!(
        !flag.load(Ordering::Relaxed),
        "nothing is ticked any more, and the audio track is still on"
    );

    stopped();
}

/// Our own playout, through cpal's PulseAudio host: the call plays this way wherever
/// ALSA's `default` does not reach the sound server. A tone, until dropped.
pub(super) fn pulse_host_tone(freq: f32) -> Option<cpal::Stream> {
    use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
    let host = cpal::host_from_id(cpal::HostId::PulseAudio).ok()?;
    let device = host.default_output_device()?;
    let supported = device.default_output_config().ok()?;
    let mut cfg: cpal::StreamConfig = supported.into();
    cfg.buffer_size = cpal::BufferSize::Fixed(960);
    let (ch, rate) = (cfg.channels as usize, cfg.sample_rate as f32);
    let mut phase = 0.0f32;
    let mut next = move || {
        phase = (phase + freq / rate).fract();
        (std::f32::consts::TAU * phase).sin() * 0.25
    };
    let stream = match supported.sample_format() {
        cpal::SampleFormat::F32 => device.build_output_stream(
            cfg,
            move |data: &mut [f32], _| {
                for frame in data.chunks_mut(ch) {
                    frame.fill(next());
                }
            },
            |_| {},
            None,
        ),
        cpal::SampleFormat::I16 => device.build_output_stream(
            cfg,
            move |data: &mut [i16], _| {
                for frame in data.chunks_mut(ch) {
                    frame.fill((next() * 32767.0) as i16);
                }
            },
            |_| {},
            None,
        ),
        other => {
            eprintln!("pulse host offers {other:?}; not playing the second stream");
            return None;
        }
    }
    .ok()?;
    stream.play().ok()?;
    Some(stream)
}

/// The call, playing through production code: the far end's voice and their shared
/// audio, each a tone, pushed at the engine's cadence until dropped.
pub(super) struct FarEnd {
    stop: Arc<AtomicBool>,
    pusher: Option<std::thread::JoinHandle<()>>,
}

impl FarEnd {
    /// `share_hz` 0: they talk and do not share.
    pub(super) fn play(voice_hz: f64, share_hz: f64) -> FarEnd {
        use client_core::call::{AudioIo, SAMPLES_PER_FRAME};
        let (mut audio, aux) = crate::audio::start().expect("no audio on the rig");
        let stop = Arc::new(AtomicBool::new(false));
        let halt = stop.clone();
        let pusher = std::thread::spawn(move || {
            let (mut k, started) = (0usize, Instant::now());
            while !halt.load(Ordering::Relaxed) {
                let mut voice = [0i16; SAMPLES_PER_FRAME];
                let mut share = [0i16; SCREEN_AUDIO_SAMPLES];
                for i in 0..SAMPLES_PER_FRAME {
                    let t = (k * SAMPLES_PER_FRAME + i) as f64 / 48_000.0;
                    voice[i] = (6000.0 * (std::f64::consts::TAU * voice_hz * t).sin()) as i16;
                    let s = (12000.0 * (std::f64::consts::TAU * share_hz * t).sin()) as i16;
                    (share[2 * i], share[2 * i + 1]) = (s, s);
                }
                audio.write_frame(&voice);
                if share_hz > 0.0 {
                    aux.push(share);
                }
                k += 1;
                let due = started + Duration::from_millis(20) * k as u32;
                std::thread::sleep(due.saturating_duration_since(Instant::now()));
            }
        });
        std::thread::sleep(Duration::from_millis(800));
        FarEnd {
            stop,
            pusher: Some(pusher),
        }
    }
}

impl Drop for FarEnd {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(p) = self.pusher.take() {
            let _ = p.join();
        }
    }
}

/// Both ends sharing: system audio is every other application on the call's sink,
/// captured one by one (as it is for a one-way share — see `live_system_test`) — and the
/// far end's voice and share, which this process is playing, must never be in it. Not
/// through the ALSA path the call normally takes, and not through cpal's PulseAudio
/// host, whose streams the server labels with its own process id.
#[test]
#[ignore = "plays tones into the sound server; needs SONA_APPAUDIO_LIVE=1 and a private rig"]
fn with_both_ends_sharing_the_call_itself_is_never_in_the_share() {
    if std::env::var("SONA_APPAUDIO_LIVE").is_err() {
        eprintln!("skipped: set SONA_APPAUDIO_LIVE=1 (and point it at a private sound server)");
        return;
    }
    if let Err(why) = private_rig() {
        panic!("refusing to play anything: {why}");
    }
    let _other = Player::start("SonaTestOther", 440.0);
    let far = FarEnd::play(660.0, 990.0);
    let _second = pulse_host_tone(1320.0);
    std::thread::sleep(Duration::from_millis(800));

    // What the server says about each stream, ours included: the evidence for `ours()`.
    if let Some(snap) = pulse::Survey::open().and_then(|mut s| s.snapshot()) {
        for s in &snap.streams {
            eprintln!(
                "  stream #{} on sink {}: pid {:?}, app {:?}, binary {:?}",
                s.index, s.sink, s.pid, s.app, s.binary
            );
        }
    }
    let flag = Arc::new(AtomicBool::new(false));
    bind(flag.clone());
    let offered = list();
    eprintln!("offered: {:#?}", offered.apps);
    let me = std::process::id();
    assert!(
        !offered
            .apps
            .iter()
            .any(|a| a.id.starts_with(&format!("{me}:"))
                || a.name == format!("cpal-pulseaudio-{me}")),
        "the call's own playout was offered as something to share"
    );

    set_system(true);
    let deadline = Instant::now() + Duration::from_secs(3);
    while route() != Route::Mixed && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(
        route(),
        Route::Mixed,
        "the far end's share is playing and system audio is still the output device"
    );
    let mut reader = Reader::new();
    let pcm = listen(&mut reader, Duration::from_secs(3));
    let tail = &pcm[pcm.len() / 3..];
    let (want, voice, share, second) = (
        tone_level(tail, 440.0),
        tone_level(tail, 660.0),
        tone_level(tail, 990.0),
        tone_level(tail, 1320.0),
    );
    eprintln!(
        "everything but us: {} samples; 440 Hz {want:.0} | ours: voice {voice:.0}, share {share:.0}, pulse-host {second:.0}",
        pcm.len()
    );
    drop(far);
    stopped();
    assert!(
        want > 6000.0,
        "the other application is barely there: {want:.0}"
    );
    assert!(
        voice.max(share).max(second) < 100.0,
        "the call's own playout is in the share: voice {voice:.0}, share {share:.0}, pulse host {second:.0}"
    );
}

/// A second sink on the private server, for as long as this lives.
pub(super) struct Sink(String);

impl Sink {
    pub(super) fn add(name: &str) -> Sink {
        let out = Command::new("pactl")
            .args([
                "load-module",
                "module-null-sink",
                &format!("sink_name={name}"),
            ])
            .output()
            .expect("pactl is needed for this test");
        Sink(String::from_utf8_lossy(&out.stdout).trim().to_string())
    }
}

impl Drop for Sink {
    fn drop(&mut self) {
        let _ = Command::new("pactl")
            .args(["unload-module", &self.0])
            .status();
    }
}

/// Both ends sharing, and mid-share the call's output is switched in Sona's own settings
/// — the playout is dropped and reopened, on another sink, through cpal's PulseAudio
/// host. While it is gone nothing new is captured and nothing of ours ever is; once it
/// is back the share is the *new* sink's applications, taken one by one — not the old
/// sink's, and not the output device with the canceller, for the rest of the call.
#[test]
#[ignore = "plays tones into the sound server; needs SONA_APPAUDIO_LIVE=1 and a private rig"]
fn an_output_switch_mid_share_ends_back_on_taking_apps_one_by_one() {
    if std::env::var("SONA_APPAUDIO_LIVE").is_err() {
        eprintln!("skipped: set SONA_APPAUDIO_LIVE=1 (and point it at a private sound server)");
        return;
    }
    if let Err(why) = private_rig() {
        panic!("refusing to play anything: {why}");
    }
    let _second_sink = Sink::add("sona-test-sink2");
    std::thread::sleep(Duration::from_millis(500));
    // The new output, as the call settings would name it — on the PulseAudio host, and
    // nothing but the private server's second null sink.
    let target = {
        use cpal::traits::{DeviceTrait, HostTrait};
        cpal::host_from_id(cpal::HostId::PulseAudio)
            .expect("the PulseAudio host")
            .output_devices()
            .expect("outputs")
            .filter_map(|d| d.id().ok().map(|i| i.to_string()))
            .find(|id| id.ends_with("sona-test-sink2"))
            .expect("the second sink is not offered")
    };
    assert!(target.starts_with("pulseaudio"), "{target}");

    let _here = Player::start_on("SonaTestHere", 440.0, "sona-test-sink");
    let _there = Player::start_on("SonaTestThere", 1760.0, "sona-test-sink2");
    session_started();
    let flag = Arc::new(AtomicBool::new(false));
    bind(flag.clone());
    let far = FarEnd::play(660.0, 990.0);
    set_system(true);
    let deadline = Instant::now() + Duration::from_secs(3);
    while route() != Route::Mixed && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(
        route(),
        Route::Mixed,
        "not taking apps one by one to begin with"
    );
    let mut reader = Reader::new();
    let levels = |pcm: &[i16]| [440.0, 1760.0, 660.0, 990.0].map(|f| tone_level(pcm, f));
    let before = listen(&mut reader, Duration::from_secs(2));
    let [here, there, voice, share] = levels(&before[before.len() / 2..]);
    eprintln!("before: this sink {here:.0}, the other {there:.0} | ours: voice {voice:.0}, share {share:.0}");
    assert!(here > 6000.0 && there < 100.0 && voice.max(share) < 100.0);

    crate::audio::set_device(false, Some(target.clone()));
    // Through the switch, frame by frame: never ours, and never the output device.
    let started = Instant::now();
    let (mut worst, mut endpoint) = (0.0f64, 0usize);
    let mut through = Vec::new();
    while started.elapsed() < Duration::from_secs(6) {
        let pcm = listen(&mut reader, Duration::from_millis(100));
        endpoint += (route() != Route::Mixed) as usize;
        for f in pcm.chunks(SCREEN_AUDIO_SAMPLES) {
            worst = worst.max(tone_level(f, 660.0)).max(tone_level(f, 990.0));
        }
        through.extend(pcm);
    }
    let after = listen(&mut reader, Duration::from_secs(2));
    let [here, there, voice, share] = levels(&after[after.len() / 2..]);
    eprintln!(
        "after: this sink {here:.0}, the new one {there:.0} | ours: voice {voice:.0}, share {share:.0}; \
         through the switch: loudest frame of ours {worst:.0}, {endpoint} looks on the output device"
    );
    let usable = routing::usable();
    crate::audio::set_device(false, None);
    drop(far);
    stopped();
    assert!(
        worst < 200.0,
        "the call's own playout got into the share during the switch: {worst:.0}"
    );
    assert_eq!(
        endpoint, 0,
        "the switch sent the share to the output device"
    );
    assert!(usable, "the switch left app by app set aside");
    assert!(
        there > 6000.0 && here < 100.0,
        "not following the call to its new sink: there {there:.0}, here {here:.0}"
    );
    assert!(
        voice.max(share) < 100.0,
        "ours after the switch: {voice:.0} / {share:.0}"
    );
}
