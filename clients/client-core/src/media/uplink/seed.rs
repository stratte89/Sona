//! A seam for a group share's Fan (`super::super::fan`), and for it alone: nothing in a
//! 1:1 call calls anything here, and nothing here changes what a `Path` does unless it is
//! called — what it is told (a rate to start from, a cut measured over every pair's queue,
//! a rate to try) it then handles as it handles its own.

use std::time::Instant;

use super::*;

impl Path {
    /// Start from `verified` rather than from [`START`]. Told before the first frame,
    /// by a group share: a share opening on W pairs at once through one uplink starts
    /// each from a W-th of what a 1:1 share starts from, so that between them they ask
    /// the uplink for what one opening does; a viewer joining a share already running
    /// may start from what the others' links have been shown to carry.
    pub fn seed(&mut self, verified: f64, now: Instant) {
        self.verified = verified.clamp(FLOOR, CEILING);
        self.fit(now);
    }

    /// The same, for a rate that is not a guess — what other pairs' links through the same
    /// uplink carry now: the opening frame is paced as any later one ([`REACH`], not
    /// [`REACH_OPENING`]), which doubles a guess to find out quickly how far off it is.
    pub fn seed_known(&mut self, verified: f64, now: Instant) {
        self.seed(verified, now);
        self.crossed = true;
    }

    /// Is a rung on trial? (What [`Path::padding`] says, but also while a hold has the
    /// padding off.)
    pub fn trying(&self) -> bool {
        self.steered && self.offer.is_some()
    }

    /// The least round trip measured on the control path (what [`Path::peer_reports`] was
    /// told), if any: for a group share opening a pair's video again on a new `Path`.
    pub fn round_trip(&self) -> Option<std::time::Duration> {
        self.rtt
    }

    /// Bytes of our video the far end has reported opening that arrived in `[from, to]`
    /// (both tracks; what [`Path::report`] credits, timed or not, kept for twice the sample
    /// window): what this pair's link delivered of ours. A group share sums it over its
    /// pairs — the sharer's uplink carried all of them.
    pub fn delivered_between(&self, from: Instant, to: Instant) -> u64 {
        self.credits
            .iter()
            .filter(|(at, ..)| *at >= from && *at <= to)
            .map(|(_, bytes, _)| *bytes as u64)
            .sum()
    }

    /// When the far end's last report arrived. ([`Path::late`] stands for a while after
    /// it: what it says of the path is as of then.)
    pub fn heard_at(&self) -> Option<Instant> {
        self.last_report
    }

    /// How late the voice frames that *arrived* were, by the last report, if it is recent
    /// and had any: a queue in front of them — as against frames merely missing, which a
    /// path that stopped for a moment shows as well ([`Path::late`] is either).
    pub fn arriving_late(&self, now: Instant) -> Option<std::time::Duration> {
        self.late
            .filter(|(_, at)| now.saturating_duration_since(*at) < STALE)
            .and(self.arrived_late)
            .map(|ms| std::time::Duration::from_millis(ms.max(0) as u64))
    }

    /// Try `rate` now, from under it, as a trial of the next step is tried (`try_more`) and
    /// judged the same way — asked by a group share's Fan: its uplink was measured, while
    /// every copy queued in it, to carry less than the bottom rung for as many, and only
    /// sending the bottom rung can tell a dip that has passed from a link that carries
    /// less for good. Nothing is begun during a hold, another trial, or a rest (a link cut
    /// at its floor sends nothing for a while: a trial then would be of nothing). Whether
    /// it was.
    pub fn probe(&mut self, rate: f64, now: Instant) -> bool {
        if !self.steered
            || self.offer.is_some()
            || self.draining.is_some()
            || self.resting_until.is_some_and(|until| now < until)
            || rate <= self.verified
        {
            return false;
        }
        self.offer = Some((rate.min(CEILING), now));
        self.offer_proven = true;
        self.offer_extra = false;
        self.stood = 0;
        self.fit(now);
        true
    }

    /// The link was measured to carry `measured` bits a second for this pair, through a
    /// queue that every pair of a group share made together in their one uplink: cut to
    /// it, as `judge` cuts a pair that measured a queue of its own.
    ///
    /// What `judge` cannot do for it: a pair's own video is a share of that queue, so by
    /// its own reckoning ("a queue is made of what was put in it") the lateness is not its
    /// doing, and it cuts nothing for it — or a step at a time, retesting each. So the
    /// cut is believed like a measured one, and the hold it may be in learns nothing more:
    /// what the voice does while the other pairs' video drains says nothing about this
    /// pair (taken as its own, it would be undone, and the siblings' queue learned as the
    /// path's own lateness, `quiet`).
    pub fn cut_shared(&mut self, measured: f64, now: Instant) {
        self.cut(Some(measured), now);
        let after = (self.verified, self.limit, self.limit_ttl);
        if let Some(drain) = self.draining.as_mut() {
            drain.cut = true;
            drain.measured = true;
            // (Ended as an outage's hold ends: what it would put back is the cut, and it
            // learns no lateness as the path's own.)
            drain.before = after;
            drain.dead = true;
        }
    }
}
