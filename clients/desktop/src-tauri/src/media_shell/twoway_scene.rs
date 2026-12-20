//! Programme material and measuring tape for [`super::twoway_test`].
//!
//! Everything is synthesised and deterministic — nothing is downloaded, and a run can be
//! repeated sample for sample. The material is chosen for what it does to a correlation,
//! because that is what the canceller runs on:
//!
//! * **Music** is loop-built the way most of it is: a drum machine whose every hit is the
//!   same samples, a bass and a pad following a four-bar progression, and a lead line that
//!   never quite repeats. The drums make it *periodic* — the case that refuses or fools a
//!   delay estimator — and the lead is what lets a correct estimator win anyway.
//! * **Speech** is pitched, formant-shaped syllables in phrases with real silences between
//!   them — `docs/CALL_AUDIO.md`: "test the canceller with speech that has silences in it".

use std::f32::consts::{PI, TAU};
use std::io::Write;
use std::path::Path;

pub(super) const SR: usize = 48_000;

/// The same congruential generator every harness here uses; no rand dependency.
pub(super) struct Rng(pub u32);

impl Rng {
    pub(super) fn next(&mut self) -> f32 {
        self.0 = self.0.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        (self.0 >> 8) as f32 / 8_388_608.0 - 1.0
    }
    fn unit(&mut self) -> f32 {
        0.5 * (self.next() + 1.0)
    }
    fn range(&mut self, lo: f32, hi: f32) -> f32 {
        lo + (hi - lo) * self.unit()
    }
    fn pick<T: Copy>(&mut self, of: &[T]) -> T {
        of[((self.unit() * of.len() as f32) as usize).min(of.len() - 1)]
    }
}

/// One period of a waveform with the given harmonic amplitudes, read by phase.
struct Table(Vec<f32>);

const TABLE: usize = 4096;

impl Table {
    fn new(harmonics: &[f32]) -> Table {
        Table(
            (0..TABLE)
                .map(|i| {
                    let p = i as f32 / TABLE as f32 * TAU;
                    harmonics
                        .iter()
                        .enumerate()
                        .map(|(h, a)| a * ((h + 1) as f32 * p).sin())
                        .sum()
                })
                .collect(),
        )
    }

    /// `phase` in cycles.
    fn at(&self, phase: f32) -> f32 {
        let x = phase.fract() * TABLE as f32;
        let i = x as usize;
        let (a, b) = (self.0[i % TABLE], self.0[(i + 1) % TABLE]);
        a + (b - a) * (x - i as f32)
    }
}

/// Equal-power pan, 0 = left, 1 = right, normalised so the centre is unity.
fn pan(p: f32) -> [f32; 2] {
    let a = p.clamp(0.0, 1.0) * PI / 2.0;
    [a.cos() * 2f32.sqrt(), a.sin() * 2f32.sqrt()]
}

fn mix_in(out: &mut [[f32; 2]], at: usize, sample: &[f32], gain: f32, p: f32) {
    let g = pan(p);
    for (o, s) in out.iter_mut().skip(at).zip(sample) {
        o[0] += s * gain * g[0];
        o[1] += s * gain * g[1];
    }
}

/// A tone of `len` samples: `table` at `hz` (slightly apart on the two sides), shaped by
/// `env(seconds in)`.
#[allow(clippy::too_many_arguments)]
fn note(
    out: &mut [[f32; 2]],
    at: usize,
    len: usize,
    table: &Table,
    hz: f32,
    spread: f32,
    gain: f32,
    p: f32,
    env: impl Fn(f32) -> f32,
) {
    let g = pan(p);
    let (fl, fr) = (hz * (1.0 + spread), hz * (1.0 - spread));
    for (i, o) in out.iter_mut().skip(at).take(len).enumerate() {
        let t = i as f32 / SR as f32;
        let e = env(t) * gain;
        o[0] += table.at(fl * t) * e * g[0];
        o[1] += table.at(fr * t) * e * g[1];
    }
}

/// Seeded like the rest: two tracks built from the *same* kick sample correlate with each
/// other at every pair of hits, which two unrelated pieces of music do not.
fn kick(rng: &mut Rng) -> Vec<f32> {
    let (base, sweep) = (rng.range(42.0, 60.0), rng.range(70.0, 130.0));
    let (fall, decay) = (rng.range(0.025, 0.05), rng.range(0.12, 0.2));
    let mut phase = 0.0f32;
    (0..SR * 3 / 10)
        .map(|i| {
            let t = i as f32 / SR as f32;
            phase += (base + sweep * (-t / fall).exp()) / SR as f32;
            let click = if t < 0.003 { 0.3 * rng.next() } else { 0.0 };
            (TAU * phase).sin() * (-t / decay).exp() + click
        })
        .collect()
}

fn snare(rng: &mut Rng) -> Vec<f32> {
    let mut last = 0.0;
    (0..SR / 5)
        .map(|i| {
            let t = i as f32 / SR as f32;
            let n = rng.next();
            let crack = (n - last) * 0.5;
            last = n;
            crack * (-t / 0.07).exp() + 0.5 * (TAU * 185.0 * t).sin() * (-t / 0.05).exp()
        })
        .collect()
}

fn hat(rng: &mut Rng) -> Vec<f32> {
    let (mut a, mut b) = (0.0, 0.0);
    (0..SR * 8 / 100)
        .map(|i| {
            let t = i as f32 / SR as f32;
            let n = rng.next();
            let hiss = (n - 2.0 * a + b) * 0.25;
            (b, a) = (a, n);
            hiss * (-t / 0.02).exp()
        })
        .collect()
}

/// Scale to `rms` (both channels together), then round off any peak past 0.9 so nothing
/// reaches full scale.
fn normalise(out: &mut [[f32; 2]], rms: f32) {
    let e: f64 = out
        .iter()
        .map(|s| (s[0] as f64).powi(2) + (s[1] as f64).powi(2))
        .sum::<f64>()
        / (2 * out.len().max(1)) as f64;
    let k = rms / (e.sqrt() as f32).max(1e-9);
    for s in out.iter_mut().flatten() {
        let v = *s * k;
        *s = if v.abs() > 0.9 {
            v.signum() * (0.9 + 0.1 * ((v.abs() - 0.9) / 0.1).tanh())
        } else {
            v
        };
    }
}

/// A loop-built track, stereo, `secs` long, at `rms` overall.
pub(super) fn music(seed: u32, bpm: f32, root: f32, secs: f32, rms: f32) -> Vec<[f32; 2]> {
    const PROGRESSION: [[i32; 3]; 4] = [[0, 4, 7], [7, 11, 14], [9, 12, 16], [5, 9, 12]];
    const SCALE: [i32; 8] = [0, 2, 4, 7, 9, 12, 14, 16];
    let n = (secs * SR as f32) as usize;
    let mut out = vec![[0.0f32; 2]; n];
    let mut rng = Rng(seed);
    let eighth = (30.0 / bpm * SR as f32) as usize;
    // Rendered once and replayed on every hit, as a drum machine does.
    let (kick, snare, hat) = (kick(&mut rng), snare(&mut rng), hat(&mut rng));
    let saw = Table::new(&(1..=10).map(|h| 1.0 / h as f32).collect::<Vec<_>>());
    let pluck = Table::new(&[1.0, 0.5, 0.33, 0.25, 0.2, 0.16]);
    let bell = Table::new(&[1.0, 0.3, 0.15]);
    let semis = |s: i32| 2f32.powf(s as f32 / 12.0);
    for e in 0..n / eighth + 1 {
        let at = e * eighth;
        let (bar, pos) = (e / 8, e % 8);
        let chord = PROGRESSION[bar % 4];
        if matches!(pos, 0 | 3 | 4) {
            mix_in(&mut out, at, &kick, 0.9, 0.5);
        }
        if matches!(pos, 2 | 6) {
            mix_in(&mut out, at, &snare, 0.55, 0.5);
        }
        mix_in(
            &mut out,
            at,
            &hat,
            if pos % 2 == 1 { 0.3 } else { 0.2 },
            0.65,
        );
        note(
            &mut out,
            at,
            eighth,
            &pluck,
            root * semis(chord[0]),
            0.0,
            0.35,
            0.5,
            |t| (-t / 0.12).exp(),
        );
        if rng.unit() < 0.55 {
            let hz = root * 4.0 * semis(rng.pick(&SCALE));
            let p = rng.range(0.2, 0.8);
            note(&mut out, at, eighth * 3 / 2, &bell, hz, 0.0, 0.22, p, |t| {
                (t / 0.005).min(1.0) * (-t / 0.18).exp()
            });
        }
        if pos == 0 {
            let dur = (8 * eighth) as f32 / SR as f32;
            for (k, t) in chord.iter().enumerate() {
                note(
                    &mut out,
                    at,
                    8 * eighth,
                    &saw,
                    root * 2.0 * semis(*t),
                    0.003,
                    0.07,
                    0.3 + 0.2 * k as f32,
                    |s| (s / 0.06).min(1.0) * ((dur - s) / 0.12).clamp(0.0, 1.0),
                );
            }
        }
    }
    normalise(&mut out, rms);
    out
}

/// Two-pole resonator: one formant.
struct Formant {
    a1: f32,
    a2: f32,
    g: f32,
    y1: f32,
    y2: f32,
}

impl Formant {
    fn new(hz: f32, bw: f32) -> Formant {
        let r = (-PI * bw / SR as f32).exp();
        Formant {
            a1: 2.0 * r * (TAU * hz / SR as f32).cos(),
            a2: -r * r,
            g: 1.0 - r,
            y1: 0.0,
            y2: 0.0,
        }
    }
    fn run(&mut self, x: f32) -> f32 {
        let y = self.g * x + self.a1 * self.y1 + self.a2 * self.y2;
        (self.y2, self.y1) = (self.y1, y);
        y
    }
}

/// Someone talking, mono, `secs` long: phrases of syllables with gaps between words and
/// pauses between phrases. `rms` is the level while they are talking.
///
/// Still more periodic than a person. What the delay search makes of a signal is how far
/// its own best delay stands above the next best one more than 5 ms away (it refuses
/// under 1.5×): this voice gives a median of 1.17, the spoken channel names every desktop
/// ships give 1.51, and a text-to-speech voice 1.07. Use [`recorded_voice`] for numbers
/// that are meant to stand for a call.
pub(super) fn speech(seed: u32, secs: f32, rms: f32) -> Vec<f32> {
    const VOWELS: [[f32; 3]; 7] = [
        [730.0, 1090.0, 2440.0],
        [270.0, 2290.0, 3010.0],
        [300.0, 870.0, 2240.0],
        [530.0, 1840.0, 2480.0],
        [570.0, 840.0, 2410.0],
        [640.0, 1190.0, 2390.0],
        [440.0, 1020.0, 2240.0],
    ];
    let n = (secs * SR as f32) as usize;
    let mut out = vec![0.0f32; n];
    let mut rng = Rng(seed);
    let mut t = SR / 2;
    while t < n {
        let phrase_end = (t + (rng.range(1.2, 4.5) * SR as f32) as usize).min(n);
        let base = rng.range(95.0, 175.0);
        let phrase_start = t;
        while t < phrase_end {
            if rng.unit() < 0.3 {
                // A fricative onset: hiss, no pitch.
                let len = (rng.range(0.04, 0.09) * SR as f32) as usize;
                let mut last = 0.0;
                for s in out.iter_mut().skip(t).take(len) {
                    let x = rng.next();
                    *s += (x - last) * 0.15;
                    last = x;
                }
                t += len;
            }
            let len = (rng.range(0.10, 0.26) * SR as f32) as usize;
            let v = rng.pick(&VOWELS);
            let mut f = [
                Formant::new(v[0], 80.0),
                Formant::new(v[1], 100.0),
                Formant::new(v[2], 150.0),
            ];
            // Pitch falls across a phrase and glides within a syllable, and no two
            // periods are quite the same length or strength (jitter, shimmer). A voice
            // without those is a buzzer: periodic enough that a delay one pitch period
            // off correlates as well as the true one, which no real voice does.
            let fall = 1.0 - 0.15 * (t - phrase_start) as f32 / (phrase_end - phrase_start) as f32;
            let (from, to) = (
                base * fall * (1.0 + 0.12 * rng.next()),
                base * fall * (1.0 + 0.12 * rng.next()),
            );
            let (mut phase, mut lp1, mut lp2) = (0.0f32, 0.0f32, 0.0f32);
            let mut jitter = 1.0f32;
            let alpha = 1.0 - (-TAU * 250.0 / SR as f32).exp();
            for (i, s) in out.iter_mut().skip(t).take(len).enumerate() {
                let tt = i as f32 / SR as f32;
                let f0 = from + (to - from) * i as f32 / len as f32;
                phase += f0 * jitter / SR as f32;
                let pulse = if phase >= 1.0 {
                    phase -= 1.0;
                    jitter = 1.0 + 0.03 * rng.next();
                    1.0 + 0.2 * rng.next()
                } else {
                    0.0
                };
                // Breath under the voicing.
                let breath = 0.04 * rng.next();
                lp1 += alpha * (pulse * 40.0 - lp1);
                lp2 += alpha * (lp1 - lp2);
                let x = lp2 + breath;
                let edge = (tt / 0.025)
                    .min(((len - i) as f32 / SR as f32) / 0.025)
                    .min(1.0);
                let shaped = f[0].run(x) + 0.6 * f[1].run(x) + 0.3 * f[2].run(x);
                *s += shaped * 0.5 * (1.0 - (PI * edge).cos());
            }
            t += len + (rng.range(0.02, 0.08) * SR as f32) as usize;
        }
        t += (rng.range(0.4, 2.5) * SR as f32) as usize;
    }
    let active: Vec<f32> = out.iter().copied().filter(|s| *s != 0.0).collect();
    let e = active.iter().map(|s| (*s as f64).powi(2)).sum::<f64>() / active.len().max(1) as f64;
    let k = rms / (e.sqrt() as f32).max(1e-9);
    out.iter_mut()
        .for_each(|s| *s = (*s * k).clamp(-0.95, 0.95));
    out
}

/// A recording of a real voice (a 16-bit WAV at 48 kHz), said over and over with pauses
/// of a second or two between, at `rms` while talking. `SONA_TWOWAY_VOICE`: the spoken
/// channel names every desktop ships (`/usr/share/sounds/freedesktop/stereo/audio-channel-*.oga`,
/// decoded and joined) are a real voice, and nothing has to be downloaded.
pub(super) fn recorded_voice(path: &Path, seed: u32, secs: f32, rms: f32) -> Option<Vec<f32>> {
    said_over_and_over(path, seed, secs, rms, (0.5, 2.0))
}

/// Somebody talking almost without a break — a lecture, a video of a person speaking —
/// as the programme being shared: a recording said over and over with a tenth to a third
/// of a second between, both channels, at `rms` while talking (`SONA_TWOWAY_MINE=speech`).
pub(super) fn recorded_programme(path: &Path, secs: f32, rms: f32) -> Option<Vec<[f32; 2]>> {
    let mono = said_over_and_over(path, 11, secs, rms, (0.1, 0.3))?;
    Some(mono.into_iter().map(|s| [s, s]).collect())
}

fn said_over_and_over(
    path: &Path,
    seed: u32,
    secs: f32,
    rms: f32,
    (gap_lo, gap_hi): (f32, f32),
) -> Option<Vec<f32>> {
    let bytes = std::fs::read(path).ok()?;
    let channels = u16::from_le_bytes(bytes.get(22..24)?.try_into().ok()?) as usize;
    let rate = u32::from_le_bytes(bytes.get(24..28)?.try_into().ok()?);
    let data = bytes.windows(4).position(|w| w == b"data")? + 8;
    if rate != SR as u32 || channels == 0 {
        return None;
    }
    let said: Vec<f32> = bytes[data..]
        .chunks_exact(2 * channels)
        .map(|f| {
            f.chunks_exact(2)
                .map(|b| i16::from_le_bytes([b[0], b[1]]) as f32 / 32768.0)
                .sum::<f32>()
                / channels as f32
        })
        .collect();
    let n = (secs * SR as f32) as usize;
    let mut out = Vec::with_capacity(n + said.len());
    let mut rng = Rng(seed);
    while out.len() < n {
        out.extend_from_slice(&said);
        out.resize(
            out.len() + (rng.range(gap_lo, gap_hi) * SR as f32) as usize,
            0.0,
        );
    }
    out.truncate(n);
    // Level while talking: over the 20 ms stretches that are more than a whisper.
    let frames: Vec<f64> = out
        .chunks(960)
        .map(|c| c.iter().map(|s| (*s as f64).powi(2)).sum::<f64>() / c.len() as f64)
        .collect();
    let mean = frames.iter().sum::<f64>() / frames.len().max(1) as f64;
    let loud: Vec<f64> = frames.into_iter().filter(|e| *e > 0.05 * mean).collect();
    let e = loud.iter().sum::<f64>() / loud.len().max(1) as f64;
    let k = rms / (e.sqrt() as f32).max(1e-9);
    out.iter_mut()
        .for_each(|s| *s = (*s * k).clamp(-0.95, 0.95));
    Some(out)
}

pub(super) fn write_wav(path: &Path, frames: &[[f32; 2]]) -> std::io::Result<()> {
    let mut f = std::io::BufWriter::new(std::fs::File::create(path)?);
    let data = (frames.len() * 4) as u32;
    f.write_all(b"RIFF")?;
    f.write_all(&(36 + data).to_le_bytes())?;
    f.write_all(b"WAVEfmt ")?;
    f.write_all(&16u32.to_le_bytes())?;
    f.write_all(&1u16.to_le_bytes())?;
    f.write_all(&2u16.to_le_bytes())?;
    f.write_all(&(SR as u32).to_le_bytes())?;
    f.write_all(&(SR as u32 * 4).to_le_bytes())?;
    f.write_all(&4u16.to_le_bytes())?;
    f.write_all(&16u16.to_le_bytes())?;
    f.write_all(b"data")?;
    f.write_all(&data.to_le_bytes())?;
    for s in frames {
        for c in s {
            f.write_all(&((c.clamp(-1.0, 1.0) * 32767.0) as i16).to_le_bytes())?;
        }
    }
    f.flush()
}

// ── Measuring ───────────────────────────────────────────────────────────────────────

/// Where does `needle` start in `hay`? Normalised cross-correlation over every position:
/// found on an 8× decimated copy, then refined sample by sample. Returns the index and
/// the correlation there.
pub(super) fn locate(needle: &[f32], hay: &[f32]) -> (usize, f64) {
    const D: usize = 8;
    let dec = |v: &[f32]| -> Vec<f32> {
        v.chunks_exact(D)
            .map(|c| c.iter().sum::<f32>() / D as f32)
            .collect()
    };
    let (nd, hd) = (dec(needle), dec(hay));
    let size = (hd.len() + nd.len()).next_power_of_two();
    let fft = crate::aec::delay::Fft::new(size);
    let (mut ar, mut ai) = (vec![0.0f32; size], vec![0.0f32; size]);
    let (mut br, mut bi) = (vec![0.0f32; size], vec![0.0f32; size]);
    ar[..hd.len()].copy_from_slice(&hd);
    br[..nd.len()].copy_from_slice(&nd);
    fft.run(&mut ar, &mut ai, false);
    fft.run(&mut br, &mut bi, false);
    for i in 0..size {
        let (re, im) = (ar[i] * br[i] + ai[i] * bi[i], ai[i] * br[i] - ar[i] * bi[i]);
        ar[i] = re;
        ai[i] = im;
    }
    fft.run(&mut ar, &mut ai, true);
    let mut prefix = vec![0.0f64; hd.len() + 1];
    for (i, v) in hd.iter().enumerate() {
        prefix[i + 1] = prefix[i] + (*v as f64).powi(2);
    }
    let mut best = (0usize, f64::MIN);
    for k in 0..=hd.len().saturating_sub(nd.len()) {
        let e = (prefix[k + nd.len()] - prefix[k]).max(1e-12).sqrt();
        let r = ar[k] as f64 / e;
        if r > best.1 {
            best = (k, r);
        }
    }
    let coarse = best.0 * D;
    let lo = coarse.saturating_sub(2 * D);
    let hi = (coarse + 2 * D).min(hay.len().saturating_sub(needle.len()));
    (lo..=hi)
        .map(|k| (k, correlation(needle, &hay[k..k + needle.len()])))
        .fold((coarse, f64::MIN), |b, c| if c.1 > b.1 { c } else { b })
}

pub(super) fn correlation(a: &[f32], b: &[f32]) -> f64 {
    let (mut ab, mut aa, mut bb) = (0.0f64, 0.0f64, 0.0f64);
    for (x, y) in a.iter().zip(b) {
        ab += *x as f64 * *y as f64;
        aa += (*x as f64).powi(2);
        bb += (*y as f64).powi(2);
    }
    ab / (aa * bb).sqrt().max(1e-18)
}

pub(super) fn db(ratio: f64) -> f64 {
    10.0 * ratio.max(1e-12).log10()
}
