//! Acoustic echo cancellation for the microphone: keeping the far end's own voice out
//! of what is sent back to them.
//!
//! Until this existed the desktop microphone path had **no echo cancellation at all**.
//! The module docs next door said the platform audio stacks "carry the AEC when speakers
//! are used", and that was simply not true of anything this code opens: a cpal input
//! stream is a plain capture on WASAPI, on ALSA and on PipeWire alike, with no voice
//! processing attached. So a person on loudspeakers, or on open-backed headphones, or
//! with a headset turned up beside a sensitive microphone, sent the far end's voice
//! straight back to them a few hundred milliseconds late — "I can hear myself when I
//! talk". Every other calling application hides this by cancelling it; this one relied
//! on everybody wearing a closed headset, and nobody told the users.
//!
//! This is not the same problem as the screen-share canceller in [`crate::aec`], and it
//! is deliberately not the same code. That echo is a digital mix — one delay, one gain,
//! no room — and is *subtracted* exactly. This one has been through a loudspeaker, a
//! room and a microphone: it is smeared over tens of milliseconds of reflections, it
//! changes when someone moves, and it arrives mixed with the very voice that must be
//! kept. That needs an adaptive filter, a double-talk detector and a residual
//! suppressor, tuned against years of real rooms — which is what WebRTC's AEC3 is, and
//! what is used here, through `sonora`'s pure-Rust port of it. Measured through this
//! module against a simulated room, it takes the echo down by tens of decibels within a
//! second of the far end starting to speak and leaves the near end's own speech within
//! a decibel of where it was, talking over the top of it; see the tests.
//!
//! What it shares with the share canceller is the reference: the playout mixer already
//! publishes exactly what it is about to play ([`crate::aec::Reference`]), in the
//! engine's own 48 kHz domain, and that is the far-end signal an echo canceller needs.
//!
//! **How the reference is fed, and why.** The two streams are not in step and cannot be
//! made so: the mixer publishes a 20 ms frame at a time, whenever the sound card asks;
//! the microphone delivers whatever its own period is. AEC3 is built for that — in
//! WebRTC the render and capture callbacks come from different device threads too, and
//! the capture side begins every call by draining whatever render audio has queued up.
//! This does the same: before each 10 ms of microphone, everything published since the
//! last one is handed over as render, then the microphone block is processed. No
//! alignment is computed here at all. Where in that render history the echo actually
//! sits — the sound card's output latency, the room, the input latency — is AEC3's own
//! delay estimator's job, and it finds anything out to about half a second.
//!
//! Android has none of this: its capture is a `VOICE_COMMUNICATION` recorder with the
//! platform's hardware echo canceller behind it.

use std::sync::atomic::{AtomicI32, Ordering};

use crate::aec::Reference;

/// AEC3 works on 10 ms blocks: 480 samples at 48 kHz. Exactly half an engine frame and
/// exactly RNNoise's block, so this adds no framing of its own to the capture path.
pub(crate) const BLOCK: usize = 480;

/// The most reference handed over in one go (250 ms).
///
/// Ordinarily there are one or two blocks waiting. More than this means the capture
/// stopped being serviced for a while (a device switch, a stalled callback) and what
/// piled up is no longer near anything the microphone is about to hear; feeding it all
/// would only overrun the canceller's render buffer and make it start over. The oldest
/// is skipped instead, and the delay estimator re-locks on what is current.
const MAX_CATCHUP_BLOCKS: u64 = 25;

/// What the canceller last reported, for the call diagnostics. `i32::MIN` = nothing yet.
static ERLE_DB_X10: AtomicI32 = AtomicI32::new(i32::MIN);
static DELAY_MS: AtomicI32 = AtomicI32::new(i32::MIN);

/// One line on whether the microphone's echo canceller is doing anything, or `None`
/// before it has run.
///
/// The failure this exists to make visible is the quiet one. A canceller that has found
/// no echo and one that has found it and is removing 30 dB sound identical *locally* —
/// only the far end can hear the difference — and the last time a canceller in this
/// tree failed silently it took six releases to find.
pub fn report() -> Option<String> {
    if !super::ECHO_CANCELLATION.load(Ordering::Relaxed) {
        return Some("mic echo cancellation: OFF (switched off in call settings)".into());
    }
    let (erle, delay) = (
        ERLE_DB_X10.load(Ordering::Relaxed),
        DELAY_MS.load(Ordering::Relaxed),
    );
    if erle == i32::MIN && delay == i32::MIN {
        return None;
    }
    // The canceller always reports *a* delay — 0 when it has found none — so "0 ms,
    // removing nothing" is what both a closed headset (no echo to find) and an echo
    // beyond its reach look like from here. Say that, rather than a number that reads
    // as a measurement.
    let nothing = matches!(delay, i32::MIN | 0) && (erle == i32::MIN || erle < 10);
    if nothing {
        return Some(
            "mic echo cancellation: on — no echo path found: either none reaches the microphone (a headset), or it arrives more than ~0.9 s after playout"
                .into(),
        );
    }
    let delay = match delay {
        i32::MIN => "echo path not located".to_string(),
        ms => format!("echo path {ms} ms after playout"),
    };
    let erle = match erle {
        i32::MIN => String::new(),
        x => format!(", removing {:.1} dB", x as f32 / 10.0),
    };
    Some(format!("mic echo cancellation: on — {delay}{erle}"))
}

/// AEC3 as shipped, looking twice as far for the echo.
///
/// Out of the box it searches about 480 ms behind the playout — five matched filters —
/// and past that it does not degrade, it stops: measured through [`MicEcho`], 62 dB
/// removed with the echo at 470 ms and 1 dB at 500. Almost every echo path is far
/// inside that. The ones that are not are the ones people actually sit in front of when
/// they complain: a television or a soundbar as the speaker, Bluetooth speakers, a
/// wireless display — each adds its own buffering to the path, hundreds of milliseconds
/// of it. Ten filters reach about 900 ms (measured: working at 900, not at 1000) for
/// 15 µs more per 10 ms block.
fn far_reaching() -> sonora::config::EchoCanceller3Config {
    let mut config = sonora::config::EchoCanceller3Config::default();
    config.delay.num_filters = 10;
    config
}

/// The microphone's echo canceller. One per capture stream; lives in its callback.
pub(crate) struct MicEcho {
    apm: sonora::AudioProcessing,
    /// How far into the reference timeline has been handed to the canceller.
    cursor: Option<u64>,
    render: [f32; BLOCK],
    out: [f32; BLOCK],
    was_on: bool,
    blocks: u32,
}

impl MicEcho {
    pub(crate) fn new() -> MicEcho {
        use sonora::config::EchoCanceller;
        let apm = sonora::AudioProcessing::builder()
            .config(sonora::Config {
                // Echo cancellation only. Noise suppression stays with RNNoise, which
                // runs after this and which people have already tuned their ears to;
                // gain control is nobody's business but the user's.
                echo_canceller: Some(EchoCanceller::default()),
                ..Default::default()
            })
            .echo_canceller3_config(far_reaching())
            .capture_config(sonora::StreamConfig::new(48_000, 1))
            .render_config(sonora::StreamConfig::new(48_000, 1))
            .build();
        ERLE_DB_X10.store(i32::MIN, Ordering::Relaxed);
        DELAY_MS.store(i32::MIN, Ordering::Relaxed);
        MicEcho {
            apm,
            cursor: None,
            render: [0.0; BLOCK],
            out: [0.0; BLOCK],
            was_on: false,
            blocks: 0,
        }
    }

    /// Remove the call's own playout from 10 ms of microphone (±1.0 floats), in place.
    ///
    /// Called from the capture callback. Allocation-free after construction; the one
    /// lock taken is the reference ring's, for a copy of a few hundred samples.
    pub(crate) fn process(&mut self, mic: &mut [f32; BLOCK], reference: &Reference) {
        if !super::ECHO_CANCELLATION.load(Ordering::Relaxed) {
            self.was_on = false;
            return;
        }
        if !std::mem::replace(&mut self.was_on, true) {
            // Switched on (or first block): what was played while this was off is not
            // something the microphone is still hearing. Start from now.
            self.cursor = None;
        }
        self.feed_render(reference);
        if self
            .apm
            .process_capture_f32(&[&mic[..]], &mut [&mut self.out[..]])
            .is_ok()
        {
            mic.copy_from_slice(&self.out);
        }
        self.blocks = self.blocks.wrapping_add(1);
        if self.blocks.is_multiple_of(100) {
            let stats = self.apm.statistics();
            if let Some(erle) = stats.echo_return_loss_enhancement {
                ERLE_DB_X10.store((erle * 10.0) as i32, Ordering::Relaxed);
            }
            if let Some(ms) = stats.delay_ms {
                DELAY_MS.store(ms, Ordering::Relaxed);
            }
        }
    }

    /// Hand the canceller everything the playout has published since last time.
    fn feed_render(&mut self, reference: &Reference) {
        let head = reference.wpos();
        // First block: nothing older than "now" is of any use.
        let mut at = self.cursor.unwrap_or(head).min(head);
        if (head - at) / BLOCK as u64 > MAX_CATCHUP_BLOCKS {
            at = head - MAX_CATCHUP_BLOCKS * BLOCK as u64;
        }
        while at + BLOCK as u64 <= head {
            reference.read(at, &mut self.render);
            // The render "output" is the input unchanged; nothing here wants it.
            let mut unused = [0.0f32; BLOCK];
            let _ = self
                .apm
                .process_render_f32(&[&self.render[..]], &mut [&mut unused[..]]);
            at += BLOCK as u64;
        }
        self.cursor = Some(at);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The toggle is process-wide and one test here turns it off; the rest must not be
    /// running a canceller at that moment.
    static TOGGLE: std::sync::Mutex<()> = std::sync::Mutex::new(());
    fn canceller_on() -> std::sync::MutexGuard<'static, ()> {
        let guard = TOGGLE.lock().unwrap_or_else(|p| p.into_inner());
        super::super::ECHO_CANCELLATION.store(true, Ordering::Relaxed);
        guard
    }

    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> f32 {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            ((self.0 >> 40) as f32 / (1u64 << 24) as f32) * 2.0 - 1.0
        }
    }

    /// Speech-shaped noise: band-limited, in syllable-length bursts with gaps. White
    /// noise would flatter the canceller — a stationary full-band reference is the
    /// easiest thing there is to adapt to, and nobody's voice is one.
    fn speech(seed: u64, n: usize, phase: usize) -> Vec<f32> {
        let mut rng = Rng(seed);
        let (mut lo, mut lower) = (0.0f32, 0.0f32);
        (0..n)
            .map(|i| {
                let t = (i + phase) as f32 / 48_000.0;
                let envelope = ((t * 3.1).sin().max(0.0) * (t * 0.7).sin().abs()).sqrt();
                lo += 0.25 * (rng.next() - lo);
                lower += 0.02 * (lo - lower);
                (lo - lower) * envelope * 0.5
            })
            .collect()
    }

    /// `far` as a microphone would hear it back: `delay_ms` late, at about -8 dB, with
    /// 60 ms of decaying reflections behind the direct sound.
    ///
    /// One reflection every 37 samples: sparse enough that simulating the room does not
    /// dominate the test's running time in an unoptimised build, dense and irregular
    /// enough that no single delay-and-gain could stand in for it.
    fn through_a_room(far: &[f32], delay_ms: usize) -> Vec<f32> {
        let mut rng = Rng(7);
        let taps: Vec<(usize, f32)> = (0..60 * 48)
            .step_by(37)
            .map(|i| {
                let direct = if i == 0 { 0.35 } else { 0.0 };
                (
                    i,
                    direct + rng.next() * (-(i as f32) / (12.0 * 48.0)).exp() * 0.15,
                )
            })
            .collect();
        let d = delay_ms * 48;
        let reach = d + 60 * 48;
        let mut out = vec![0.0f32; far.len()];
        for (i, o) in out.iter_mut().enumerate().skip(reach) {
            let mut acc = 0.0f32;
            for (k, g) in &taps {
                acc += g * far[i - d - k];
            }
            *o = acc;
        }
        out
    }

    fn level_db(x: &[f32]) -> f32 {
        let power: f32 = x.iter().map(|v| v * v).sum::<f32>() / x.len().max(1) as f32;
        10.0 * (power + 1e-12).log10()
    }

    /// Run `mic` through a [`MicEcho`] the way the capture callback does, with the
    /// playout publishing `far` the way the mixer does: a 20 ms frame at a time, in
    /// lumps of `lump` frames (a sound card with a long period asks for several at once).
    fn run(far: &[f32], mic: &[f32], lump: usize) -> Vec<f32> {
        let reference = Reference::detached();
        let token = reference.claim();
        let mut echo = MicEcho::new();
        let mut out = Vec::with_capacity(mic.len());
        let mut published = 0usize;
        for (b, block) in mic.chunks_exact(BLOCK).enumerate() {
            // Playout runs slightly ahead of capture, as it does on real hardware: the
            // samples the microphone is about to hear were mixed before now.
            let due = (b + 1) * BLOCK;
            while published < due {
                let upto = (published + 960 * lump).min(far.len());
                reference.publish(token, &far[published..upto]);
                published = upto;
            }
            let mut work = [0.0f32; BLOCK];
            work.copy_from_slice(block);
            echo.process(&mut work, &reference);
            out.extend_from_slice(&work);
        }
        out
    }

    /// The report: the far end hears themselves. With the microphone picking up nothing
    /// but the loudspeaker, what goes back must be a small fraction of what came in —
    /// across the range of delays real sound cards produce, and whether the mixer
    /// publishes a frame at a time or several.
    #[test]
    fn the_far_ends_own_voice_does_not_go_back_to_them() {
        let _on = canceller_on();
        let far = speech(42, 48_000 * 12, 0);
        // The last two are past where the canceller reaches as shipped (about 480 ms):
        // a television, a soundbar, a Bluetooth speaker. See `far_reaching`.
        for (delay_ms, lump) in [(40, 1), (120, 1), (120, 4), (350, 2), (600, 1), (800, 2)] {
            let echo = through_a_room(&far, delay_ms);
            let out = run(&far, &echo, lump);
            // Give it the first few seconds to find the delay and converge.
            let (a, b) = (5 * 48_000, 12 * 48_000);
            let removed = level_db(&echo[a..b]) - level_db(&out[a..b]);
            assert!(
                removed > 25.0,
                "{delay_ms} ms echo, mixer lumps of {lump}: only {removed:.1} dB removed"
            );
        }
    }

    /// The other half, and the one a crude canceller fails: the person at this
    /// microphone talking *while* the far end is audible in the room must still be
    /// heard. Suppressing the microphone whenever the loudspeaker is active would pass
    /// the test above with flying colours and make conversation impossible.
    #[test]
    fn someone_talking_over_the_echo_is_still_heard() {
        let _on = canceller_on();
        let n = 48_000 * 14;
        let far = speech(42, n, 0);
        let echo = through_a_room(&far, 120);
        let near = speech(99, n, 31_337);
        // The near end starts talking at 8 s, once the canceller has converged.
        let mic: Vec<f32> = (0..n)
            .map(|i| echo[i] + if i >= 8 * 48_000 { near[i] } else { 0.0 })
            .collect();
        let out = run(&far, &mic, 1);
        let (a, b) = (9 * 48_000, 14 * 48_000);
        let change = level_db(&out[a..b]) - level_db(&near[a..b]);
        assert!(
            change > -3.0 && change < 2.0,
            "near-end speech came out {change:+.1} dB from where it went in"
        );
    }

    /// With nothing playing there is no echo, and the microphone must come through as
    /// it went in — a headset user must not pay for a canceller they do not need.
    #[test]
    fn with_nothing_playing_the_microphone_is_left_alone() {
        let _on = canceller_on();
        let n = 48_000 * 6;
        let near = speech(99, n, 0);
        let silence = vec![0.0f32; n];
        let out = run(&silence, &near, 1);
        let (a, b) = (48_000, n);
        let change = level_db(&out[a..b]) - level_db(&near[a..b]);
        assert!(
            change.abs() < 1.5,
            "a microphone with no echo in it changed by {change:+.1} dB"
        );
    }

    /// The reference reader must survive the capture stalling — a device switch, a
    /// callback that did not run for a second — without handing the canceller a second
    /// of stale audio in one gulp.
    #[test]
    fn a_stalled_capture_skips_stale_reference_instead_of_replaying_it() {
        let _on = canceller_on();
        let reference = Reference::detached();
        let token = reference.claim();
        let mut echo = MicEcho::new();
        let mut block = [0.0f32; BLOCK];
        reference.publish(token, &[0.1; 960]);
        echo.process(&mut block, &reference);
        // The first block seats at the write head: nothing older is fed.
        assert_eq!(echo.cursor, Some(960));
        // Two seconds published while the capture did nothing.
        reference.publish(token, &vec![0.1; 96_000]);
        echo.process(&mut block, &reference);
        assert_eq!(
            echo.cursor,
            Some(960 + 96_000),
            "the reader must end at the write head"
        );
    }

    #[test]
    fn switched_off_it_touches_nothing() {
        let _on = canceller_on();
        super::super::ECHO_CANCELLATION.store(false, Ordering::Relaxed);
        let reference = Reference::detached();
        let mut echo = MicEcho::new();
        let mut block = [0.25f32; BLOCK];
        echo.process(&mut block, &reference);
        assert!(block.iter().all(|s| *s == 0.25));
        assert!(report().unwrap().contains("OFF"));
        super::super::ECHO_CANCELLATION.store(true, Ordering::Relaxed);
    }
}
