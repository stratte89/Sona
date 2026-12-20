use super::*;

/// The regression guard for the two-day screen-share echo bug.
///
/// `BufferSize::Default` on the PulseAudio host means "server, you decide", and the
/// server decides in seconds — 2.012 s, measured. Anything that searches for an echo,
/// or simply expects a call to be answerable in real time, is dead at that latency.
/// If this test ever fails because the line was tidied away, read
/// [`host_config`] before changing it back.
#[cfg(not(target_os = "android"))]
#[test]
fn the_pulse_host_is_never_left_to_pick_its_own_buffer_size() {
    let base = cpal::StreamConfig {
        channels: 2,
        sample_rate: SAMPLE_RATE,
        buffer_size: cpal::BufferSize::Default,
    };
    #[cfg(target_os = "linux")]
    {
        let pulse = host_config(base, cpal::HostId::PulseAudio);
        assert_eq!(
            pulse.buffer_size,
            cpal::BufferSize::Fixed(SAMPLES_PER_FRAME as u32),
            "the Pulse host was left to choose its own buffer size, which is how the \
             screen-share echo ended up 2.012 s away from a 512 ms search"
        );
        // The low-latency host is deliberately untouched.
        let alsa = host_config(base, cpal::HostId::Alsa);
        assert_eq!(alsa.buffer_size, cpal::BufferSize::Default);
    }
    // A device pinned in the call settings is opened inside whichever host the call is
    // trying — ALSA first — and must still be framed by its own: a PulseAudio device
    // opened during the ALSA attempt got the server's two seconds.
    #[cfg(target_os = "linux")]
    {
        use cpal::HostId::{Alsa, PulseAudio};
        let pinned = devices::device_config(base, Some(PulseAudio), Alsa);
        assert_eq!(
            pinned.buffer_size,
            cpal::BufferSize::Fixed(SAMPLES_PER_FRAME as u32),
            "a pinned PulseAudio device was framed by the ALSA attempt that opened it"
        );
        // Unpinned devices are the attempt's own, exactly as before.
        for (device, attempt) in [
            (Some(Alsa), Alsa),
            (Some(PulseAudio), PulseAudio),
            (None, Alsa),
            (None, PulseAudio),
        ] {
            assert_eq!(
                devices::device_config(base, device, attempt).buffer_size,
                host_config(base, attempt).buffer_size
            );
        }
        // An ALSA device pinned while the PulseAudio host is being tried stays ALSA's.
        assert_eq!(
            devices::device_config(base, Some(Alsa), PulseAudio).buffer_size,
            cpal::BufferSize::Default
        );
    }
    // Rate and channel count must survive either way.
    let out = host_config(base, cpal::default_host().id());
    assert_eq!((out.channels, out.sample_rate), (2, SAMPLE_RATE));
}

#[test]
fn ring_drops_the_oldest_frame_not_the_newest() {
    let ring = FrameRing::<u8>::new(3, &probe::CAP_PUSH, &probe::CAP_DROP);
    for i in 0..5u8 {
        ring.push(i);
    }
    assert_eq!(ring.len(), 3);
    // 0 and 1 were evicted; the freshest audio survives.
    assert_eq!(ring.pop(), Some(2));
    assert_eq!(ring.pop(), Some(3));
    assert_eq!(ring.pop(), Some(4));
    assert_eq!(ring.pop(), None);
}

/// Real devices, real streams: `cargo test -- --ignored duplex_smoke` on a machine
/// with a microphone. Ignored by default (CI runners have no audio hardware), but
/// it is the check that would have caught the silent Linux call — the failure was a
/// device sample format (`I32`, what the PulseAudio host reports on PipeWire) that
/// no stream was ever built for, so capture never produced a single frame.
#[test]
#[ignore]
fn duplex_smoke() {
    let (mut audio, _aux) = start().expect("audio devices");
    std::thread::sleep(std::time::Duration::from_millis(600));
    let mut frame = [0i16; SAMPLES_PER_FRAME];
    let mut got = 0;
    for _ in 0..CAPTURE_RING_FRAMES {
        if audio.read_frame(&mut frame) {
            got += 1;
        }
    }
    assert!(got > 0, "no capture frames in 600 ms");
    // Playout accepts frames and reports its depth (drives concealment).
    audio.write_frame(&frame);
    assert!(audio.playout_queued().is_some());
}

/// A device pinned in the call settings, belonging to the PulseAudio host, opened the
/// way a call opens it — and what the server then grants it. Reads the server's own
/// account (`pactl`) of the buffer behind each of our streams, and how the device
/// pulled playout on our side. Plays into the server, so it only runs on a private
/// silent one.
#[cfg(target_os = "linux")]
#[test]
#[ignore = "plays into the sound server; needs SONA_AUDIO_LOOPBACK=1 and a private rig"]
fn a_pinned_pulse_device_is_framed_like_an_unpinned_one() {
    use cpal::traits::{DeviceTrait, HostTrait};
    if std::env::var("SONA_AUDIO_LOOPBACK").is_err() {
        eprintln!("skipped: set SONA_AUDIO_LOOPBACK=1 and point XDG_RUNTIME_DIR at a private rig");
        return;
    }
    if let Err(why) = crate::media_shell::appaudio::live_test::private_rig() {
        panic!("refusing to play anything: {why}");
    }
    let pulse = cpal::host_from_id(cpal::HostId::PulseAudio).expect("the PulseAudio host");
    let find = |ids: Vec<String>, name: &str| {
        ids.into_iter()
            .find(|id| id.ends_with(name))
            .unwrap_or_else(|| panic!("{name} not offered"))
    };
    let ids = |d: Vec<cpal::Device>| {
        d.iter()
            .filter_map(|d| d.id().ok())
            .map(|i| i.to_string())
            .collect::<Vec<_>>()
    };
    let out = find(
        ids(pulse.output_devices().unwrap().collect()),
        ":sona-test-sink",
    );
    let inp = find(
        ids(pulse.input_devices().unwrap().collect()),
        ":sona-test-source",
    );
    eprintln!("pinning {out} and {inp}");
    set_device(false, Some(out));
    set_device(true, Some(inp));
    let base = probe::snapshot();
    let (mut audio, _aux) = start().expect("audio on the rig");
    let started = std::time::Instant::now();
    let (mut first_capture, mut burst) = (None, 0usize);
    let mut frame = [0i16; SAMPLES_PER_FRAME];
    while started.elapsed() < std::time::Duration::from_secs(4) {
        audio.write_frame(&[0i16; SAMPLES_PER_FRAME]);
        let mut got = 0;
        while audio.read_frame(&mut frame) {
            got += 1;
        }
        if got > 0 && first_capture.is_none() {
            first_capture = Some(started.elapsed());
        }
        burst = burst.max(got);
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let pactl = |what: &str| {
        let out = std::process::Command::new("pactl")
            .args(["list", what])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
            .unwrap_or_default();
        let me = format!("cpal-pulseaudio-{}", std::process::id());
        out.split("\n\n")
            .filter(|b| b.contains(&me))
            .flat_map(|b| {
                b.lines()
                    .filter(|l| l.contains("Latency"))
                    .map(str::trim)
                    .map(String::from)
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>()
    };
    let (playout, capture) = (pactl("sink-inputs"), pactl("source-outputs"));
    let (cbs, demand) = (
        probe::since(&base, &probe::PLAYOUT_CB),
        probe::since(&base, &probe::PLAYOUT_DEMAND),
    );
    drop(audio);
    set_device(false, None);
    set_device(true, None);
    let per_pull = demand as f64 / cbs.max(1) as f64 / 48.0;
    eprintln!(
        "playout: {cbs} pulls, {per_pull:.1} ms a pull on average; server: {playout:?}\n\
         capture: first frame after {first_capture:?}, largest burst {burst} frames; server: {capture:?}"
    );
    assert!(
        per_pull < 50.0,
        "the playout is pulled {per_pull:.0} ms at a time"
    );
    assert!(
        first_capture.is_some_and(|t| t < std::time::Duration::from_millis(500)) && burst <= 6,
        "the capture arrives late or in lumps: first after {first_capture:?}, bursts of {burst}"
    );
}
