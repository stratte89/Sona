//! Communications-category streams — another voice app's call — and what process
//! loopback makes of them; then the deaf check's latch (`union::DeafCheck`) held to real
//! captures: a route that has delivered sound is not given up while only something it
//! cannot hear plays.

use std::sync::atomic::{AtomicBool, Ordering};

use client_core::media::ScreenAudioSource;
use windows::Win32::Media::Audio::{
    eConsole, AudioCategory_Communications, AudioClientProperties, IAudioClient2,
    IAudioRenderClient, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMOPTIONS_NONE,
};
use windows::Win32::System::Com::CoTaskMemFree;

use super::super::super::capture::inject;
use super::*;
use crate::media_shell::appaudio::{bind, set_system, status, stopped};

/// Makes this test binary a player whose stream is a call's: `<hz>:<seconds>`, rendered
/// with `AudioCategory_Communications`, as a voice app renders its call.
pub(super) const COMM: &str = "SONA_TEST_COMM";

/// Play `hz` for `secs` on the default output, in a stream marked as communications —
/// WASAPI directly, since cpal cannot set a stream's category.
///
/// SAFETY (for the whole body): COM calls on interfaces obtained here; the mix format is
/// freed once after its last use; each buffer is written between `GetBuffer` and
/// `ReleaseBuffer`, for the frames asked for, in the 32-bit float mix format.
pub(super) fn play(hz: f64, secs: u64) -> Result<(), String> {
    let e = |e: windows::core::Error| e.to_string();
    let _com = Com::enter();
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).map_err(e)?;
        let device = enumerator
            .GetDefaultAudioEndpoint(eRender, eConsole)
            .map_err(e)?;
        let client: IAudioClient2 = device.Activate(CLSCTX_ALL, None).map_err(e)?;
        let properties = AudioClientProperties {
            cbSize: std::mem::size_of::<AudioClientProperties>() as u32,
            bIsOffload: false.into(),
            eCategory: AudioCategory_Communications,
            Options: AUDCLNT_STREAMOPTIONS_NONE,
        };
        client.SetClientProperties(&properties).map_err(e)?;
        let mix = client.GetMixFormat().map_err(e)?;
        let (ch, rate, bits) = (
            (*mix).nChannels as usize,
            (*mix).nSamplesPerSec as f64,
            (*mix).wBitsPerSample,
        );
        let opened = client.Initialize(AUDCLNT_SHAREMODE_SHARED, 0, 2_000_000, 0, mix, None);
        CoTaskMemFree(Some(mix as *const _));
        opened.map_err(e)?;
        if bits != 32 {
            return Err(format!("the mix format is {bits}-bit, not float"));
        }
        let render: IAudioRenderClient = client.GetService().map_err(e)?;
        let size = client.GetBufferSize().map_err(e)?;
        client.Start().map_err(e)?;
        let started = Instant::now();
        let mut n = 0u64;
        while started.elapsed() < Duration::from_secs(secs) {
            let free = size - client.GetCurrentPadding().map_err(e)?;
            if free > 0 {
                let buf = render.GetBuffer(free).map_err(e)?;
                let out = std::slice::from_raw_parts_mut(buf.cast::<f32>(), free as usize * ch);
                for frame in out.chunks_mut(ch) {
                    let v = AMPLITUDE * (std::f64::consts::TAU * hz * n as f64 / rate).sin();
                    n += 1;
                    frame.fill(v as f32);
                }
                render.ReleaseBuffer(free, 0).map_err(e)?;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        Ok(())
    }
}

fn communications_player(hz: f64) -> Player {
    Player::sibling(COMM, &format!("{hz}:{PLAYER_SECS}"))
}

/// The loudest the session meter shows for `pid` over half a second.
fn meter(pid: u32) -> f32 {
    (0..10)
        .map(|_| {
            std::thread::sleep(Duration::from_millis(50));
            sessions()
                .unwrap_or_default()
                .iter()
                .filter(|s| s.pid == pid)
                .fold(0f32, |m, s| m.max(s.peak))
        })
        .fold(0f32, f32::max)
}

/// What one capture hears of each tone over two seconds, dBFS.
fn hear(pid: u32, mode: Mode, tones: &[f64]) -> Vec<f64> {
    let mixer = Arc::new(Mixer::default());
    let Ok(tap) = ProcTap::open(pid, mode, &mixer) else {
        return vec![f64::NAN; tones.len()];
    };
    let pcm = read_mix(&mixer, Duration::from_secs(2));
    drop(tap);
    let left = channel(&pcm, 0);
    tones.iter().map(|f| db(level(&left, RATE, *f))).collect()
}

/// An ordinary stream and a communications stream, side by side: what an include capture
/// of each, and the exclude-self capture, deliver of them, and what their session meters
/// read meanwhile. Printed only — the measurement the deaf check's design rests on.
#[test]
fn what_process_loopback_hears_of_a_communications_stream() {
    let _engine = engine();
    let _com = Com::enter();
    if !have_output("communications") {
        return;
    }
    let ordinary = Player::elsewhere(SHARED_HZ);
    let call = communications_player(OTHER_HZ);
    ordinary.wait_until_playing();
    call.wait_until_playing();
    let (m_ordinary, m_call) = (meter(ordinary.pid), meter(call.pid));
    let inc_ordinary = hear(ordinary.pid, Mode::Include, &[SHARED_HZ])[0];
    let inc_call = hear(call.pid, Mode::Include, &[OTHER_HZ])[0];
    let exc = hear(std::process::id(), Mode::Exclude, &[SHARED_HZ, OTHER_HZ]);
    eprintln!(
        "communications on build {}: meters — ordinary {m_ordinary:.3}, communications {m_call:.3}; include capture — ordinary {inc_ordinary:.1} dBFS, communications {inc_call:.1}; exclude-self capture — ordinary {:.1}, communications {:.1} (both played at {:.1})",
        os_build(),
        exc[0],
        exc[1],
        db(AMPLITUDE)
    );
}

/// Undoes injected failures and the pretended build.
struct Injected;

impl Drop for Injected {
    fn drop(&mut self) {
        inject::clear();
        super::super::super::BUILD_FOR_TESTS.store(0, Ordering::Relaxed);
        stopped();
    }
}

/// A share of system audio, read as the engine reads it.
struct Share {
    source: crate::media_shell::SystemAudioSource,
    heard: bool,
}

impl Share {
    fn start() -> Share {
        let source = crate::media_shell::SystemAudioSource::new();
        bind(Arc::new(AtomicBool::new(false)));
        set_system(true);
        Share {
            source,
            heard: false,
        }
    }

    /// Read for `span`; whether `hz` was heard in it.
    fn run(&mut self, span: Duration, hz: f64) -> bool {
        let started = Instant::now();
        let mut k = 0u32;
        let mut heard = false;
        while started.elapsed() < span {
            let mut frame = [0i16; SCREEN_AUDIO_SAMPLES];
            if self.source.read_frame(&mut frame) {
                let x: Vec<f64> = frame
                    .chunks_exact(2)
                    .map(|p| p[0] as f64 / 32768.0)
                    .collect();
                heard |= level(&x, RATE, hz) >= PRESENT * AMPLITUDE;
            }
            k += 1;
            let due = started + Duration::from_millis(20) * k;
            std::thread::sleep(due.saturating_duration_since(Instant::now()));
        }
        self.heard |= heard;
        heard
    }
}

/// Each structural route, once it has delivered a tone, stays put for twelve seconds —
/// three times the detection window — while what plays is only something it cannot hear:
/// a communications stream (whatever process loopback makes of it here), and then its
/// own captures made deaf while an application it covers audibly plays.
#[test]
fn a_route_that_has_delivered_sound_is_not_given_up_for_what_it_cannot_hear() {
    let _engine = engine();
    let _com = Com::enter();
    if !have_output("latch") {
        return;
    }
    for (build, word, mode) in [
        (26_100, "exclude", "exclude"),
        (19_045, "byapp", "app by app"),
    ] {
        let _undo = Injected;
        super::super::super::BUILD_FOR_TESTS.store(build, Ordering::Relaxed);
        let mut share = Share::start();
        let mut first = Player::elsewhere(SHARED_HZ);
        first.wait_until_playing();
        assert!(
            share.run(Duration::from_secs(3), SHARED_HZ),
            "{mode}: the first tone was never heard"
        );
        first.kill();
        let call = communications_player(OTHER_HZ);
        call.wait_until_playing();
        let call_heard = share.run(Duration::from_secs(12), OTHER_HZ);
        let after_call = status();
        drop(call);

        let other = Player::elsewhere(SHARED_HZ);
        other.wait_until_playing();
        share.run(Duration::from_secs(2), SHARED_HZ);
        if word == "exclude" {
            inject::DEAF_EXCLUDE.store(true, Ordering::Relaxed);
        } else {
            inject::DEAF_INCLUDE.store(true, Ordering::Relaxed);
        }
        share.run(Duration::from_secs(12), SHARED_HZ);
        let after_deaf = status();
        eprintln!(
            "latch, {mode}: with only a communications stream playing for 12 s (heard by the route: {call_heard}) → {after_call:?}; with the route's captures made deaf for 12 s while an application it covers plays → {after_deaf:?}"
        );
        drop(share);
        assert_eq!(after_call.0, word, "{mode} gave up during the call");
        assert_eq!(after_deaf.0, word, "{mode} gave up for silence alone");
    }
}
