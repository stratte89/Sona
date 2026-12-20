//! The microphone's echo canceller against *this machine's* real audio stack.
//!
//! [`super::echo`]'s unit tests prove the canceller cancels a simulated room. What they
//! cannot prove is the part that actually goes wrong in the field: that on a particular
//! machine the reference it is handed corresponds to what the microphone hears — that
//! the playout stream really is publishing, that the capture callback really is running
//! the canceller, and that the delay between the two is one AEC3 can find. This plays a
//! known signal through the real playout, listens on the real microphone through the
//! real capture path, and compares what comes back with the canceller off and on.
//!
//! It makes noise and needs a sound server, so it is `#[ignore]`d and opt-in:
//!
//! ```text
//! SONA_AUDIO_LOOPBACK=1 SONA_DEBUG=1 cargo test --release --lib -- --ignored --nocapture microphone_canceller
//! ```
//!
//! On a desk with loudspeakers and a microphone that measures the room. With no speakers
//! to hand — or to run it silently — loop the output into a virtual microphone and it
//! measures the plumbing instead, which is the part worth measuring:
//!
//! ```text
//! pw-link <sink>:monitor_FL <virtual-source>:input_FL
//! ```
//!
//! `clients/desktop/scripts/local-e2e` builds exactly such a private, silent PipeWire.

use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use client_core::call::{AudioIo, SAMPLES_PER_FRAME};

/// Band-limited noise in syllable-length bursts — speech-shaped, and quiet.
struct Probe {
    state: u32,
    lo: f32,
    lower: f32,
    n: u64,
}

impl Probe {
    fn frame(&mut self, out: &mut [i16; SAMPLES_PER_FRAME]) {
        for s in out.iter_mut() {
            self.state = self
                .state
                .wrapping_mul(1_664_525)
                .wrapping_add(1_013_904_223);
            let white = (self.state >> 8) as f32 / 8_388_608.0 - 1.0;
            self.lo += 0.3 * (white - self.lo);
            self.lower += 0.02 * (self.lo - self.lower);
            let t = self.n as f32 / 48_000.0;
            self.n += 1;
            let envelope = (0.35 + 0.65 * (t * 4.0).sin().abs()).min(1.0);
            *s = ((self.lo - self.lower) * envelope * 2500.0) as i16;
        }
    }
}

/// Play the probe for `secs`, reading the microphone at the engine's cadence, and return
/// the microphone's level over the last `tail` seconds in dB (re full scale).
fn listen(
    audio: &mut crate::audio::ShellAudio,
    probe: Option<&mut Probe>,
    secs: u64,
    tail: u64,
) -> f32 {
    let mut probe = probe;
    let mut out = [0i16; SAMPLES_PER_FRAME];
    let mut mic = [0i16; SAMPLES_PER_FRAME];
    let (mut power, mut n) = (0.0f64, 0u64);
    let start = Instant::now();
    let mut next = start;
    while start.elapsed() < Duration::from_secs(secs) {
        if let Some(p) = probe.as_deref_mut() {
            p.frame(&mut out);
            audio.write_frame(&out);
        }
        while audio.read_frame(&mut mic) {
            if start.elapsed() >= Duration::from_secs(secs - tail) {
                power += mic
                    .iter()
                    .map(|s| (*s as f64 / 32768.0).powi(2))
                    .sum::<f64>();
                n += SAMPLES_PER_FRAME as u64;
            }
        }
        next += Duration::from_millis(20);
        std::thread::sleep(next.saturating_duration_since(Instant::now()));
    }
    10.0 * ((power / n.max(1) as f64) + 1e-12).log10() as f32
}

#[test]
#[ignore]
fn microphone_canceller_against_the_real_audio_stack() {
    if std::env::var("SONA_AUDIO_LOOPBACK").is_err() {
        eprintln!(
            "skipped: this test plays audible noise through the speakers.\n\
             Take your headphones off, then run it with SONA_AUDIO_LOOPBACK=1."
        );
        return;
    }
    // RNNoise would remove a noise probe on its own and take the credit.
    crate::audio::NOISE_SUPPRESSION.store(false, Ordering::Relaxed);
    crate::audio::ECHO_CANCELLATION.store(false, Ordering::Relaxed);
    let (mut audio, _aux) = match crate::audio::start() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("no audio on this machine ({e}) — nothing to measure");
            return;
        }
    };
    let mut probe = Probe {
        state: 1,
        lo: 0.0,
        lower: 0.0,
        n: 0,
    };

    let floor = listen(&mut audio, None, 3, 2);
    eprintln!("*** playing 20 s of quiet noise through this machine's speakers ***");
    let echo = listen(&mut audio, Some(&mut probe), 6, 4);
    crate::audio::ECHO_CANCELLATION.store(true, Ordering::Relaxed);
    let cancelled = listen(&mut audio, Some(&mut probe), 14, 5);
    eprintln!(
        "microphone level: {floor:.1} dB with nothing playing, {echo:.1} dB with the probe \
         playing and the canceller off, {cancelled:.1} dB with it on — {:.1} dB removed",
        echo - cancelled
    );
    if let Some(line) = crate::audio::echo::report() {
        eprintln!("{line}");
    }
    crate::audio::NOISE_SUPPRESSION.store(true, Ordering::Relaxed);

    if echo < floor + 10.0 {
        eprintln!(
            "NOT JUDGED: the probe barely reaches this microphone ({:.1} dB over its floor) — \
             a headset, or a muted input. There is no echo here to cancel.",
            echo - floor
        );
        return;
    }
    assert!(
        echo - cancelled > 15.0,
        "the microphone hears the playout {:.1} dB above its floor and the canceller only \
         took {:.1} dB of it away",
        echo - floor,
        echo - cancelled
    );
}
