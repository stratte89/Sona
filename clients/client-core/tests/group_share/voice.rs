//! Synthetic voices that say who is talking, and ears that tell them apart in the mix.
//!
//! `share_uplink.rs` measures voice lateness with a click at the top of every second and
//! a listener noting how far past the top of its second it heard it. A group call plays
//! every member mixed into one output, so here each member speaks on a frequency of its
//! own ([`tone_hz`]): a quiet steady tone (so every frame it sends is recognisable in the
//! mix — "received" is counted per sender and frame), and the same tone five times louder
//! for the first frame read after each second begins — the click, timed exactly as in
//! `share_uplink.rs`, so the lateness numbers are comparable with the 1:1 gates. The
//! listener runs a Goertzel filter per member over every 20 ms the engine plays.
//!
//! The tones sit on whole multiples of 50 Hz, so each completes whole cycles in a 960-sample
//! frame and the filters do not hear each other; levels are low enough that eight of them
//! clicking at once do not clip the mix (`run_group_call` saturates).

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use client_core::call::{AudioIo, SAMPLES_PER_FRAME};

/// Members a mesh may have (the product's cap).
pub const MAX_MEMBERS: usize = 8;

/// Member `i`'s frequency.
pub fn tone_hz(i: usize) -> f32 {
    500.0 + 250.0 * i as f32
}

/// The steady tone's amplitude, and the click's.
const CARRIER: f32 = 800.0;
const CLICK: f32 = 4000.0;
/// Heard at all: a third of the steady tone.
const PRESENT: f32 = CARRIER * 0.35;
/// A click: halfway between the tone and the click (the codec's delay spreads a click
/// over two output frames, about two thirds of it in the first).
const LOUD: f32 = (CARRIER + CLICK) / 2.0;

/// What one member's voice did and heard, shared with the harness.
#[derive(Default)]
pub struct VoiceRec {
    /// When the engine read each frame (its voice tick), µs from the epoch.
    pub ticks: Mutex<Vec<u64>>,
    /// Per sender index: `(ms heard, ms past the top of its second)` for each click.
    pub clicks: Mutex<Vec<Vec<(u32, u32)>>>,
    /// Per sender index: when each 20 ms frame carrying that sender was played, ms.
    pub heard: Mutex<Vec<Vec<u32>>>,
    /// Per sender index: the steady tone's level as last measured (diagnostics).
    pub level: Mutex<Vec<f32>>,
}

impl VoiceRec {
    pub fn new() -> Arc<VoiceRec> {
        Arc::new(VoiceRec {
            ticks: Mutex::default(),
            clicks: Mutex::new(vec![Vec::new(); MAX_MEMBERS]),
            heard: Mutex::new(vec![Vec::new(); MAX_MEMBERS]),
            level: Mutex::new(vec![0.0; MAX_MEMBERS]),
        })
    }
}

/// A member's microphone and speaker.
pub struct SynthVoice {
    me: usize,
    epoch: Instant,
    /// The second the last click was for.
    clicked: u64,
    phase: f32,
    rec: Arc<VoiceRec>,
    /// Per sender: the last frame was loud (rising edges only).
    loud: [bool; MAX_MEMBERS],
    /// Per sender: Goertzel coefficient.
    coeff: [f32; MAX_MEMBERS],
    /// Silence instead of the tone while set (the harness's mute is the engine's; this
    /// is a microphone with nothing to say).
    pub quiet: Arc<AtomicBool>,
    /// A real microphone ([`SynthVoice::real_mic`]), or one that speaks when asked.
    mic: Option<MicRing>,
}

/// The desktop shell's capture ring: frames made on the clock whether or not anyone reads
/// them, the oldest dropped past `CAPTURE_RING_FRAMES` (6), `drop_stale_capture` keeping
/// `CAPTURE_CUSHION` (2) — `clients/desktop/src-tauri/src/audio/mod.rs`.
struct MicRing {
    frames: VecDeque<[i16; SAMPLES_PER_FRAME]>,
    /// Frames made since the epoch (the next one's number).
    made: u64,
}

const MIC_RING: usize = 6;
const MIC_CUSHION: usize = 2;

impl SynthVoice {
    pub fn new(me: usize, epoch: Instant, rec: Arc<VoiceRec>) -> SynthVoice {
        let mut coeff = [0.0; MAX_MEMBERS];
        for (i, c) in coeff.iter_mut().enumerate() {
            *c = 2.0 * (2.0 * std::f32::consts::PI * tone_hz(i) / 48_000.0).cos();
        }
        SynthVoice {
            me,
            epoch,
            clicked: epoch.elapsed().as_secs(),
            phase: 0.0,
            rec,
            loud: [false; MAX_MEMBERS],
            coeff,
            quiet: Arc::default(),
            mic: None,
        }
    }

    /// A microphone that keeps time: frames are made on the clock into a ring,
    /// as a sound card's callback fills the shell's capture ring, whether or not the engine
    /// reads them; the click is in the frame made at the top of each second, so a click's
    /// lateness at an ear includes what waited in the ring. The default voice speaks only
    /// when asked and cannot show a backlog (a starter's voice was 100 ms late for the
    /// whole call on real app instances, never in this harness).
    pub fn real_mic(mut self) -> SynthVoice {
        self.mic = Some(MicRing {
            frames: VecDeque::new(),
            made: self.epoch.elapsed().as_millis() as u64 / 20,
        });
        self
    }

    /// Make every frame whose 20 ms have passed (a real microphone's are ready at the end
    /// of their 20 ms).
    fn fill(&mut self) {
        let due = self.epoch.elapsed().as_millis() as u64 / 20;
        let step = 2.0 * std::f32::consts::PI * tone_hz(self.me) / 48_000.0;
        let quiet = self.quiet.load(Ordering::Relaxed);
        let Some(mic) = self.mic.as_mut() else {
            return;
        };
        while mic.made < due {
            let amp = if mic.made % 50 == 0 { CLICK } else { CARRIER };
            let mut frame = [0i16; SAMPLES_PER_FRAME];
            for s in frame.iter_mut() {
                if !quiet {
                    *s = (self.phase.sin() * amp) as i16;
                }
                self.phase = (self.phase + step) % (2.0 * std::f32::consts::PI);
            }
            mic.frames.push_back(frame);
            if mic.frames.len() > MIC_RING {
                mic.frames.pop_front();
            }
            mic.made += 1;
        }
    }
}

/// Amplitude of the `coeff` frequency in one frame (Goertzel).
fn level(frame: &[i16; SAMPLES_PER_FRAME], coeff: f32) -> f32 {
    let (mut s1, mut s2) = (0.0f32, 0.0f32);
    for &x in frame.iter() {
        let s0 = x as f32 + coeff * s1 - s2;
        s2 = s1;
        s1 = s0;
    }
    let power = s1 * s1 + s2 * s2 - coeff * s1 * s2;
    2.0 * power.max(0.0).sqrt() / SAMPLES_PER_FRAME as f32
}

impl AudioIo for SynthVoice {
    fn read_frame(&mut self, buf: &mut [i16; SAMPLES_PER_FRAME]) -> bool {
        let elapsed = self.epoch.elapsed();
        self.rec
            .ticks
            .lock()
            .unwrap()
            .push(elapsed.as_micros() as u64);
        if self.mic.is_some() {
            self.fill();
            return match self.mic.as_mut().and_then(|m| m.frames.pop_front()) {
                Some(frame) => {
                    *buf = frame;
                    true
                }
                None => false,
            };
        }
        // One click per second of the epoch: in the first frame read after each second
        // begins, whatever phase the voice cadence happens to have (as `share_uplink.rs`).
        let second = elapsed.as_secs();
        let click = second != std::mem::replace(&mut self.clicked, second);
        if self.quiet.load(Ordering::Relaxed) {
            buf.fill(0);
            return true;
        }
        let amp = if click { CLICK } else { CARRIER };
        let step = 2.0 * std::f32::consts::PI * tone_hz(self.me) / 48_000.0;
        for s in buf.iter_mut() {
            *s = (self.phase.sin() * amp) as i16;
            self.phase = (self.phase + step) % (2.0 * std::f32::consts::PI);
        }
        true
    }

    fn drop_stale_capture(&mut self) {
        self.fill();
        if let Some(mic) = self.mic.as_mut() {
            while mic.frames.len() > MIC_CUSHION {
                mic.frames.pop_front();
            }
        }
    }

    fn write_frame(&mut self, frame: &[i16; SAMPLES_PER_FRAME]) {
        let ms = self.epoch.elapsed().as_millis() as u32;
        let mut heard = self.rec.heard.lock().unwrap();
        let mut clicks = self.rec.clicks.lock().unwrap();
        let mut levels = self.rec.level.lock().unwrap();
        for from in 0..MAX_MEMBERS {
            if from == self.me {
                continue;
            }
            let l = level(frame, self.coeff[from]);
            if l >= PRESENT {
                heard[from].push(ms);
                if l < LOUD {
                    levels[from] = l;
                }
            }
            let loud = l >= LOUD;
            if loud && !self.loud[from] {
                clicks[from].push((ms, ms % 1000));
            }
            self.loud[from] = loud;
        }
    }
}

/// `sorted[p]`, or `u32::MAX` for nothing.
pub fn percentile(sorted: &[u32], p: f64) -> u32 {
    if sorted.is_empty() {
        return u32::MAX;
    }
    sorted[((sorted.len() - 1) as f64 * p) as usize]
}

/// How late an end's voice tick ran between two moments, ms: median, 99th percentile,
/// worst, the share of ticks more than 5 ms late, and how often the cadence restarted.
/// `share_uplink.rs`'s `tick_lateness`, copied unchanged so the numbers
/// compare: the k-th tick of a stretch is due at `t0 + 20 ms × k`, `t0` from the least
/// late of them; a gap over 180 ms begins a new stretch and is counted.
pub fn tick_lateness(ticks: &[u64], from_ms: u32, to_ms: u32) -> Option<(f64, f64, f64, f64, u32)> {
    let inside: Vec<i64> = ticks
        .iter()
        .map(|at| *at as i64)
        .filter(|at| (from_ms as i64 * 1000..to_ms as i64 * 1000).contains(at))
        .collect();
    let mut late = Vec::new();
    let mut restarts = 0;
    let mut stretch: Vec<i64> = Vec::new();
    let settle = |stretch: &mut Vec<i64>, late: &mut Vec<f64>| {
        let t0 = stretch
            .iter()
            .enumerate()
            .map(|(k, at)| at - 20_000 * k as i64)
            .min();
        if let Some(t0) = t0 {
            late.extend(
                stretch
                    .iter()
                    .enumerate()
                    .map(|(k, at)| (at - 20_000 * k as i64 - t0) as f64 / 1000.0),
            );
        }
        stretch.clear();
    };
    for at in inside {
        if stretch.last().is_some_and(|last| at - last > 180_000) {
            restarts += 1;
            let gap = (at - stretch.last().copied().unwrap_or(at) - 20_000) as f64 / 1000.0;
            settle(&mut stretch, &mut late);
            late.push(gap);
        }
        stretch.push(at);
    }
    settle(&mut stretch, &mut late);
    if late.is_empty() {
        return None;
    }
    late.sort_by(|a, b| a.partial_cmp(b).expect("finite"));
    let at = |p: f64| late[((late.len() - 1) as f64 * p) as usize];
    let over = late.iter().filter(|l| **l > 5.0).count() as f64 / late.len() as f64;
    Some((at(0.5), at(0.99), at(1.0), over, restarts))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every member's tone is heard on its own filter and on no other, even all eight
    /// clicking at once in one mix.
    #[test]
    fn the_filters_tell_eight_voices_apart() {
        let epoch = Instant::now();
        let mut mix = [0i32; SAMPLES_PER_FRAME];
        for i in 0..MAX_MEMBERS {
            let mut v = SynthVoice::new(i, epoch, VoiceRec::new());
            v.clicked = u64::MAX; // the next read clicks
            let mut buf = [0i16; SAMPLES_PER_FRAME];
            v.read_frame(&mut buf);
            for (m, s) in mix.iter_mut().zip(buf.iter()) {
                *m += *s as i32;
            }
        }
        assert!(
            mix.iter().all(|m| m.abs() < i16::MAX as i32),
            "eight clicks clip"
        );
        let frame: [i16; SAMPLES_PER_FRAME] = std::array::from_fn(|k| mix[k] as i16);
        let rec = VoiceRec::new();
        let mut ear = SynthVoice::new(0, epoch, rec.clone());
        ear.write_frame(&frame);
        let clicks = rec.clicks.lock().unwrap();
        for (i, c) in clicks.iter().enumerate() {
            assert_eq!(c.len(), usize::from(i != 0), "member {i}: {c:?}");
        }
        // And quietly: present, not a click.
        let mut quiet = [0i16; SAMPLES_PER_FRAME];
        let mut v = SynthVoice::new(3, epoch, VoiceRec::new());
        v.read_frame(&mut quiet); // `clicked` is this second already: no click
        let rec = VoiceRec::new();
        let mut ear = SynthVoice::new(0, epoch, rec.clone());
        ear.write_frame(&quiet);
        assert_eq!(rec.heard.lock().unwrap()[3].len(), 1);
        assert!(rec.clicks.lock().unwrap()[3].is_empty());
        assert!(rec.heard.lock().unwrap()[2].is_empty());
    }
}
