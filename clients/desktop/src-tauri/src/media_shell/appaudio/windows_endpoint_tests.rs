//! The output device's own loopback — what `sysaudio.rs` captures on Windows 10, and
//! wherever process loopback has been given up on — measured beside process loopback.
//!
//! Two ways in: cpal, exactly as `sysaudio.rs` opens it, and WASAPI directly with no
//! event and no cpal in between, which also reports how the engine flags its packets.
//! Both are printed with the endpoint's volume and mute, so that a capture that comes
//! back silent says where the silence is.

use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
use windows::Win32::Media::Audio::{
    eCapture, eConsole, EDataFlow, IAudioCaptureClient, IAudioClient, AUDCLNT_BUFFERFLAGS_SILENT,
    AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_LOOPBACK,
};
use windows::Win32::System::Com::CoTaskMemFree;

use super::*;

/// What one way in captured.
struct Heard {
    /// The left channel, full scale 1.0.
    left: Vec<f64>,
    rate: f64,
    /// How it was opened, and what the engine said about its packets.
    about: String,
}

impl Heard {
    fn levels(&self) -> (f64, f64) {
        let tail = &self.left[self.left.len().min(self.rate as usize / 2)..];
        (
            level(tail, self.rate, OURS_HZ),
            level(tail, self.rate, SHARED_HZ),
        )
    }
}

/// The default output device's loopback through cpal, as `sysaudio.rs` opens it: the
/// device's own format, a fixed 20 ms buffer, the default size if that is refused.
fn through_cpal(span: Duration) -> Result<Heard, String> {
    let device = cpal::default_host()
        .default_output_device()
        .ok_or("no output device")?;
    let supported = device.default_output_config().map_err(|e| e.to_string())?;
    let format = supported.sample_format();
    let mut cfg = supported.config();
    let (ch, rate) = (cfg.channels as usize, cfg.sample_rate as f64);
    cfg.buffer_size = cpal::BufferSize::Fixed(client_core::call::SAMPLES_PER_FRAME as u32);
    let got = Arc::new(Mutex::new(Vec::<f64>::new()));

    fn build<T>(
        device: &cpal::Device,
        cfg: cpal::StreamConfig,
        ch: usize,
        got: Arc<Mutex<Vec<f64>>>,
    ) -> Result<cpal::Stream, cpal::Error>
    where
        T: cpal::SizedSample,
        f32: cpal::FromSample<T>,
    {
        use cpal::Sample as _;
        device.build_input_stream(
            cfg,
            move |data: &[T], _| {
                if let Ok(mut v) = got.lock() {
                    v.extend(
                        data.chunks(ch)
                            .map(|frame| f32::from_sample(frame[0]) as f64),
                    );
                }
            },
            |e| eprintln!("endpoint loopback (cpal): {e}"),
            None,
        )
    }
    let open = |cfg: cpal::StreamConfig| match format {
        cpal::SampleFormat::F32 => build::<f32>(&device, cfg, ch, got.clone()),
        cpal::SampleFormat::I16 => build::<i16>(&device, cfg, ch, got.clone()),
        cpal::SampleFormat::I32 => build::<i32>(&device, cfg, ch, got.clone()),
        other => Err(cpal::Error::with_message(
            cpal::ErrorKind::UnsupportedConfig,
            format!("{other:?}"),
        )),
    };
    let (stream, buffer) = match open(cfg) {
        Ok(s) => (s, "20 ms"),
        Err(_) => (
            open(supported.config()).map_err(|e| e.to_string())?,
            "default",
        ),
    };
    stream.play().map_err(|e| e.to_string())?;
    std::thread::sleep(span);
    drop(stream);
    let left = got.lock().map(|v| v.clone()).unwrap_or_default();
    Ok(Heard {
        about: format!("cpal, {format:?} {rate} Hz {ch} ch, {buffer} buffer"),
        left,
        rate,
    })
}

/// The same loopback through WASAPI itself: polled, no event, the engine's mix format.
/// Given `eCapture` instead, the default *input*: on a virtual cable (VB-CABLE) the
/// cable's other end, which carries whatever was played into it — to tell a loopback
/// that hears nothing from a device that carries nothing. Scream, which the workflow
/// installs, has no input side, and this says so.
///
/// SAFETY (for the whole body): COM calls on interfaces obtained here; the mix format is
/// freed once, after the last use; each buffer is read between `GetBuffer` and
/// `ReleaseBuffer`, for the frames it reported, in the format the stream was opened with.
fn through_wasapi(flow: EDataFlow, span: Duration) -> Result<Heard, String> {
    let e = |e: windows::core::Error| e.to_string();
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).map_err(e)?;
        let device = enumerator
            .GetDefaultAudioEndpoint(flow, eConsole)
            .map_err(e)?;
        let volume = device
            .Activate::<IAudioEndpointVolume>(CLSCTX_ALL, None)
            .ok()
            .map(|v| {
                format!(
                    "endpoint volume {:.2}, muted {}",
                    v.GetMasterVolumeLevelScalar().unwrap_or(-1.0),
                    v.GetMute().map(|m| m.as_bool()).unwrap_or(false)
                )
            })
            .unwrap_or_else(|| "endpoint volume unknown".into());
        let client: IAudioClient = device.Activate(CLSCTX_ALL, None).map_err(e)?;
        let mix = client.GetMixFormat().map_err(e)?;
        let (channels, rate, bits) = (
            (*mix).nChannels as usize,
            (*mix).nSamplesPerSec as f64,
            (*mix).wBitsPerSample,
        );
        let opened = client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            if flow == eRender {
                AUDCLNT_STREAMFLAGS_LOOPBACK
            } else {
                0
            },
            2_000_000,
            0,
            mix,
            None,
        );
        CoTaskMemFree(Some(mix as *const _));
        opened.map_err(e)?;
        let packets: IAudioCaptureClient = client.GetService().map_err(e)?;
        client.Start().map_err(e)?;
        let (mut left, mut count, mut silent) = (Vec::new(), 0u32, 0u32);
        let started = Instant::now();
        while started.elapsed() < span {
            std::thread::sleep(Duration::from_millis(10));
            while packets.GetNextPacketSize().map_err(e)? > 0 {
                let (mut data, mut frames, mut flags) = (std::ptr::null_mut::<u8>(), 0u32, 0u32);
                packets
                    .GetBuffer(&mut data, &mut frames, &mut flags, None, None)
                    .map_err(e)?;
                count += 1;
                let n = frames as usize * channels;
                if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || data.is_null() {
                    silent += 1;
                    left.extend(std::iter::repeat_n(0.0, frames as usize));
                } else if bits == 32 {
                    let v = std::slice::from_raw_parts(data.cast::<f32>(), n);
                    left.extend(v.iter().step_by(channels).map(|s| *s as f64));
                } else {
                    let v = std::slice::from_raw_parts(data.cast::<i16>(), n);
                    left.extend(v.iter().step_by(channels).map(|s| *s as f64 / 32768.0));
                }
                packets.ReleaseBuffer(frames).map_err(e)?;
            }
        }
        let _ = client.Stop();
        Ok(Heard {
            about: format!(
                "WASAPI {}, {bits}-bit {rate} Hz {channels} ch; {count} packets, {silent} flagged silent; {volume}",
                if flow == eRender {
                    "loopback of the default output"
                } else {
                    "default input"
                }
            ),
            left,
            rate,
        })
    }
}

/// The control for the tests that say this process is *not* in a capture: the output
/// device's loopback, which by construction contains everything played on the device,
/// must contain this process's tone. Both ways in are printed; the test asks that at
/// least one of them hears it.
#[test]
fn the_output_device_loopback_does_hear_this_process() {
    let _engine = engine();
    // Multithreaded, as the capture side's own thread is; cpal, asked first, would make
    // this thread single-threaded.
    let _com = Com::enter();
    if !have_output("endpoint control") {
        return;
    }
    let other = Player::elsewhere(SHARED_HZ);
    let (_ours, _) = tone(OURS_HZ).expect("this process cannot play");
    other.wait_until_playing();
    wait_for_session(std::process::id(), || None);

    let mut heard_us = false;
    for (way, heard) in [
        ("cpal", through_cpal(Duration::from_secs(2))),
        ("wasapi", through_wasapi(eRender, Duration::from_secs(2))),
    ] {
        match heard {
            Ok(h) => {
                let (u, s) = h.levels();
                eprintln!(
                    "endpoint control, {}: {:.2} s; this process {:.1} dBFS, other app {:.1}",
                    h.about,
                    h.left.len() as f64 / h.rate,
                    db(u),
                    db(s)
                );
                heard_us |= u >= PRESENT * AMPLITUDE;
            }
            Err(e) => eprintln!("endpoint control, {way}: could not capture: {e}"),
        }
    }
    match through_wasapi(eCapture, Duration::from_secs(2)) {
        Ok(h) => {
            let (u, s) = h.levels();
            eprintln!(
                "endpoint control, {}: {:.2} s; this process {:.1} dBFS, other app {:.1}",
                h.about,
                h.left.len() as f64 / h.rate,
                db(u),
                db(s)
            );
        }
        Err(e) => eprintln!("endpoint control, default input: could not capture: {e}"),
    }
    assert!(
        heard_us,
        "neither way into the output device's loopback hears this process's tone"
    );
}
