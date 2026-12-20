//! The sharer's own uplink, when every copy queues in it at once ([`Rules::collapse`]), and
//! what that says about whether it can carry the share at all ([`Rules::starve_evidence`]).
//!
//! **A collapse.** Each pair's `Path` judges a queue by what of its own is on the path ("a
//! queue is made of what was put in it", `judge`): one copy of W is a W-th of the queue the
//! copies made together, so by that rule the lateness is not its doing. It holds, listens,
//! cuts nothing — or a step at a time, retesting each — and its copy goes back to filling
//! the uplink. The real engine, four viewers, the sharer's uplink from 10 to 1.5 Mbit/s
//! behind a 500 ms router buffer: a rung per ~5 s for 35 s, the sharer's voice at every ear
//! 87–89 %, ~30 gaps up to 560 ms (seen on real app instances); the same `Path` alone, as
//! in a 1:1 call, measures its queue and cuts once. What the Fan knows that no `Path` does:
//! every counted pair's voice late together is the uplink, and what all the copies delivered
//! between them while it queued is what the uplink carries of the share. So once that has
//! lasted [`MEASURE_MIN`], each copy is cut to its share of it ([`Path::cut_shared`]) —
//! when that is less than the rung the share is at (a joint trial refused measures between
//! the rung and the next: the `Path`s refuse it themselves, and nothing is cut for it).
//!
//! **Can it carry the share at all?** The same measure, under what the bottom rung needs
//! for every copy, is the evidence starvation ([`Rules::starve`]) was missing: "every
//! viewer's `Path` under the floor" is a share opening on several viewers (each seeded at a
//! W-th of an opening — refused for eight minutes on an idle uplink when its climb took 5 s,
//! on real app instances), and was never true of `Path`s that stopped measuring while
//! another held the gate. But a dip measures short too, for as long as it lasts, and a dip
//! is not starvation (`fan3gates`): so the bottom rung is then *tried* for every copy,
//! [`CONFIRM_AFTER`] later, once the queue is gone ([`Path::probe`]). Refused by every one
//! of them — the uplink still cannot — the share is starved; carried by any, it is not.

use std::time::{Duration, Instant};

use super::*;

/// Every counted viewer's voice at least this late at once — a `Path`'s own reading of a
/// queue (`LATE_HIGH`), on every pair: the shared uplink's queue.
const QUEUED: Duration = Duration::from_millis(100);
/// ... and it is not over until that has not been so for this long. (Under tail drops a
/// report may carry no voice that arrived at all: at 0.7 Mbit/s the queue "ended" for a
/// tick, and a 300 ms reading of 25 kbit/s a copy, on a link giving ~63, was taken as the
/// whole of it.)
const QUEUE_GRACE: Duration = Duration::from_millis(300);
/// ... for this long, at least, before what the copies delivered meanwhile is taken as the
/// uplink's measure; and over at most the last this much of it. (On WebSocket the voice
/// comes late in bursts of a few hundred milliseconds, all four pairs together: a longer
/// wait missed every one of them, and four `Path`s kept their old rates.)
const MEASURE_MIN: Duration = Duration::from_millis(300);
const MEASURE_MAX: Duration = Duration::from_secs(1);
/// A measure under the bottom rung is believed only over this long, or once the queue is
/// over: what a far end reports is everything up to the first cell it is still missing, so
/// over a lossy moment a cell sent again holds back the count of all behind it — over
/// 300 ms the real engine read 66 kbit/s a copy (QUIC, tail drops) on a link giving each
/// ~250. Short and under-read look the same until the window is longer.
const MEASURE_SURE: Duration = Duration::from_millis(700);
/// A measure under this share of the rung's bitrate is the uplink not carrying the rung —
/// over [`MEASURE_SURE`] or more; over less, only under [`CARRIES_QUICK`]. (A joint trial
/// refused at the edge of what the uplink carries queues every copy for a moment and reads
/// around the rung; a fall reads far under it — 0.16–0.2 of it, 10 → 1.5 Mbit/s under four
/// viewers. Cut at 0.9 over 300 ms, W2 on 10 Mbit/s in the model changed its settled rung
/// 2.5–2.7 times a minute, steady and with pages flipping.)
const CARRIES: f64 = 0.9;
const CARRIES_QUICK: f64 = 0.6;
/// The bottom rung is tried for every copy no sooner than this after the uplink was first
/// measured short of it: longer than a dip (`fan3gates`: 3 s to a tenth, 2 s to nothing).
const CONFIRM_AFTER: Duration = Duration::from_secs(4);
/// ... and only with every counted pair's voice under this, ms: the queue gone.
const CALM_LATE: Duration = Duration::from_millis(40);
/// A trial of the bottom rung still running this long has been carried in all but name.
const PROBE_MAX: Duration = Duration::from_secs(6);

/// What the Fan has seen of its uplink.
#[derive(Debug, Default, Clone, Copy)]
pub(super) struct Uplink {
    /// Since when every counted viewer's voice has been late together, and since when it
    /// has not been (within [`QUEUE_GRACE`]).
    queued_since: Option<Instant>,
    unqueued_since: Option<Instant>,
    /// When the copies were last cut for it.
    cut_at: Option<Instant>,
    /// The last measure: bits a second per copy, and when.
    pub(super) measured: Option<(f64, Instant)>,
    /// A measure under the bottom rung over less than [`MEASURE_SURE`], not yet acted on.
    unsure: Option<f64>,
    /// Measured short of the bottom rung for as many copies: since when; when the bottom
    /// rung was then tried for every copy; and whether it was refused by all of them.
    short: Option<Instant>,
    probed: Option<Instant>,
    pub(super) confirmed: bool,
    /// Times the share was refused to every viewer for it (each refusal is tried again
    /// twice as late as the one before).
    pub(super) refusals: u32,
}

impl Fan {
    /// Each tick: is every copy queuing in the uplink, what does it carry, and can it carry
    /// the bottom rung for all of them? See the module docs.
    pub(super) fn watch_uplink(&mut self, now: Instant) {
        if !self.rules.collapse {
            return;
        }
        let counted = self.counted_ids();
        self.measure_uplink(&counted, now);
        if self.rules.starve_evidence {
            self.confirm_short(&counted, now);
        }
    }

    fn measure_uplink(&mut self, counted: &[u32], now: Instant) {
        let queued = {
            let mut them = self.viewers.iter().filter(|v| counted.contains(&v.id));
            counted.len() >= 2
                && them
                    .clone()
                    .all(|v| v.path.late(now).is_some_and(|l| l >= QUEUED))
                // (Frames arriving late somewhere: a queue, not a path that has stopped.)
                && them.any(|v| v.path.arriving_late(now).is_some_and(|l| l >= QUEUED))
        };
        if !queued {
            let off = *self.uplink.unqueued_since.get_or_insert(now);
            if self.uplink.queued_since.is_some()
                && now.saturating_duration_since(off) < QUEUE_GRACE
            {
                return;
            }
            self.uplink.queued_since = None;
            // (The queue is over before a longer measure: what was measured stands.)
            if let Some(per) = self.uplink.unsure.take() {
                self.measured_short(per, now);
                self.cut_copies(per, CARRIES_QUICK, now);
            }
            return;
        }
        self.uplink.unqueued_since = None;
        let since = *self.uplink.queued_since.get_or_insert(now);
        // Up to the last report every counted pair sent: a `Path`'s lateness stands for a
        // while after its report (`late`), and while every copy holds a far end may say
        // nothing — a window run on past it measures the silence. (The model, every
        // `Path` holding after a fall from 20 to 3 Mbit/s: 154 → 140 kbit/s a copy, on a
        // link giving each ~560.)
        let to = self
            .viewers
            .iter()
            .filter(|v| counted.contains(&v.id))
            .filter_map(|v| v.path.heard_at())
            .min()
            .unwrap_or(now)
            .min(now);
        // (A fresh measure for each cut.)
        let from = [Some(since), self.uplink.cut_at, to.checked_sub(MEASURE_MAX)]
            .into_iter()
            .flatten()
            .max()
            .unwrap_or(since);
        let window = to.saturating_duration_since(from);
        let copies = self.copies();
        if window < MEASURE_MIN || copies < 2 {
            return;
        }
        let delivered: u64 = self
            .viewers
            .iter()
            .filter(|v| v.layer == Layer::Full && !v.reopen)
            .map(|v| v.path.delivered_between(from, to))
            .sum();
        if delivered == 0 {
            return; // nothing moved at all: an outage, not a queue
        }
        let per = delivered as f64 * 8.0 / window.as_secs_f64() / copies as f64;
        self.uplink.measured = Some((per, now));
        if per < floor_rate() && window < MEASURE_SURE {
            self.uplink.unsure = Some(per);
            return;
        }
        self.uplink.unsure = None;
        self.measured_short(per, now);
        let carries = if window < MEASURE_SURE {
            CARRIES_QUICK
        } else {
            CARRIES
        };
        self.cut_copies(per, carries, now);
    }

    /// A measure under the bottom rung for every copy is evidence of starvation.
    fn measured_short(&mut self, per: f64, now: Instant) {
        if per < floor_rate() && self.rules.starve_evidence {
            self.uplink.short.get_or_insert(now);
            if self.uplink.probed.is_some() {
                // Short again while the bottom rung was tried: the uplink cannot carry it.
                self.uplink.confirmed = true;
            }
        }
    }

    /// Every copy cut to `per` — when that is under `carries` of what the share's rung sends.
    fn cut_copies(&mut self, per: f64, carries: f64, now: Instant) {
        if per >= SCREEN_LADDER[self.rung].bitrate as f64 * carries {
            return;
        }
        let mut cut = false;
        for v in self
            .viewers
            .iter_mut()
            .filter(|v| v.layer == Layer::Full && !v.reopen)
        {
            if per * USE < v.path.verified() {
                v.path.cut_shared(per, now);
                cut = true;
            }
        }
        if cut {
            self.uplink.cut_at = Some(now);
        }
    }

    /// The uplink measured short of the bottom rung: confirmed by a trial of it for every
    /// copy that every one of them refused — or voided by any of them carrying it.
    fn confirm_short(&mut self, counted: &[u32], now: Instant) {
        let floor = floor_rate();
        // The same evidence from the `Path`s themselves: every counted one under the floor
        // with a ceiling under it that it still believes — each was made late at less than
        // the bottom rung needs (a cut it measured, a trial refused). (Not a share still
        // opening: a `Path` seeded low has met no ceiling.) Where the `Path`s cut quickly
        // enough by themselves, every copy never queues for long together.
        let ceilinged = counted.len() >= 2
            && self
                .viewers
                .iter()
                .filter(|v| counted.contains(&v.id))
                .all(|v| v.path.limit(now).is_some_and(|l| l < floor));
        if ceilinged {
            self.uplink.short.get_or_insert(now);
        }
        let Some(since) = self.uplink.short else {
            return;
        };
        if self.uplink.confirmed {
            return;
        }
        let them = || self.viewers.iter().filter(|v| counted.contains(&v.id));
        if counted.len() < 2 || them().any(|v| v.path.verified() >= floor) {
            // Fewer than two, or a link shown to carry the bottom rung since: not short.
            self.uplink.short = None;
            self.uplink.probed = None;
            return;
        }
        match self.uplink.probed {
            None => {
                let calm = them()
                    .all(|v| !v.path.holding() && v.path.late(now).is_some_and(|l| l < CALM_LATE));
                if now.saturating_duration_since(since) < CONFIRM_AFTER || !calm {
                    return;
                }
                let mut tried = false;
                for v in self.viewers.iter_mut().filter(|v| counted.contains(&v.id)) {
                    tried |= v.path.probe(floor * 1.02, now);
                }
                if tried {
                    self.uplink.probed = Some(now);
                }
            }
            Some(at) => {
                if !them().any(|v| v.path.trying()) {
                    // Every trial over, and nobody over the floor (or it would have been
                    // voided above): refused by all.
                    self.uplink.confirmed = true;
                } else if now.saturating_duration_since(at) >= PROBE_MAX {
                    self.uplink.short = None;
                    self.uplink.probed = None;
                }
            }
        }
    }

    /// The share was refused to every viewer for it: what led there is spent.
    pub(super) fn uplink_spent(&mut self) {
        self.uplink.short = None;
        self.uplink.probed = None;
        self.uplink.confirmed = false;
    }

    /// The uplink's last measure per copy, bits a second, if lately; and whether it is
    /// short of the bottom rung, being tried, or confirmed so (for the log).
    pub(super) fn uplink_said(&self, now: Instant) -> (Option<f64>, &'static str) {
        let measured = self
            .uplink
            .measured
            .filter(|(_, at)| now.saturating_duration_since(*at) < Duration::from_secs(10))
            .map(|(per, _)| per);
        let state = match (self.uplink.short, self.uplink.probed, self.uplink.confirmed) {
            (_, _, true) => "short",
            (Some(_), Some(_), _) => "trying the floor",
            (Some(_), None, _) => "short?",
            _ => "",
        };
        (measured, state)
    }
}
