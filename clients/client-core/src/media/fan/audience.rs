//! Who watches, and how: viewers arriving and leaving, what each asks for (`want`), what
//! each is told it gets (`serving`), and the share's audience for the sharer's screen.
//!
//! **A viewer that asks for the full stream after watching the thumbnail** opens on it as a
//! joiner does — not counted until it has caught up — from a `Path` as cold as a joiner's
//! ([`Rules::switch_cold`], `fan::cold_known`): the one it has is the thumbnails' pupil,
//! timed a frame a second with nothing else of the share on the uplink, and claims several
//! times the link — and has taken the other copies' queue for its own
//! path's lateness (`quiet`). Seeded down to what the share needs instead (`RULES=…+warm`,
//! `uplink/tests/fan3.rs`, the switch cases × 3 seeds): the first full frame comes sooner
//! (p50 0.81 s against 1.25 s, worst 1.09 against 1.80), but a viewer on a 300 kbit/s
//! downlink pays up to 1.35 s of voice p90 as it opens, against 1.00 s cold — what a 1:1
//! opening on that link costs. Cold bounds the worst; it ships.
//!
//! **A viewer whose leg drops and comes back** (a pair recovered)
//! is the same viewer: [`Fan::leave`] keeps it [`REJOIN_MEMORY`], and [`Fan::join`] within
//! that restores what the Fan had decided about it — moved to thumbnails and when it is
//! retried, how often it was moved, how often its opening was given another go, what its
//! link last carried, and that the share was refused to as many viewers. A flapping leg
//! does not wipe a slow viewer's record, nor lift a refusal the uplink earned. Its *link*
//! starts again from the new leg's `Path`, cold, as a 1:1 call resumed after a drop does: a
//! leg drops when a network does, and the new one may be on another. Measured (`rejoin`
//! cases × 3 seeds): told at once what the old leg carried ([`Rules::rejoin_seeded`]), the
//! first full frame is back in 0.19 s rather than 0.57 s (worst 0.48 / 0.80) on the same
//! network — and on a 300 kbit/s one, the viewer's voice p90 in its first 10 s is up to
//! **6.4 s** (median 1.3 s) against 0.46 s cold.

use std::time::Instant;

use super::*;

/// Who receives the share now, by viewer id (`GroupMediaEvent::Viewers`): on the full
/// stream; on the thumbnail; and of those on the thumbnail, the ones that asked for the
/// full stream and are held on the thumbnail by the sharer's uplink or their own link.
/// (`limited` ⊂ `thumb`: they do see the share.)
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Audience {
    pub full: Vec<u32>,
    pub thumb: Vec<u32>,
    pub limited: Vec<u32>,
}

impl Fan {
    /// The share begins: `viewers` are every capable member's pair `Path` (each already
    /// told the far end reports, [`Path::peer_reports`], and that the screen is on,
    /// [`Path::track`]) with what each has asked for so far ([`Layer::Thumb`] for one that
    /// has said nothing). Those asking for the full stream open on it together, between
    /// them asking of the uplink what one 1:1 share's opening does
    /// ([`Rules::split_opening`]).
    pub fn open(&mut self, viewers: Vec<(u32, Path, Layer)>, now: Instant) {
        let mut wanting = Vec::new();
        for (id, path, wanted) in viewers {
            self.viewers.retain(|v| v.id != id);
            let mut v = Viewer::new(id, path, &self.rules);
            v.wanted = wanted;
            v.layer = Self::below_full(wanted);
            self.viewers.push(v);
            if wanted == Layer::Full {
                wanting.push(id);
            }
        }
        for id in wanting {
            self.start_full(id, now);
        }
    }

    /// A viewer arrives while the share runs — a member joining the call, or a leg coming
    /// back (then what the Fan knew of it is restored: see the module docs). `path` is the
    /// new leg's, told as for [`Fan::open`]; `wanted` what it has asked for so far.
    pub fn join(&mut self, id: u32, path: Path, wanted: Layer, now: Instant) {
        self.viewers.retain(|v| v.id != id);
        let back = self
            .gone
            .iter()
            .position(|(v, _)| v.id == id)
            .map(|k| self.gone.remove(k).0);
        let mut v = Viewer::new(id, path, &self.rules);
        // What its link carried of the full stream when its leg dropped, if it was on it.
        let carried = back
            .as_ref()
            .filter(|old| old.layer == Layer::Full)
            .map(|old| old.path.verified());
        if let Some(old) = back {
            v.retry_at = old.retry_at;
            v.backoff = old.backoff;
            v.demoted = old.demoted;
            v.abandoned = old.abandoned;
            v.reopened = old.reopened;
            v.before = old.before.or(Some(old.path.verified()));
            // Still moved off the full stream: it stays there until it is retried.
            if old.layer == Layer::Thumb && old.retry_at.is_some() {
                v.layer = Layer::Thumb;
                v.own_link = old.own_link;
            }
        }
        v.wanted = wanted;
        if v.layer != Layer::Thumb {
            v.layer = Self::below_full(wanted);
        }
        self.viewers.push(v);
        if wanted == Layer::Full {
            self.want(id, Layer::Full, now);
            // (Tried: the new leg's `Path` told at once what the old one had carried.)
            if let (true, Some(carried)) = (self.rules.rejoin_seeded, carried) {
                let needs = SCREEN_LADDER[self.rung].bitrate as f64 / USE * 1.02;
                if let Some(v) = self.viewers.iter_mut().find(|v| v.id == id) {
                    if v.layer == Layer::Full {
                        v.path.seed_known(carried.min(needs), now);
                    }
                }
            }
        }
    }

    /// A viewer's leg ended. It is remembered [`REJOIN_MEMORY`] in case the pair comes back
    /// (see the module docs); its `Path` goes with the leg.
    pub fn leave(&mut self, id: u32, now: Instant) {
        if let Some(k) = self.viewers.iter().position(|v| v.id == id) {
            let v = self.viewers.remove(k);
            self.gone.retain(|(g, _)| g.id != id);
            self.gone.push((v, now));
        }
    }

    /// A viewer is gone for good (its member left the call): nothing is kept.
    pub fn forget(&mut self, id: u32) {
        self.viewers.retain(|v| v.id != id);
        self.gone.retain(|(v, _)| v.id != id);
    }

    /// The share stopped: each pair's `Path`, for the next share (what a link was learned
    /// to carry outlives a share, as in a 1:1 call) — the screen still on in it: the caller
    /// switches it off ([`Path::track`]). Everything else of this one ends.
    pub fn close(self) -> Vec<(u32, Path)> {
        self.viewers.into_iter().map(|v| (v.id, v.path)).collect()
    }

    /// A viewer's `want` was applied (`group::want::Asked`): what it now asks for.
    ///
    /// The full stream: it opens on it (see the module docs) — unless it was moved off it
    /// and is not due to be tried again yet, or the share is refused to as many viewers
    /// ([`Fan::starved`]): then it stays on the thumbnail, `reduced`, and is put on the full
    /// stream when that ends. The thumbnail or nothing: off the full stream at once (not a
    /// move: nothing is held against it).
    pub fn want(&mut self, id: u32, wanted: Layer, now: Instant) {
        let refused = self.refusing();
        let Some(v) = self.viewers.iter_mut().find(|v| v.id == id) else {
            return;
        };
        let was = v.wanted;
        v.wanted = wanted;
        match wanted {
            Layer::Full if v.layer == Layer::Full => {}
            Layer::Full => {
                let waiting = v.retry_at.is_some_and(|at| now < at);
                if waiting || refused {
                    v.layer = Layer::Thumb;
                    if refused && v.retry_at.is_none() {
                        // (Put on the full stream as soon as the refusal is lifted.)
                        v.retry_at = Some(now);
                    }
                } else {
                    self.start_full(id, now);
                }
            }
            _ => {
                if v.layer == Layer::Full {
                    v.before = Some(v.path.verified());
                }
                // (A viewer moved off the full stream that stops asking for it keeps its
                // place in the retry schedule; one merely waiting on a refusal does not.)
                if was == Layer::Full && v.retry_at.is_none_or(|at| now >= at) {
                    v.retry_at = None;
                }
                v.layer = wanted;
                v.opening = None;
                v.reopen = false;
                v.keyless = true;
                v.dragging_since = None;
                v.floor_since = None;
            }
        }
    }

    /// What a viewer is sent, and whether that is the thumbnail although it asked for the
    /// full stream — what its `serving` says. `None` for a viewer the Fan does not have.
    pub fn serving(&self, id: u32) -> Option<(Layer, bool)> {
        self.viewer(id).map(|v| (v.layer, v.reduced()))
    }

    /// Who receives the share now: see [`Audience`].
    pub fn audience(&self) -> Audience {
        let mut a = Audience::default();
        for v in &self.viewers {
            match v.layer {
                Layer::Full => a.full.push(v.id),
                Layer::Thumb => {
                    a.thumb.push(v.id);
                    if v.reduced() {
                        a.limited.push(v.id);
                    }
                }
                Layer::None => {}
            }
        }
        a
    }

    /// Viewers sent the full stream (the encoder runs only while there is one), and sent
    /// thumbnails (the thumbnail encoder likewise).
    pub fn full_viewers(&self) -> usize {
        self.viewers
            .iter()
            .filter(|v| v.layer == Layer::Full)
            .count()
    }

    pub fn thumb_viewers(&self) -> usize {
        self.viewers
            .iter()
            .filter(|v| v.layer == Layer::Thumb)
            .count()
    }

    /// The layer a viewer gets that is not opening on the full stream: what it asked for,
    /// the thumbnail if that was the full stream.
    pub(super) fn below_full(wanted: Layer) -> Layer {
        match wanted {
            Layer::None => Layer::None,
            _ => Layer::Thumb,
        }
    }

    /// Is the share refused to as many viewers as watch now (and the refusal not yet run
    /// out)? Viewers whose leg dropped a moment ago are still counted: a flap is not a leave.
    pub(super) fn refusing(&self) -> bool {
        self.refused
            .is_some_and(|(many, _)| self.viewers.len() + self.gone.len() >= many)
    }

    /// Put a viewer on the full stream, opening: not counted until it has caught up, sent
    /// nothing of it until a keyframe (owed now).
    ///
    /// Its `Path`: if nobody is settled on the full stream yet, it is part of the share's
    /// opening, seeded to a share of one 1:1 opening (by the number of viewers, which is
    /// how many may yet ask). Otherwise a joiner's — cold: what the caller handed in, or for
    /// a viewer the thumbnails have taught, cold again ([`Rules::switch_cold`]) or seeded down
    /// to what the share needs.
    pub(super) fn start_full(&mut self, id: u32, now: Instant) {
        let rules = self.rules;
        let rung = self.rung;
        let n = self.viewers.len().max(1) as f64;
        let settled = self
            .viewers
            .iter()
            .any(|v| v.layer == Layer::Full && v.opening.is_none());
        let counted = self.counted_ids();
        let least = self
            .viewers
            .iter()
            .filter(|v| counted.contains(&v.id) && v.id != id)
            .map(|v| v.path.verified())
            .fold(f64::MAX, f64::min);
        let Some(v) = self.viewers.iter_mut().find(|v| v.id == id) else {
            return;
        };
        if v.taught {
            if rules.switch_cold {
                v.path = cold_known(&v.path, now);
            } else {
                let needs = SCREEN_LADDER[rung].bitrate as f64 / USE * 1.02;
                if v.path.verified() > needs {
                    v.path.seed(needs, now);
                }
            }
            v.taught = false;
        }
        if !settled && rules.split_opening && n > 1.0 {
            let start = v.path.verified();
            v.path.seed(start / n, now);
        } else if settled && rules.opening == Opening::Seeded && least < f64::MAX {
            // What each counted viewer's link has been shown to carry, the least of them
            // — and at least what the share is being sent at.
            let needs = SCREEN_LADDER[rung].bitrate as f64 / USE * 1.02;
            v.path.seed_known(least.max(needs), now);
        }
        v.layer = Layer::Full;
        v.own_link = false;
        v.begin_opening(now);
        v.retry_at = None;
        v.reopen = false;
        v.rose_with = 0;
        v.last_verified = v.path.verified();
        self.key_owed = true;
    }
}
