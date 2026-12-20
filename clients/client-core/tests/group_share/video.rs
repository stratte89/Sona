//! A screen that says what time it is, and a log of what each viewer was shown — for the
//! group media engine. Nothing in `run_group_call` uses either: the
//! voice-only engine never asks for a frame and never shows one, and this costs nothing
//! until something does (the screen starts painting at the first frame asked for).
//!
//! The stamp is `share_uplink.rs`'s exactly (24 squares along the top edge, ms since the
//! run's epoch, most significant first), so frame ages compare with the 1:1 gates. The
//! picture is its `Content::Busy` (drifting waves, grain over the middle third); a test
//! needing its other contents should move `StampedScreen` out of `share_uplink.rs` into a
//! shared module rather than copy more of it.

// Harness surface for the group media engine's tests: not every test uses every part of it.
#![allow(dead_code)]

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use client_core::media::{video, CaptureAsk, Track, VideoSource};

/// The capture time is painted as this many bits, one square each, along the top edge.
const STAMP_BITS: usize = 24;

/// Paint one busy frame `n` of a `w`×`h` screen stamped `ms`, at the asked longer side
/// (`share_uplink.rs`'s `StampedScreen::paint`, `Content::Busy`, the same arithmetic).
pub fn paint(w: usize, h: usize, n: u32, ms: u32, rng: &mut u32, asked: usize) -> video::Frame {
    static SINE: std::sync::OnceLock<Vec<i32>> = std::sync::OnceLock::new();
    let sine = SINE.get_or_init(|| {
        (0..1024)
            .map(|i| ((i as f32 / 1024.0 * std::f32::consts::TAU).sin() * 256.0) as i32)
            .collect()
    });
    let sin = |phase: usize| sine[phase & 1023];
    let t = n as usize;
    let mut luma = vec![128u8; w * h];
    for y in 0..h {
        let row = sin(y * 9 + t * 23);
        for x in 0..w {
            // Two drifting waves and a diagonal one.
            let v = 128 + ((sin(x * 7 + t * 31) * row) >> 10) + (sin((x + y) * 13 + t * 47) >> 3);
            luma[y * w + x] = v.clamp(16, 235) as u8;
        }
    }
    for y in (h / 3..2 * h / 3).step_by(2) {
        for x in (0..w - 1).step_by(2) {
            *rng = rng.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let grain = ((*rng >> 27) as i32) - 16;
            for (dy, dx) in [(0, 0), (0, 1), (1, 0), (1, 1)] {
                let p = &mut luma[(y + dy) * w + x + dx];
                *p = (*p as i32 + grain).clamp(16, 235) as u8;
            }
        }
    }
    let px = w / STAMP_BITS;
    for bit in 0..STAMP_BITS {
        let v = if (ms >> (STAMP_BITS - 1 - bit)) & 1 == 1 {
            235
        } else {
            16
        };
        for y in 0..px {
            luma[y * w + bit * px..y * w + bit * px + px].fill(v);
        }
    }
    // Decimate to the size asked for, by averaging, as a capture source does.
    let (tw, th) = if h > w {
        ((w * asked / h) & !1, asked)
    } else {
        (asked, (h * asked / w) & !1)
    };
    let mut i420 = vec![128u8; tw * th * 3 / 2];
    for y in 0..th {
        let (y0, y1) = (y * h / th, ((y + 1) * h / th).max(y * h / th + 1));
        for x in 0..tw {
            let (x0, x1) = (x * w / tw, ((x + 1) * w / tw).max(x * w / tw + 1));
            let mut sum = 0u32;
            for sy in y0..y1 {
                for sx in x0..x1 {
                    sum += luma[sy * w + sx] as u32;
                }
            }
            i420[y * tw + x] = (sum / ((y1 - y0) * (x1 - x0)) as u32) as u8;
        }
    }
    video::Frame {
        width: tw,
        height: th,
        i420,
    }
}

/// Read the stamp back out of a decoded frame, whatever size it arrived at.
pub fn read_stamp(frame: &video::Frame) -> u32 {
    let px = frame.width as f64 / STAMP_BITS as f64;
    let mut ms = 0u32;
    for bit in 0..STAMP_BITS {
        let (cx, cy) = (((bit as f64 + 0.5) * px) as usize, (0.5 * px) as usize);
        let (mut sum, mut n) = (0u32, 0u32);
        for y in cy.saturating_sub(3)..(cy + 3).min(frame.height) {
            for x in cx.saturating_sub(3)..(cx + 3).min(frame.width) {
                sum += frame.i420[y * frame.width + x] as u32;
                n += 1;
            }
        }
        ms = (ms << 1) | u32::from(sum / n.max(1) > 128);
    }
    ms
}

/// How long the painter runs on after the engine last asked for a frame: the shell's
/// capture thread's `CAPTURE_LINGER` (`media_shell`).
const LINGER: Duration = Duration::from_millis(1500);

/// A member's screen: painted on a thread of its own at the rate the engine asks for
/// (`CaptureAsk` in `toggles.screen_width`; 20 a second until it says), into a mailbox
/// the engine takes the newest frame from — as `share_uplink.rs`'s `Captured` and the
/// real captures do. Starts at the first [`VideoSource::frame`] call; like the shell's
/// capture, stops [`LINGER`] after the last one (its last frame left in the mailbox), starts
/// again at the next, and drops what the mailbox holds when a share begins
/// ([`VideoSource::begin`]).
pub struct ScreenFeed {
    epoch: Instant,
    size: (usize, usize),
    ask: Arc<AtomicU32>,
    mailbox: Arc<Mutex<Option<video::Frame>>>,
    stop: Arc<AtomicBool>,
    /// When the engine last asked for a frame, ms since `epoch`; whether the painter runs.
    polled: Arc<AtomicU64>,
    running: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl ScreenFeed {
    pub fn new(epoch: Instant, size: (usize, usize), ask: Arc<AtomicU32>) -> ScreenFeed {
        ScreenFeed {
            epoch,
            size,
            ask,
            mailbox: Arc::default(),
            stop: Arc::default(),
            polled: Arc::default(),
            running: Arc::default(),
            thread: None,
        }
    }

    fn start(&mut self) {
        if let Some(t) = self.thread.take() {
            let _ = t.join(); // (stopped already: it lingered out)
        }
        let (epoch, (w, h), ask) = (self.epoch, self.size, self.ask.clone());
        let (mailbox, stop) = (self.mailbox.clone(), self.stop.clone());
        let (polled, running) = (self.polled.clone(), self.running.clone());
        self.thread = Some(std::thread::spawn(move || {
            let (mut n, mut rng) = (0u32, 0x9e37_79b9u32);
            let wanted = || {
                let now = epoch.elapsed().as_millis() as u64;
                now.saturating_sub(polled.load(Ordering::Relaxed)) < LINGER.as_millis() as u64
            };
            while !stop.load(Ordering::Relaxed) && wanted() {
                let began = Instant::now();
                let a = CaptureAsk::unpack(ask.load(Ordering::Relaxed));
                let every = match a.fps {
                    0 => Duration::from_millis(50),
                    fps => Duration::from_secs_f64(1.0 / f64::from(fps)),
                };
                let long = w.max(h);
                let asked = match a.width as usize {
                    0 => long,
                    asked => asked.min(long) & !1,
                };
                n += 1;
                let ms = epoch.elapsed().as_millis() as u32;
                *mailbox.lock().unwrap() = Some(paint(w, h, n, ms, &mut rng, asked));
                std::thread::sleep(every.saturating_sub(began.elapsed()));
            }
            running.store(false, Ordering::Relaxed);
        }));
    }
}

impl VideoSource for ScreenFeed {
    fn frame(&mut self) -> Option<video::Frame> {
        self.polled
            .store(self.epoch.elapsed().as_millis() as u64, Ordering::Relaxed);
        if !self.running.swap(true, Ordering::Relaxed) {
            self.start();
        }
        self.mailbox.lock().unwrap().take()
    }

    fn begin(&mut self) {
        self.mailbox.lock().unwrap().take();
    }
}

impl Drop for ScreenFeed {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// One frame a viewer was shown.
#[derive(Clone, Copy, Debug)]
pub struct Shown {
    /// When, ms since the epoch.
    pub at: u32,
    /// How old (its stamp), ms; `None` for a misread stamp.
    pub age: Option<u32>,
    pub width: u32,
    pub height: u32,
}

/// Per `(sender device key, track)`: every frame shown, in order.
pub type Timelines = HashMap<(String, Track), Vec<Shown>>;

/// What one viewer was shown, per sender device key and track: the per-viewer received
/// frame timeline. Built to be a `GroupMediaSink`: `engine.rs` has
/// `impl GroupMediaSink for FrameLog`, forwarding to the three methods below.
#[derive(Clone)]
pub struct FrameLog {
    epoch: Instant,
    pub shown: Arc<Mutex<Timelines>>,
    /// `(ms, sender, track)` for every `video_off`.
    pub offs: Arc<Mutex<Vec<(u32, String, Track)>>>,
    /// Share-audio frames received, per sender.
    pub share_audio: Arc<Mutex<HashMap<String, usize>>>,
}

impl FrameLog {
    pub fn new(epoch: Instant) -> FrameLog {
        FrameLog {
            epoch,
            shown: Arc::default(),
            offs: Arc::default(),
            share_audio: Arc::default(),
        }
    }

    pub fn video(&mut self, peer_key: &str, track: Track, frame: video::Frame) {
        let at = self.epoch.elapsed().as_millis() as u32;
        let stamp = read_stamp(&frame);
        let shown = Shown {
            at,
            // A stamp from the future is a misread square, not a fast network.
            age: (stamp <= at).then(|| at - stamp),
            width: frame.width as u32,
            height: frame.height as u32,
        };
        let mut log = self.shown.lock().unwrap();
        log.entry((peer_key.to_string(), track))
            .or_default()
            .push(shown);
    }

    pub fn video_off(&mut self, peer_key: &str, track: Track) {
        let at = self.epoch.elapsed().as_millis() as u32;
        let mut offs = self.offs.lock().unwrap();
        offs.push((at, peer_key.to_string(), track));
    }

    pub fn screen_audio(&mut self, peer_key: &str) {
        let mut sa = self.share_audio.lock().unwrap();
        *sa.entry(peer_key.to_string()).or_default() += 1;
    }

    /// Frames of `sender`'s `track` shown between two moments.
    pub fn between(&self, sender: &str, track: Track, from_ms: u32, to_ms: u32) -> Vec<Shown> {
        let log = self.shown.lock().unwrap();
        log.get(&(sender.to_string(), track))
            .map(|v| {
                v.iter()
                    .filter(|s| (from_ms..to_ms).contains(&s.at))
                    .copied()
                    .collect()
            })
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The stamp survives decimation to any size the engine may ask for, and the log
    /// keeps frames per sender.
    #[test]
    fn a_stamp_reads_back_at_every_size_and_lands_in_its_senders_timeline() {
        let epoch = Instant::now();
        let mut rng = 1;
        let mut log = FrameLog::new(epoch);
        for asked in [1280, 960, 480] {
            let f = paint(1280, 720, 3, 1_234_567, &mut rng, asked);
            assert_eq!(f.width, asked);
            assert_eq!(read_stamp(&f), 1_234_567, "at {asked} wide");
            log.video("m1", Track::Screen, f);
        }
        let ms = epoch.elapsed().as_millis() as u32 + 1;
        assert_eq!(log.between("m1", Track::Screen, 0, ms).len(), 3);
        assert!(log.between("m2", Track::Screen, 0, ms).is_empty());
    }
}
