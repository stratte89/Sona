//! What the screen encoder's quantiser says about the size of the picture.
//!
//! The width used to follow the link alone: each rung of the ladder came with the least
//! resolution worth carrying at its bitrate, and a share on an 800 kbit/s link was 1440
//! wide whatever was on it. That is wrong both ways, and measurably so. A screen that is
//! not moving is refined to the encoder's floor quantiser within a second at *any* size
//! — a game menu at 1920 wide reached 47 dB at 260 kbit/s, about 60 kB in all, where at
//! 960 wide it stays at 32 dB at any bitrate — so holding it small for want of bitrate
//! holds it blurry for nothing. And fast motion at 1920 wide drowns below about 6 Mb/s:
//! the quantiser pinned at 42–48 and the picture a dB *worse* than the same motion at
//! 1280. The quantiser tells the two apart, which no table of bitrate against width
//! can: it is what the encoder had to do to fit this picture into this rate.
//!
//! So the encoder's quantiser is read from every screen frame sent (`super::super::qp`),
//! smoothed, and kept here per width — a larger size is predicted at
//! [`QP_PER_DOUBLING`] more per doubling of the pixels — and `climb` sizes the picture
//! from it, within what the link can afford a keyframe of. If the bitstream cannot be
//! read (a backend that writes something the reader does not follow), the size follows
//! the link's rung as it always did.

use std::time::{Duration, Instant};

use super::*;

/// Frames after an encoder starts that say nothing yet: its keyframe, and the few after
/// it while the rate controller finds its level (measured: the quantiser of a still
/// picture is at the floor within about five).
const SETTLING: u32 = 4;
/// Frames read at a size before what they say about it is believed.
const READY: u32 = 4;
/// Frames in a row whose quantiser could not be read before the size goes back to
/// following the link: the reader does not follow what this encoder writes.
const UNREADABLE: u32 = 20;
/// Weight of each new frame in the smoothed quantiser.
const SMOOTH: f64 = 0.25;
/// How far under [`QP_DROWNING`] the quantiser may dip before the time counted toward
/// [`DROWNING_FOR`] is forgotten rather than counted back down.
const FORGIVE: f64 = 2.0;
/// The most one frame may count for toward [`DROWNING_FOR`]: the time until the next one,
/// but a frame held back, or a picture that stopped moving, is not time spent drowning.
const CREDIT: Duration = Duration::from_millis(250);

pub(super) struct Quant {
    /// A quantiser has been read in this share; frames in a row since that could not be.
    read: bool,
    misses: u32,
    /// The width all of the below is about — the size frames are actually encoded at,
    /// which a source smaller than the width allowed, or the machine, may keep under it.
    width: u32,
    /// Frames still to pass before they count; the smoothed quantiser and how many frames
    /// went into it.
    settling: u32,
    smooth: Option<f64>,
    samples: u32,
    /// Time in frames sent with the smoothed quantiser at or over [`QP_DROWNING`], and
    /// when the last of them was sent.
    drowning: Duration,
    last: Option<Instant>,
}

impl Quant {
    pub(super) fn new() -> Quant {
        Quant {
            read: false,
            misses: 0,
            width: 0,
            settling: SETTLING,
            smooth: None,
            samples: 0,
            drowning: Duration::ZERO,
            last: None,
        }
    }

    pub(super) fn coded(&mut self, frame: Coded, now: Instant) {
        if frame.qp.is_some() {
            (self.read, self.misses) = (true, 0);
        } else {
            self.misses = self.misses.saturating_add(1);
        }
        if frame.width != self.width {
            // Another size: what was known is about the last one.
            self.width = frame.width;
            self.smooth = None;
            self.samples = 0;
            self.drowning = Duration::ZERO;
            self.settling = SETTLING;
            self.last = None;
        } else if frame.opening {
            // The same size through a new encoder: what was known still holds, but its
            // first frames are its own.
            self.settling = SETTLING;
            self.last = None;
        }
        if self.settling > 0 {
            self.settling -= 1;
            return;
        }
        let Some(qp) = frame.qp.filter(|_| !frame.key) else {
            return;
        };
        let qp = qp as f64;
        let smooth = self.smooth.map_or(qp, |s| s + SMOOTH * (qp - s));
        self.smooth = Some(smooth);
        self.samples = self.samples.saturating_add(1);
        let step = self
            .last
            .map_or(Duration::ZERO, |at| now.saturating_duration_since(at))
            .min(CREDIT);
        self.last = Some(now);
        // Counted up while the quantiser is at or over the line, back down while it is a
        // little under, and forgotten once it is well under. A frame's quantiser moves by
        // three or four either way even smoothed, so a picture drowning with a mean of 45
        // is under 42 a quarter of the time: forgetting it at every such frame would
        // never find it drowning (measured on game footage, 1920 wide at 2.2 Mb/s).
        if smooth >= QP_DROWNING {
            if !frame.refine && self.samples >= READY {
                self.drowning += step;
            }
        } else if smooth >= QP_DROWNING - FORGIVE {
            self.drowning = self.drowning.saturating_sub(step);
        } else {
            self.drowning = Duration::ZERO;
        }
    }

    /// Is the size being chosen by the quantiser? Only once one has been read, and only
    /// while it still can be.
    pub(super) fn steers(&self) -> bool {
        self.read && self.misses < UNREADABLE
    }

    /// Has enough been sent to say either way?
    pub(super) fn decided(&self) -> bool {
        self.read || self.misses >= UNREADABLE
    }

    /// The width frames are being encoded at, once one has been sent.
    pub(super) fn width(&self) -> Option<u32> {
        (self.width > 0).then_some(self.width)
    }

    /// The smoothed quantiser at [`Quant::width`], once enough frames say so.
    pub(super) fn ready(&self) -> Option<f64> {
        self.smooth.filter(|_| self.samples >= READY)
    }

    pub(super) fn smoothed(&self) -> Option<f64> {
        self.smooth
    }

    /// What the quantiser would be at `width`, from what it is at [`Quant::width`].
    pub(super) fn predict(&self, width: u32) -> Option<f64> {
        let qp = self.ready()?;
        let doublings = 2.0 * (width as f64 / self.width.max(1) as f64).log2();
        Some(qp + QP_PER_DOUBLING * doublings)
    }

    /// Has the picture been drowning for long enough to be made smaller?
    pub(super) fn drowning(&self) -> bool {
        self.drowning >= DROWNING_FOR
    }

    /// The size was changed: whatever was being counted toward the next change starts
    /// again. (What is known about the size frames are still arriving at stays until
    /// frames of the new size arrive.)
    pub(super) fn resized(&mut self) {
        self.drowning = Duration::ZERO;
    }
}
