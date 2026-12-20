//! The share's echo canceller on Windows: the call's real playout, the output device's
//! real loopback (what system audio is on Windows 10 when it is not taken app by app),
//! and the real suppressor — the Windows counterpart of `echo_loopback_test.rs` and
//! `echo_timebase_test.rs`.
//!
//! It needs a microphone (the call's audio does not start without one) and an output
//! device whose loopback carries what is played: the Windows workflow's `canceller` job
//! gives it VB-CABLE for the first and Scream for the second, and pins them. Without
//! them it prints `NOT RUN` — or fails, under `SONA_REQUIRE_AUDIO=1`.
//!
//! White noise in bursts, not the `Voice` rumble: noise correlates with itself at one lag
//! only, so the delay it gives is the delay, and the bursts give the envelope a shape
//! that cannot be mistaken at any other lag. The delay is measured *unbounded* — up to
//! three seconds — before the canceller is asked anything: a delay past the end of its
//! 512 ms search reads, from inside it, as no echo at all.

use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use client_core::call::{AudioIo, SAMPLES_PER_FRAME, SAMPLE_RATE};
use client_core::media::{ScreenAudioSource, SCREEN_AUDIO_SAMPLES};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};

/// 400 ms of noise, 600 ms of nothing, over and over (`n` counts 48 kHz samples).
fn burst(n: u64, rng: &mut u64) -> f32 {
    if (n / 9600) % 5 >= 2 {
        return 0.0;
    }
    *rng ^= *rng << 13;
    *rng ^= *rng >> 7;
    *rng ^= *rng << 17;
    (*rng as u32 as f32 / u32::MAX as f32) * 2.0 - 1.0
}

/// Pick the devices the harness needs: VB-CABLE's input as the microphone, Scream as the
/// output, which must also be the default output — that is what system audio captures.
fn rig() -> Result<(), String> {
    let host = cpal::default_host();
    let name = |d: &cpal::Device| {
        d.description()
            .map(|x| x.name().to_string())
            .unwrap_or_default()
    };
    let id = |d: &cpal::Device| d.id().ok().map(|i| i.to_string());
    let out = host
        .output_devices()
        .map_err(|e| e.to_string())?
        .find(|d| name(d).contains("Scream"))
        .ok_or("no Scream output")?;
    let mic = host
        .input_devices()
        .map_err(|e| e.to_string())?
        .find(|d| name(d).contains("CABLE"))
        .ok_or("no VB-CABLE input to stand in for a microphone")?;
    let default = host
        .default_output_device()
        .map(|d| name(&d))
        .unwrap_or_default();
    if !default.contains("Scream") {
        return Err(format!("the default output is {default:?}, not Scream"));
    }
    crate::audio::set_device(false, id(&out));
    crate::audio::set_device(true, id(&mic));
    eprintln!(
        "canceller: playing into {:?}, microphone {:?}",
        name(&out),
        name(&mic)
    );
    Ok(())
}

#[test]
fn the_share_canceller_on_the_output_devices_loopback() {
    if let Err(why) = rig() {
        if std::env::var("SONA_REQUIRE_AUDIO").is_ok_and(|v| v == "1") {
            panic!("canceller: {why}");
        }
        eprintln!("canceller: NOT RUN — {why}");
        return;
    }
    let (mut audio, _aux) = crate::audio::start().expect("the call's audio did not start");

    // ── 1. The delay, unbounded: what was pushed into playout, against the output
    //       device's loopback, opened as sysaudio.rs opens it. ──
    let device = cpal::default_host()
        .default_output_device()
        .expect("output");
    let supported = device.default_output_config().expect("config");
    let (ch, rate) = (
        supported.channels() as usize,
        supported.sample_rate() as f64,
    );
    assert_eq!(rate as u32, SAMPLE_RATE, "the output runs at {rate} Hz");
    let mut cfg = supported.config();
    cfg.buffer_size = cpal::BufferSize::Fixed(SAMPLES_PER_FRAME as u32);
    let got = Arc::new(Mutex::new(Vec::<f32>::new()));
    let sink = got.clone();
    let stream = device
        .build_input_stream(
            cfg,
            move |data: &[f32], _| {
                if let Ok(mut v) = sink.lock() {
                    v.extend(data.chunks(ch).map(|f| f[0]));
                }
            },
            |e| eprintln!("canceller: loopback: {e}"),
            None,
        )
        .expect("the loopback did not open");
    stream.play().expect("loopback");
    let (mut rng, mut n) = (0x9E37_79B9_7F4A_7C15u64, 0u64);
    let mut pushed = Vec::<f32>::new();
    let begun = Instant::now();
    let mut k = 0u32;
    while begun.elapsed() < Duration::from_secs(8) {
        let mut frame = [0i16; SAMPLES_PER_FRAME];
        for s in frame.iter_mut() {
            let v = burst(n, &mut rng) * 0.1;
            n += 1;
            pushed.push(v);
            *s = (v * 32767.0) as i16;
        }
        audio.write_frame(&frame);
        k += 1;
        let due = begun + Duration::from_millis(20) * k;
        std::thread::sleep(due.saturating_duration_since(Instant::now()));
    }
    drop(stream);
    let captured = got.lock().unwrap().clone();
    // Envelopes in 1 ms steps, and the lag at which they agree best, 0 to 3 s.
    let env = |v: &[f32]| -> Vec<f32> {
        v.chunks(48)
            .map(|c| c.iter().map(|s| s * s).sum::<f32>())
            .collect()
    };
    let (e_ref, e_cap) = (env(&pushed), env(&captured));
    let mean = |v: &[f32]| v.iter().sum::<f32>() / v.len().max(1) as f32;
    let (m_ref, m_cap) = (mean(&e_ref), mean(&e_cap));
    let mut best = (0usize, f32::MIN);
    let mut scores = Vec::new();
    for lag in 0..3000usize.min(e_cap.len().saturating_sub(2000)) {
        let span = e_ref.len().min(e_cap.len() - lag).min(5000);
        let score: f32 = (0..span)
            .map(|i| (e_ref[i] - m_ref) * (e_cap[i + lag] - m_cap))
            .sum();
        scores.push(score);
        if score > best.1 {
            best = (lag, score);
        }
    }
    let runner_up = scores
        .iter()
        .enumerate()
        .filter(|(l, _)| l.abs_diff(best.0) > 20)
        .map(|(_, s)| *s)
        .fold(f32::MIN, f32::max);
    let cap_rms =
        (captured.iter().map(|s| s * s).sum::<f32>() / captured.len().max(1) as f32).sqrt();
    eprintln!(
        "canceller: playout → output-device loopback delay {} ms (peak {:.1}× the best elsewhere); {:.1} s captured, rms {:.4}",
        best.0,
        best.1 / runner_up.max(f32::MIN_POSITIVE),
        captured.len() as f64 / rate,
        cap_rms
    );

    // ── 2. The canceller itself, through the share's own capture, forced onto the
    //       output device: does it lock, where, and how much does it take out? ──
    super::ECHO_REPORTS.lock().unwrap().clear();
    let mut source = super::SystemAudioSource::new();
    crate::media_shell::appaudio::bind(Arc::new(AtomicBool::new(false)));
    crate::media_shell::appaudio::use_endpoint_for_tests();
    crate::media_shell::appaudio::set_system(true);
    let begun = Instant::now();
    let mut k = 0u32;
    let mut out = [0i16; SCREEN_AUDIO_SAMPLES];
    while begun.elapsed() < Duration::from_secs(22) {
        let mut frame = [0i16; SAMPLES_PER_FRAME];
        for s in frame.iter_mut() {
            *s = (burst(n, &mut rng) * 0.1 * 32767.0) as i16;
            n += 1;
        }
        audio.write_frame(&frame);
        source.read_frame(&mut out);
        k += 1;
        let due = begun + Duration::from_millis(20) * k;
        std::thread::sleep(due.saturating_duration_since(Instant::now()));
    }
    crate::media_shell::appaudio::stopped();
    let reports = super::ECHO_REPORTS.lock().unwrap().clone();
    for (lag, db, r, c) in &reports {
        eprintln!(
            "canceller: report: {} removed {db:.1} dB (ref {r:.1}, cap {c:.1})",
            lag.map(|l| format!("locked at {:.0} ms,", l * 1000.0 / SAMPLE_RATE as f64))
                .unwrap_or_else(|| "NOT LOCKED,".into())
        );
    }
    assert!(
        captured.len() as f64 > rate * 6.0 && cap_rms > 0.001,
        "the output device's loopback carried nothing of the call's playout"
    );
    assert!(!reports.is_empty(), "the canceller never reported");
}
