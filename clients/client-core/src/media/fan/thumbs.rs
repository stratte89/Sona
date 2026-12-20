//! The thumbnail layer's schedule: about a frame a second to each viewer of it, spread
//! over the second, thinned out while the sharer's uplink is seen to queue, and nothing to
//! a viewer that asked for nothing. (The T frames themselves: `media::group::thumb`.)

use std::time::{Duration, Instant};

use super::*;

/// How often thumbnails go — to everyone (the Fan's) or to one viewer (its own) — and
/// what moves it. See [`Fan::pace_thumbs`].
#[derive(Debug, Clone, Copy)]
pub(super) struct Thin {
    pub(super) every: Duration,
    changed: Option<Instant>,
    clear_since: Option<Instant>,
    queued_since: Option<Instant>,
}

impl Thin {
    pub(super) fn new() -> Thin {
        Thin {
            every: THUMB_EVERY,
            changed: None,
            clear_since: None,
            queued_since: None,
        }
    }

    /// The voice is `late` ms late; `lasting`: [`Rules::thin_lasting`].
    fn step(&mut self, late: u64, lasting: bool, now: Instant) {
        let since_change = self
            .changed
            .is_none_or(|at| now.saturating_duration_since(at) >= THUMB_EVERY);
        if late >= UPLINK_QUEUED {
            self.clear_since = None;
            let queued = *self.queued_since.get_or_insert(now);
            let lasted = !lasting || now.saturating_duration_since(queued) >= THUMB_EVERY;
            if lasted && since_change && self.every < THUMB_SLOWEST {
                self.every = (self.every * 2).min(THUMB_SLOWEST);
                self.changed = Some(now);
            }
            return;
        }
        self.queued_since = None;
        if late <= UPLINK_CLEAR {
            let clear = *self.clear_since.get_or_insert(now);
            if now.saturating_duration_since(clear) >= UPLINK_CLEAR_FOR
                && since_change
                && self.every > THUMB_EVERY
            {
                self.every = (self.every / 2).max(THUMB_EVERY);
                self.changed = Some(now);
                if !lasting {
                    self.clear_since = Some(now);
                }
            }
        }
    }
}

impl Fan {
    /// Thumbnails thin out — half as often for each second it lasts, down to one every
    /// [`THUMB_SLOWEST`] — while every pair's voice is late together: a queue in the
    /// uplink, which each pair's own gate may not see (a `Path` that has listened while its
    /// siblings' traffic was on the uplink has learned their lateness as its path's own,
    /// `Path::quiet`). Back up as fast once it has been clear [`UPLINK_CLEAR_FOR`]. And each
    /// thumbnail viewer's own, by the same rule, while *its* voice is late
    /// ([`Rules::thin_own`]): the first step of the order in `docs/GROUPS.md`, "Slow
    /// connections degrade in a fixed order".
    ///
    /// For each *second* it lasts, not at first sight ([`Rules::thin_lasting`]): a joint
    /// trial refused, a keyframe for a new size, make everyone late for a report or two,
    /// every few seconds of a share's first minute — thinned at each, thumbnails went at a
    /// third of their rate for the whole of it (the engine's cases, `fan3gates`), and never
    /// came back while trials went on, since coming back took ten seconds clear for each
    /// step.
    pub(super) fn pace_thumbs(&mut self, now: Instant) {
        if !self.rules.thumb_gate {
            return;
        }
        let lasting = self.rules.thin_lasting;
        // (Every pair with a recent report: one that has none says nothing either way.)
        let shared = self
            .viewers
            .iter()
            .filter_map(|v| v.path.late(now))
            .map(|d| d.as_millis() as u64)
            .min()
            .unwrap_or(0);
        self.thin.step(shared, lasting, now);
        if !self.rules.thin_own {
            return;
        }
        for v in self.viewers.iter_mut().filter(|v| v.layer == Layer::Thumb) {
            if let Some(late) = v.path.late(now) {
                v.thin.step(late.as_millis() as u64, lasting, now);
            }
        }
    }

    /// Is a thumbnail due for this viewer, and may it go, its pair's pacer holding
    /// `backlog` bytes? About one a second ([`Fan::thumb_every`]), the viewers' spread over
    /// it, none while any viewer holds (but one moved to thumbnails for its own link,
    /// [`Rules::alone_often`]), each through the pair's own gate: a slow viewer's
    /// thumbnails thin out, nobody else's do. Never to a viewer on the full stream or one
    /// that asked for nothing.
    pub fn thumb_due(&self, id: u32, backlog: usize, now: Instant) -> bool {
        let thumbs = self
            .viewers
            .iter()
            .filter(|v| v.layer == Layer::Thumb)
            .count()
            .max(1) as u32;
        let every = self.thin.every;
        let spaced = !self.rules.stagger
            || self
                .thumb_at
                .is_none_or(|at| now.saturating_duration_since(at) >= every / thumbs);
        // (Not a viewer moved here for its own link: its holds are its link's.)
        let calm = !self.rules.thumb_gate
            || self
                .viewers
                .iter()
                .all(|v| !v.path.holding() || (v.layer == Layer::Thumb && v.own_link));
        spaced
            && calm
            && self.viewer(id).is_some_and(|v| {
                v.layer == Layer::Thumb
                    && v.thumb_at.is_none_or(|at| {
                        now.saturating_duration_since(at) >= every.max(v.thin.every)
                    })
                    && v.path.may_send(SCREEN, backlog, now)
            })
    }

    /// A thumbnail was queued for this viewer (and its `Path` told, `Path::queued`).
    pub fn thumb_sent(&mut self, id: u32, now: Instant) {
        self.thumb_at = Some(now);
        if let Some(v) = self.viewers.iter_mut().find(|v| v.id == id) {
            v.thumb_at = Some(now);
            v.taught = true;
        }
    }

    /// How often each viewer on the thumbnail layer is sent one now (one whose own voice is
    /// late, less often still).
    pub fn thumb_every(&self) -> Duration {
        self.thin.every
    }
}
