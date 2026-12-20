//! The Fan's own estimate of a fair share of the uplink: what it has been shown to carry,
//! divided among as many copies of the full stream as go now ([`Rules::fair_cap`]).
//!
//! The drag rule moves a viewer that holds the others [`Rules::drag_rungs`] under what they
//! would get without it. "What they would get" was the best opinion among the others'
//! `Path`s — and a `Path` that learned its rate while fewer copies were on the uplink goes
//! on claiming that rate: nothing it is sent since (the share at the newcomer's rung)
//! shows it otherwise. Beside it a healthy newcomer at the fair rung looks two rungs slow,
//! and is moved for it (under the model-only rules, `Rules::stage0`: one join in 36, a
//! minute on thumbnails).
//!
//! What a `Path`'s rate does say: when it last rose, the uplink carried that much on this
//! pair *and* every other copy then on it — at least as much again for each. So the uplink
//! is shown to carry `copies then × (rate + that pair's voice and sound)`, and its fair
//! share for the copies now is that over their number, less each pair's voice and sound.
//! The best such figure among the viewers is the estimate; nobody is "held down" below it.
//!
//! It cannot hide a slow viewer: the others' rates rose with it on the uplink (they climb
//! by joint trials and keyframes while it watches), so they speak for as many copies.
//!
//! The same estimate caps the share's rung (`Fan::decide`). That is what the one join in
//! 36 actually needed: the joiner was never counted at all — the counted viewer, whose
//! rate was learned alone, kept the share at a rung for one copy, the joiner's cold
//! `Path` could not take it on the full uplink, its copy was thrown away three times and
//! it was moved. Capped, the share drops to the fair rung for two at the join, the joiner
//! opens into room, and the cap lifts as soon as some viewer's rate rises with both copies
//! on the uplink (it never binds while every rate was learned with as many copies as now:
//! then the estimate *is* each viewer's own opinion).

use super::*;

/// What each full-stream pair carries beside its video, bits per second: its voice and the
/// share's sound (`uplink`'s `VOICE_RATE`, each).
const PAIR_FIXED: f64 = 224_000.0;

impl Fan {
    /// Copies of the full stream on the uplink now.
    pub(super) fn copies(&self) -> usize {
        self.viewers
            .iter()
            .filter(|v| v.layer == Layer::Full && !v.reopen)
            .count()
    }

    /// Note each full-stream viewer whose `Path`'s rate has risen, and with how many copies
    /// on the uplink. (Every tick, after the `Path`s'.)
    pub(super) fn note_rises(&mut self) {
        let copies = self.copies();
        let beside = self.carried();
        for v in &mut self.viewers {
            let verified = v.path.verified();
            if v.layer == Layer::Full && (verified > v.last_verified || v.rose_with == 0) {
                v.rose_with = copies;
                v.rose_beside = beside;
            }
            v.last_verified = verified;
        }
    }

    /// What each copy of the full stream carries now, bits per second: the rung, or while a
    /// joint trial is on, the rung above it that every counted copy is padded to.
    fn carried(&self) -> f64 {
        let counted = self.counted_ids();
        let trial = self.rules.trials == Trials::Joint
            && self.rung > 0
            && self.viewers.iter().any(|o| {
                counted.contains(&o.id)
                    && o.path.padding(SCREEN) > 0
                    && o.path.rung_index(SCREEN) < self.rung
            });
        let rung = if trial { self.rung - 1 } else { self.rung };
        SCREEN_LADDER[rung].bitrate as f64
    }

    /// [`Fan::fair_rung`] where the drag rule is to be held to it ([`Rules::fair_cap`]).
    pub(super) fn fair_index(&self) -> Option<usize> {
        self.fair_rung().filter(|_| self.rules.fair_cap)
    }

    /// The best rung (least index) a fair share of what the uplink has been shown to carry
    /// buys each copy now; `None` with nothing to go by.
    pub fn fair_rung(&self) -> Option<usize> {
        let copies = self.copies();
        if copies == 0 {
            return None;
        }
        let shown = self
            .viewers
            .iter()
            .filter(|v| v.layer == Layer::Full && v.rose_with > 0)
            // Its own rate, beside what the other copies carried then, and every pair's
            // voice and sound: what the uplink was shown to carry when its rate rose.
            .map(|v| {
                v.path.verified()
                    + (v.rose_with - 1) as f64 * v.rose_beside
                    + v.rose_with as f64 * PAIR_FIXED
            })
            .fold(0.0, f64::max);
        if shown <= 0.0 {
            return None;
        }
        let each = (shown / copies as f64 - PAIR_FIXED) * USE;
        Some(
            SCREEN_LADDER
                .iter()
                .position(|r| r.bitrate as f64 <= each)
                .unwrap_or(SCREEN_LADDER.len() - 1),
        )
    }
}
