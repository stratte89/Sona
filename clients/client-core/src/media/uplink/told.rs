//! What [`Path`] is told by its caller: which tracks are on, what was handed to the
//! pacer and what the pacer released, that the far end reports — and the clock.

use std::time::{Duration, Instant};

use super::*;

impl Path {
    /// The far end has shown it reports; `rtt` is a round trip on the control path, if
    /// one was measured.
    pub fn peer_reports(&mut self, rtt: Option<Duration>) {
        self.steered = true;
        if let Some(rtt) = rtt {
            self.rtt = Some(self.rtt.map_or(rtt, |old| old.min(rtt)));
        }
    }

    /// Stop steering, because the engine's toggle says so (see
    /// [`super::super::MediaToggles::video_adaptive`]): from here the video goes out the
    /// way it does to a peer that never reported — top rung, unpaced, ungated. What was
    /// learned about the link is kept, for if it is switched back on.
    pub fn unsteer(&mut self) {
        self.give_up();
        self.reported = false;
        self.last_report = None;
        self.expecting_since = None;
        self.offer = None;
        for track in &mut self.tracks {
            track.heard = false;
            track.acked = track.released;
            track.tail_since = None;
        }
        self.chain = None;
    }

    /// Stop steering: the far end said it reports and then never did. Only ever for a
    /// peer that has not reported once in this call.
    fn give_up(&mut self) {
        self.steered = false;
        for track in &mut self.tracks {
            track.flight.clear();
        }
        self.draining = None;
    }

    /// A track was switched on or off. Off: whatever was in flight will never be shown,
    /// and the next share starts with a keyframe — but everything learned about the
    /// link is kept, which is the point of this being one object per call.
    pub fn track(&mut self, slot: usize, on: bool, now: Instant) {
        let track = &mut self.tracks[slot];
        if track.on == on {
            return;
        }
        track.on = on;
        track.flight.clear();
        track.tail_since = None;
        track.resync = false;
        track.last_queued_at = None;
        track.heard = false;
        track.queued = None;
        track.acked = None;
        track.released = None;
        if slot == SCREEN && on {
            // A new share: what its encoder makes of the picture is found out afresh — and
            // what the last one's picture did (drowned, and when) is not this one's.
            self.quant = quant::Quant::new();
            self.drowned_at = None;
            self.why = Why::Link;
            self.source = source::Source::new(Some(now));
        }
        if !on && self.tracks.iter().all(|t| !t.on) {
            // Nothing is being sent, so nothing is owed a report.
            self.expecting_since = None;
            self.draining = None;
            self.chain = None;
        }
        self.fit(now);
    }

    /// Our own voice cadence was restarted (the sender stalled and resynchronised):
    /// every voice frame from here on is offset from the ones before, so the far end's
    /// arrival offsets are no longer comparable with the baseline.
    ///
    /// Not from this instant, though. Reports already on their way back are about the
    /// frames from before, and for a moment after that the far end is still receiving
    /// some of each; a baseline taken from any of it would have every later frame read
    /// as late by the length of the stall, for as long as the baseline is remembered.
    /// So nothing is concluded from the voice until that has passed.
    pub fn voice_restarted(&mut self, now: Instant) {
        self.rebase();
        self.draining = None;
        self.rebase_until = Some(now + REBASE + self.trip());
    }

    /// Forget how late the voice has been: what is known was measured against a
    /// baseline that no longer describes the path.
    pub(super) fn rebase(&mut self) {
        self.lows.clear();
        self.base = None;
        self.late = None;
        self.lates.clear();
        self.late_at = None;
        self.idle_late = None;
        self.over = 0;
        self.flowing_late = 0;
        self.overdue = 0;
        self.arrived_late = None;
        self.arriving_late = 0;
        self.unclean = 0;
        self.warn_since = None;
    }

    /// A frame sealed into cells `first..=last` (`bytes` on the wire) was handed to the
    /// pacer. `key` with a size (the frame's longer side) records what a keyframe costs
    /// at that size.
    pub fn queued(
        &mut self,
        slot: usize,
        (first, last): (u64, u64),
        bytes: u32,
        key: Option<u32>,
        now: Instant,
    ) {
        if let (true, Some(width)) = (slot == SCREEN, key) {
            self.key_seen = Some((width, bytes));
        }
        self.sent.push_back((now, bytes, slot));
        while self
            .sent
            .front()
            .is_some_and(|(at, ..)| now.saturating_duration_since(*at) > RECENT)
        {
            self.sent.pop_front();
        }
        let track = &mut self.tracks[slot];
        track.queued = Some(last);
        track.last_queued_at = Some(now);
        // Blind calls keep no flight: nothing will ever acknowledge it.
        if !self.steered {
            return;
        }
        if !self.reported {
            self.expecting_since.get_or_insert(now);
        }
        track.flight.push_back(Flight {
            first,
            last,
            bytes,
            out_first: None,
            out_last: None,
            credited: 0,
            mark: None,
            counted: 0,
        });
    }

    /// The track's source handed over a new frame (not the same one again: see
    /// `source`). Only the screen's are counted.
    pub fn fresh(&mut self, slot: usize, now: Instant) {
        if slot == SCREEN && self.tracks[SCREEN].on {
            let asked = self.cadence(SCREEN);
            self.source.fresh(asked, now);
        }
    }

    /// Can the track's encoder take frames at the rate of the rungs above
    /// [`SCREEN_UNSTEERED`], at the size it is encoding, within its share of the machine?
    /// The engine's governor says, and the rungs are not the screen's while it cannot (see
    /// `source`): a machine that cannot encode thirty frames a second stays where it
    /// always was, so that a rung at thirty can never be what makes it give up a size.
    pub fn encoder_keeps_up(&mut self, slot: usize, keeps_up: bool) {
        if slot == SCREEN {
            self.source.encoder = keeps_up;
        }
    }

    /// A screen frame the encoder made was sent: what its quantiser says about the size.
    /// See `quant`. (A frame that was not sent — held back, or too large to send — says
    /// nothing about the picture the far end is looking at, and is not reported.)
    pub fn coded(&mut self, frame: Coded, now: Instant) {
        self.quant.coded(frame, now);
    }

    /// The pacer released the cell `seq` of a track at `at`.
    ///
    /// These notices come from another task, a moment after the fact — and so can come
    /// after the track they are about has been switched off. Such a one is of a share
    /// that is over: nobody will ever acknowledge the cell it names, and counted as
    /// "on the path" it would hold the *other* track's video for the rest of the call.
    pub fn released(&mut self, slot: usize, seq: u64, at: Instant) {
        let track = &mut self.tracks[slot];
        if !track.on {
            return;
        }
        track.released = Some(track.released.map_or(seq, |r| r.max(seq)));
        for flight in track.flight.iter_mut() {
            if seq < flight.first {
                break;
            }
            flight.out_first.get_or_insert(at);
            if seq >= flight.last {
                flight.out_last.get_or_insert(at);
            }
        }
    }

    /// How much of ours is on the path — released and not yet acknowledged — as the
    /// time the link needs to carry it at the verified rate. The most our own video
    /// can be making the voice late by: a queue is made of what was put in it.
    pub(super) fn depth(&self) -> Duration {
        let mut bytes = 0.0;
        for track in self.tracks.iter().filter(|t| t.on) {
            let Some(released) = track.released else {
                continue;
            };
            for flight in &track.flight {
                if released < flight.first {
                    break;
                }
                let cells = (flight.last - flight.first + 1) as f64;
                let out = (released.min(flight.last) - flight.first + 1) as f64;
                let back = track
                    .acked
                    .filter(|acked| *acked >= flight.first)
                    .map_or(0.0, |acked| {
                        (acked.min(flight.last) - flight.first + 1) as f64
                    });
                bytes += flight.bytes as f64 * (out - back).max(0.0) / cells;
            }
        }
        Duration::from_secs_f64(bytes * 8.0 / self.verified.max(FLOOR))
    }

    /// Is anything of ours on the path: released, and not yet acknowledged? (Of a
    /// track that is on. What a stopped one left out there is not waited for.)
    pub(super) fn on_path(&self) -> bool {
        self.tracks
            .iter()
            .any(|t| t.on && t.released.is_some() && t.acked < t.released)
    }

    /// Re-evaluate on the clock. Call often (every encode tick); it is a handful of
    /// comparisons. `backlog` is the video the pacer holds, bytes; `blocked` is the
    /// share of the last half second the pacer spent waiting on the transport rather
    /// than on its own schedule (0..=1).
    pub fn tick(&mut self, backlog: usize, blocked: f32, now: Instant) {
        if !self.steered {
            return;
        }
        // Said it reports, and then nothing: only before the first report — after one,
        // silence is the path's, not the peer's.
        if !self.reported
            && self
                .expecting_since
                .is_some_and(|at| now.saturating_duration_since(at) > FIRST_REPORT * 2)
        {
            self.give_up();
            return;
        }
        if self.on_path() {
            self.unloaded_since = None;
        } else {
            self.unloaded_since.get_or_insert(now);
        }
        // The transport itself is refusing what the pace offers, with the voice on
        // time: a limit the voice cannot show (a policer, a congestion window driven by
        // loss). Believe it.
        if blocked > 0.5 && self.clean(now) && self.settled(now) {
            let crossing = self.crossing(now);
            self.cut(crossing, now);
        }
        // A tail that was released and never acknowledged, with reports still arriving
        // and nothing left to wait for.
        let (silent, verified) = (self.silent(now), self.verified);
        let holding = self.draining.is_some();
        let mut lost = false;
        for track in &mut self.tracks {
            let outstanding: u64 = track.flight.iter().map(|f| f.bytes as u64).sum();
            // (Nothing waiting — or what waits is being held back, which is no reason
            // to expect the tail to move.)
            let trailing = track.on
                && !silent
                && (backlog == 0 || holding)
                && outstanding > 0
                && track.flight.iter().all(|f| f.out_last.is_some());
            if !trailing {
                track.tail_since = None;
                continue;
            }
            let patience = TAIL_LOST.max(Duration::from_secs_f64(
                3.0 * outstanding as f64 * 8.0 / verified,
            ));
            if now.saturating_duration_since(*track.tail_since.get_or_insert(now)) >= patience {
                // Gone, and so no longer on the path: a hold waiting for it to arrive
                // would wait for good.
                track.flight.clear();
                track.acked = track.released;
                track.resync = true;
                track.tail_since = None;
                lost = true;
            }
        }
        if lost {
            self.chain = None;
        }
        // A sample that has waited long enough for the other track's report.
        for slot in [CAMERA, SCREEN] {
            if self.pending[slot]
                .is_some_and(|p| now.saturating_duration_since(p.at) >= report::SAME_REPORT)
            {
                self.settle(slot, now);
            }
        }
        self.judge(now);
        self.try_more(now);
        self.fit(now);
    }
}
