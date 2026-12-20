//! What each track is at, as the caller reads it: its rung, the band it is shown as, the
//! rate to ask of its source, the screen's size and why.

use super::*;

/// Why the screen is the width it is, as far as [`Path`] decides it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Why {
    /// As wide as it goes.
    Full,
    /// The link: the rung's width (no quantiser to go by), or a larger picture's keyframe
    /// is more than the link can afford.
    Link,
    /// The encoder's quantiser: a larger picture would drown, or this one did.
    Encoder,
    /// The size has just changed, or the share just began: the quantiser at this size
    /// is not known yet.
    Measuring,
    /// A larger picture has been earned and waits on the time between changes of size.
    Waiting,
}

impl Why {
    pub fn as_str(self) -> &'static str {
        match self {
            Why::Full => "full size",
            Why::Link => "the link",
            Why::Encoder => "encoder QP",
            Why::Measuring => "measuring",
            Why::Waiting => "about to grow",
        }
    }
}

impl Path {
    /// The quality step for a track right now. Always the same one for a call nobody is
    /// reporting on — the camera's best, the screen's [`SCREEN_UNSTEERED`]: a rung is a
    /// judgement about the link, and without reports there is no judgement to make.
    pub fn rung(&self, slot: usize) -> Rung {
        let track = &self.tracks[slot];
        track.ladder[self.rung_index(slot)]
    }

    /// The rung to run an encoder at that cannot follow every one — one that restarts
    /// to change its rate, which is too much to pay at each step of a ladder climbed by
    /// trying. The ladder from the unsteered rung down in threes, and the middle of
    /// whichever three the current rung is among: never more than half again above the
    /// rung (the pacer takes up that difference: what the link will not take is not
    /// encoded), and never so far below it that a rung on trial looks unused. The rungs
    /// above the unsteered one (the screen's two at thirty frames a second) are a band of
    /// their own, run at the lower of them — three-quarters of the top one, which a trial
    /// of the top still finds in use.
    pub fn band(&self, slot: usize) -> Rung {
        let track = &self.tracks[slot];
        let index = self.rung_index(slot);
        if !self.steered {
            return track.ladder[index];
        }
        let top = track.blind;
        let band = if index < top {
            top - 1
        } else {
            top + (index - top) / 3 * 3 + 1
        };
        track.ladder[band.min(track.ladder.len() - 1)]
    }

    /// Where on its ladder a track is. A track nobody steers is where
    /// [`SCREEN_UNSTEERED`] is (the camera's best): by value, not by position.
    pub fn rung_index(&self, slot: usize) -> usize {
        if self.steered {
            self.tracks[slot].rung
        } else {
            self.tracks[slot].blind
        }
    }

    /// The frame rate to ask of a track's source: the rung's — and at the unsteered rung
    /// and above, the rate of the rungs above it, so that a source able to feed them can
    /// show it (see `source`); but only while the screen's encoder can take that rate
    /// ([`Path::encoder_keeps_up`]). A machine whose encoder cannot is not asked to grab
    /// and convert frames it would throw away, and asks again the moment it can — the
    /// source then shows what it can do as before, from frames handed over at that rate
    /// (what it showed meanwhile, at the rung's own, is not held against it: `source`).
    /// The engine paces what it encodes by the rung, not by this.
    pub fn cadence(&self, slot: usize) -> f32 {
        let track = &self.tracks[slot];
        let index = self.rung_index(slot);
        let encoder = slot != SCREEN || self.source.encoder;
        if self.steered && index <= track.blind && encoder {
            track.ladder[..=track.blind]
                .iter()
                .map(|r| r.fps)
                .fold(track.ladder[index].fps, f32::max)
        } else {
            track.ladder[index].fps
        }
    }

    /// The capture width the link allows the screen; 0 = whatever the source has.
    pub fn width(&self) -> u32 {
        if self.steered {
            self.width
        } else {
            SCREEN_UNSTEERED.width
        }
    }

    /// Why [`Path::width`] is what it is.
    pub fn width_why(&self) -> Why {
        if self.steered {
            self.why
        } else {
            Why::Full
        }
    }

    /// How this share's size is being chosen: by the encoder's quantiser (`Some(true)`),
    /// by the link's rung because the quantiser cannot be read (`Some(false)`), or not
    /// known yet — no screen frame sent (`None`).
    pub fn sized_by_qp(&self) -> Option<bool> {
        self.quant.decided().then(|| self.quant.steers())
    }

    /// The screen encoder's quantiser, smoothed over the frames sent at the current size.
    pub fn qp(&self) -> Option<f64> {
        self.quant.smoothed()
    }
}
