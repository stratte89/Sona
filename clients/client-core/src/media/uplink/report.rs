//! What [`Path`] takes from a report: how late the voice is, what video has arrived, and
//! how fast it crossed.

use std::time::{Duration, Instant};

use super::*;

/// Two reports this close together that count the same voice frames are one
/// measurement, sent once per video track. (They leave together; the way back can
/// part them by a little. Reports that are really two are 40 ms apart at the least.)
pub(super) const SAME_REPORT: Duration = Duration::from_millis(30);
/// Reports come every 100 ms at the least. One that follows the last by more than this
/// was held up on its way back — and with it everything it says about *when*.
const REPORT_LATE: Duration = Duration::from_millis(250);
/// The far end's arrival offsets are taken as given, within reason: an hour either way
/// is beyond any clock or queue, and keeps the arithmetic on them far from overflow
/// whatever a peer sends.
const OFFSET_MAX: i32 = 3_600_000;

impl Path {
    /// The round trip with nothing queued, as well as it is known.
    pub(super) fn trip(&self) -> Duration {
        self.echoes
            .iter()
            .map(|(_, d)| *d)
            .min()
            .or(self.rtt)
            .unwrap_or(Duration::ZERO)
    }

    /// A report from the far end arrived.
    pub fn report(&mut self, r: &Report, now: Instant) {
        if r.slot > SCREEN {
            return;
        }
        self.steered = true;
        self.reported = true;
        // The first word after a silence. Whatever was in flight across it was timed
        // by the silence, not by the link.
        if self
            .last_report
            .is_some_and(|at| now.saturating_duration_since(at) > STALE)
        {
            self.dead_at = Some(now);
            if let Some(drain) = self.draining.as_mut() {
                drain.dead = true;
            }
        }
        // Something shorter than a silence, but longer than reports are ever apart: this
        // one was held up on the way back (the way back stalls as the way out does, and
        // on a reliable transport one lost packet holds up every report behind it).
        // What it says arrived, arrived — but not when it seems to have from here, and
        // a stretch of video timed by it would be timed by the hold-up.
        if self
            .last_report
            .is_some_and(|at| now.saturating_duration_since(at) > REPORT_LATE)
        {
            self.gap_at = Some(now);
        }
        self.last_report = Some(now);
        self.expecting_since = None;
        self.tracks[r.slot].heard = true;

        // ── Voice: is it arriving at all? ──
        let voice_moved = self.voice.is_none_or(|(count, _)| count != r.voice);
        if voice_moved {
            self.voice = Some((r.voice, now));
        }
        // By the far end's own account, or by its counter not having moved from one
        // report to the next — never by how long ago the last report was: a report
        // that is late says nothing about the voice.
        let unmoved = self
            .voice
            .map_or(Duration::ZERO, |(_, at)| now.saturating_duration_since(at));
        self.stuck = unmoved.max(Duration::from_millis(r.gap_ms.min(60_000) as u64));
        // Neither voice nor video has moved for a while, with video owed: the path is
        // carrying nothing at all. That is an outage, not a rate, and nothing timed
        // across it says anything about the link's capacity. (For a while: a slow link
        // working through one large frame also shows nothing new for a second or so.)
        let track = &self.tracks[r.slot];
        let video_moved = r
            .seq
            .is_some_and(|seq| track.acked.is_none_or(|acked| seq > acked));
        if voice_moved || video_moved || track.flight.is_empty() {
            self.still_since = None;
        } else if now.saturating_duration_since(*self.still_since.get_or_insert(now)) >= OUTAGE {
            self.dead_at = Some(now);
            if let Some(drain) = self.draining.as_mut() {
                drain.dead = true;
            }
        }

        // ── Voice: how late, against the best this path has done lately. ──
        // The same account arrives once for each video track that is on; it is one
        // measurement, and is taken once.
        let again = self.voice_read.is_some_and(|(count, at, slot)| {
            slot != r.slot && count == r.voice && now.saturating_duration_since(at) < SAME_REPORT
        });
        // Our own cadence restarted a moment ago: frames from before and after it are
        // arriving together, and no two of them compare. See [`Path::voice_restarted`].
        let rebasing = self.rebase_until.is_some_and(|until| now < until);
        if rebasing {
            self.rebase();
        } else {
            self.rebase_until = None;
        }
        if !again && !rebasing {
            self.voice_read = Some((r.voice, now, r.slot));
            self.voice_half(r, video_moved, now);
        }

        // ── The far end's decoder: a queue there is a queue all the same. ──
        self.decode_queue = r.decode_queue;
        self.decode_over = if r.decode_queue > DECODE_QUEUE_HIGH {
            self.decode_over.saturating_add(1)
        } else {
            0
        };

        self.video_half(r, now);
        self.judge(now);
    }

    /// How late the voice is, by this report.
    fn voice_half(&mut self, r: &Report, video_moved: bool, now: Instant) {
        // A frame is due every 20 ms; a gap much longer than that is lateness that has
        // not arrived yet.
        let overdue = (r.gap_ms.min(60_000) as i32 - 30).max(0);
        self.overdue = overdue;
        // The voice missing and nothing else arriving either: for all that can be told,
        // the path has stopped, and whatever is in flight is not being timed by the
        // link. (Video still arriving is the path moving, with the voice waiting its
        // turn; so is lateness that has already lasted too long to be a stop.)
        if overdue > LATE_LOW && !video_moved && !self.draining.is_some_and(|drain| drain.cut) {
            self.gap_at = Some(now);
        }
        let lo = r.lo.map(|lo| lo.clamp(-OFFSET_MAX, OFFSET_MAX));
        if let Some(lo) = lo {
            // (One entry per voice frame's worth of time at the most, however fast
            // reports come: what is kept is a minimum, and so is what it is kept for.)
            match self.lows.back_mut() {
                Some((at, low)) if now.saturating_duration_since(*at) < SAME_REPORT => {
                    *low = (*low).min(lo)
                }
                _ => self.lows.push_back((now, lo)),
            }
            while self
                .lows
                .front()
                .is_some_and(|(at, _)| now.saturating_duration_since(*at) > BASE_WINDOW)
            {
                self.lows.pop_front();
            }
            self.base = Some(self.lows.iter().map(|(_, lo)| *lo).min().unwrap_or(lo));
        }
        // The *least* late frame of the interval, not the most: a queue delays all of
        // them, and one straggler is not a queue.
        let arrived_late = lo.zip(self.base).map(|(lo, base)| (lo - base).max(0));
        self.arrived_late = arrived_late;
        if let Some(arrived) = arrived_late {
            self.arriving_late = if arrived > self.low() {
                self.arriving_late.saturating_add(1)
            } else {
                0
            };
        }
        if arrived_late.is_none() && overdue == 0 {
            return;
        }
        let late = match arrived_late {
            Some(arrived) => arrived.max(overdue),
            // Nothing arrived to say how late it is. The gap is a lower bound — and so
            // is the last frame that did arrive: on a path with a queue in it the next
            // one is later still, and a report that falls between two of them must not
            // read as the voice having caught up.
            None => overdue.max(
                self.late
                    .filter(|(_, at)| now.saturating_duration_since(*at) < STALE)
                    .map_or(0, |(late, _)| late),
            ),
        };
        self.late = Some((late, now));
        self.lates.push_back((now, late));
        while self
            .lates
            .front()
            .is_some_and(|(at, _)| now.saturating_duration_since(*at) > SAMPLE_WINDOW * 2)
        {
            self.lates.pop_front();
        }
        // The allowance for the path's own lateness is for lateness the path still
        // has. A route that was longer for a while and is itself again, a spell of
        // jitter that has passed: once the voice has for a couple of seconds been as
        // early as it ever is at its best and nowhere near the allowance at its worst,
        // the allowance comes down to that worst at once — not at the pace it fades
        // by itself, a minute or more of thresholds raised over a path that no longer
        // needs them and of queues under them going unseen.
        if self.draining.is_none() && self.quiet > 0.0 {
            let watched = self
                .lates
                .front()
                .is_some_and(|(at, _)| now.saturating_duration_since(*at) >= SAMPLE_WINDOW);
            let (floor, peak) = self
                .lates
                .iter()
                .fold((i32::MAX, 0), |(floor, peak), (_, late)| {
                    (floor.min(*late), peak.max(*late))
                });
            if watched && floor <= LATE_LOW / 2 && (peak as f64) < self.quiet {
                self.quiet = peak as f64;
            }
        }
        // With nothing of ours on the path, whatever lateness is left is the path's
        // own, and no amount of sending less will cure it. Steady lateness, that is:
        // the lower of two reports in a row, neither of them part of a backlog that is
        // visibly clearing or of an outage's aftermath.
        self.quiet *= QUIET_FADE;
        let unloaded = self
            .unloaded_since
            .is_some_and(|at| now.saturating_duration_since(at) >= LISTEN + self.trip());
        let aftermath = self
            .dead_at
            .is_some_and(|at| now.saturating_duration_since(at) < Duration::from_secs(5));
        // (Not during a hold: that silence is being listened to on purpose, and its
        // verdict is given against the thresholds as they stood when it began.)
        match (
            unloaded && !aftermath && self.draining.is_none(),
            self.idle_late,
        ) {
            (true, Some(before))
                if late as i64 * 10 >= before as i64 * 9 && (late as f64) <= QUIET_MAX =>
            {
                self.quiet = self.quiet.max(late.min(before) as f64);
                self.idle_late = Some(late);
            }
            (true, _) => self.idle_late = Some(late),
            (false, _) => self.idle_late = None,
        }
        let (low, high) = (self.low(), self.high());
        if late > low {
            self.unclean = self.unclean.saturating_add(1);
            self.late_at = Some(now);
        } else {
            self.unclean = 0;
            // On time: there is no queue, so nothing timed up to now was timed through
            // one. See [`Sample`].
            for sample in &mut self.samples {
                sample.calm = true;
            }
        }
        self.over = if late > high {
            self.over.saturating_add(1)
        } else {
            0
        };
        // Frames that arrive, and arrive late, are behind a queue. Frames that are
        // merely missing may be behind one — or the path may have stopped for a moment,
        // which looks the same until it starts again.
        self.flowing_late = match arrived_late {
            Some(arrived) if arrived > high => self.flowing_late.saturating_add(1),
            _ => 0,
        };
    }

    /// Make a sample of a stretch that was waiting for the other track's report: all
    /// that crossed in it, both tracks', over how long it took. See [`Pending`].
    pub(super) fn settle(&mut self, slot: usize, now: Instant) {
        let Some(p) = self.pending[slot].take() else {
            return;
        };
        let alongside: u32 = self
            .credits
            .iter()
            .filter(|(at, _, of)| *of != slot && *at > p.start && *at <= p.arrived + SAME_REPORT)
            .map(|(_, bytes, _)| *bytes)
            .sum();
        let took = p.arrived.saturating_duration_since(p.start);
        // Nothing crosses faster than it was released: a sample well above the pace is
        // a timestamp's doing, not the link's.
        let cap = match self.pace(now) {
            0 => f64::MAX,
            pace => pace as f64 * 1.1,
        };
        let rate =
            ((p.bytes + alongside) as f64 * 8.0 / took.max(SAMPLE_FLOOR).as_secs_f64()).min(cap);
        self.samples.push_back(Sample {
            at: p.at,
            rate,
            floored: took < SAMPLE_FLOOR,
            calm: p.calm,
        });
        // Verified means seen to arrive with the voice on time, by a sample large
        // enough to mean it. A few kilobytes crossing quickly show only that the link
        // lets a few kilobytes through — every shaper has that much burst in it — and
        // are kept for what they say when the link is *slow* instead.
        if p.clean && p.solid {
            self.raise(rate, now);
        }
    }

    /// What video has arrived, by this report, and how fast it crossed.
    fn video_half(&mut self, r: &Report, now: Instant) {
        let arrived = now
            .checked_sub(Duration::from_millis(r.held_ms as u64))
            .unwrap_or(now);
        // Nothing can have been opened that was never sent: a sequence past the last
        // one handed over is not this call's, whoever says so.
        let seq = r
            .seq
            .zip(self.tracks[r.slot].queued)
            .map(|(seq, queued)| seq.min(queued));
        let trip = self.trip();
        let clean = self.clean(now);
        // Is the voice on time, as far as is known? Then nothing is queued, and what
        // crossed did not cross as fast as the link can carry.
        let calm = self.late.is_none_or(|(late, _)| late <= self.low());
        let track = &mut self.tracks[r.slot];
        if seq.is_some_and(|seq| track.acked.is_none_or(|acked| seq > acked)) {
            track.acked = seq;
            track.tail_since = None;
        }
        // One report can acknowledge the end of one frame, all of the next and the start
        // of a third — whenever several are queued behind one another, which is exactly
        // when the link is the limit and what it carries is worth knowing. They crossed
        // one after another in the same stretch of time, so they are timed as one: all
        // the bytes that crossed, from where the first of them starts to the arrival
        // this report is of. (Timed one by one, each would be given the whole stretch
        // to itself, and every one of them would read as a fraction of the link.)
        let mut crossed: u32 = 0;
        // Everything this report says has newly arrived, timed or not.
        let mut gained: u32 = 0;
        let mut from: Option<Instant> = None;
        let mut ended = false;
        // The frame still in flight after this report, and what of it has now arrived.
        let mut open: Option<u32> = None;
        while let (Some(seq), Some(flight)) = (seq, track.flight.front_mut()) {
            if seq < flight.first {
                break;
            }
            let done = seq >= flight.last;
            let Some(out_first) = flight.out_first else {
                // Acknowledged before the pacer's own account of it was read: retired
                // without a sample.
                if done {
                    track.flight.pop_front();
                    continue;
                }
                break;
            };
            let cells = flight.last - flight.first + 1;
            let got = (seq.min(flight.last) - flight.first + 1).min(cells);
            let credited = if done {
                flight.bytes
            } else {
                (flight.bytes as u64 * got / cells) as u32
            };
            gained += credited.saturating_sub(flight.counted);
            flight.counted = flight.counted.max(credited);
            // Where this frame's timing starts: when the first of these bytes could
            // have reached the far end — or, for a frame that left right behind the one
            // before it, when that one finished arriving.
            let own = out_first + trip;
            let behind = self.chain.filter(|at| *at > own);
            let start = flight.mark.or(behind).unwrap_or(own);
            let mut bytes = credited.saturating_sub(flight.credited);
            if flight.mark.is_none() && behind.is_none() {
                // Timed from the arrival of its own first cell, which is therefore the
                // start of the interval and not part of what crossed during it.
                bytes = bytes.saturating_sub((flight.bytes as u64 / cells) as u32);
            }
            if self.dead_at.is_some_and(|at| at >= start)
                || self.gap_at.is_some_and(|at| at >= start)
            {
                // Timed across an outage, or a moment's stop: start again from here.
                flight.credited = credited;
                flight.mark = Some(arrived);
            } else {
                crossed += bytes;
                from.get_or_insert(start);
                ended |= done;
                if !done {
                    open = Some(credited);
                }
            }
            if !done {
                break;
            }
            // (Only from a report made as the frame arrived. One that says the cell
            // was opened long before it was sent is not timing anything.)
            if let Some(out_last) = flight.out_last.filter(|_| r.held_ms <= 200) {
                self.echoes
                    .push_back((now, arrived.saturating_duration_since(out_last)));
            }
            self.chain = Some(arrived);
            self.crossed = true;
            track.flight.pop_front();
        }
        if gained > 0 {
            self.credits.push_back((arrived, gained, r.slot));
        }
        while self
            .credits
            .front()
            .is_some_and(|(at, ..)| now.saturating_duration_since(*at) > SAMPLE_WINDOW * 2)
        {
            self.credits.pop_front();
        }
        self.reported_at[r.slot] = Some(now);
        // What the other track was waiting to hear, it has now heard.
        let other = 1 - r.slot;
        self.settle(other, now);
        self.settle(r.slot, now);
        if let Some(start) = from {
            let took = arrived.saturating_duration_since(start);
            let solid = crossed >= SOLID_BYTES && took >= SOLID_TIME;
            // Part-way through a frame, only once enough has crossed to stand on its
            // own; at a frame's end, whatever there is that is worth timing.
            if solid || (ended && crossed >= SAMPLE_BYTES) {
                self.pending[r.slot] = Some(Pending {
                    start,
                    arrived,
                    bytes: crossed,
                    solid,
                    calm,
                    clean,
                    at: now,
                });
                let track = &mut self.tracks[r.slot];
                if let (Some(credited), Some(flight)) = (open, track.flight.front_mut()) {
                    flight.credited = credited;
                    flight.mark = Some(arrived);
                }
                // Nothing to wait for: the other track is off, or has just been
                // reported on.
                let heard = self.reported_at[other]
                    .is_some_and(|at| now.saturating_duration_since(at) < SAME_REPORT);
                if !self.tracks[other].on || heard {
                    self.settle(r.slot, now);
                }
            }
        }
        while self
            .echoes
            .front()
            .is_some_and(|(at, _)| now.saturating_duration_since(*at) > BASE_WINDOW)
        {
            self.echoes.pop_front();
        }
        while self
            .samples
            .front()
            .is_some_and(|sample| now.saturating_duration_since(sample.at) > SAMPLE_WINDOW)
        {
            self.samples.pop_front();
        }
        // While a queue drains, what was already on the wire is still arriving — at
        // the rate the link really has. That is a better figure than the cut was made
        // with, and the cut is corrected to it (downward only; one event, one cut).
        if self.draining.is_some_and(|drain| drain.cut) {
            if let Some(measured) = self.measured(now) {
                if measured * USE < self.verified {
                    self.verified = (measured * USE).max(FLOOR);
                    self.limit = Some((measured.max(FLOOR), now));
                    if let Some(drain) = self.draining.as_mut() {
                        drain.measured = true;
                    }
                    self.fit(now);
                }
            }
        }
    }
}
