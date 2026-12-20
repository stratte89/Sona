//! How [`Path`] reads what it has been told: when the voice counts as late, and when
//! the link is held, cut and raised.

use std::time::{Duration, Instant};

use super::*;

fn mean(rates: &[f64]) -> f64 {
    rates.iter().sum::<f64>() / rates.len() as f64
}

impl Path {
    /// Lateness under which the voice counts as on time, and over which as queued: the
    /// fixed thresholds, plus what this path does by itself.
    pub(super) fn low(&self) -> i32 {
        LATE_LOW + self.quiet as i32
    }
    pub(super) fn high(&self) -> i32 {
        LATE_HIGH + (self.quiet * 1.5) as i32
    }

    /// No report lately, though one is owed.
    pub(super) fn silent(&self, now: Instant) -> bool {
        match (self.last_report, self.expecting_since) {
            (_, Some(since)) => now.saturating_duration_since(since) > FIRST_REPORT,
            (Some(at), None) => {
                self.tracks.iter().any(|t| t.on && t.heard)
                    && now.saturating_duration_since(at) > STALE
            }
            (None, None) => false,
        }
    }

    /// The voice is known, recently, to be on time.
    pub(super) fn clean(&self, now: Instant) -> bool {
        self.draining.is_none()
            && self.late.is_some_and(|(late, at)| {
                late <= self.low() && now.saturating_duration_since(at) < STALE
            })
    }

    pub(super) fn settled(&self, now: Instant) -> bool {
        self.settle_until.is_none_or(|until| now >= until)
    }

    /// What the link has just been measured to carry: the recent capacity samples that
    /// were taken through a queue (see [`Sample`]) — if they agree.
    ///
    /// A link with a queue in front of it carries what it carries: one stretch of
    /// video after another crosses at the same rate, give or take. A path whose
    /// latency jumps about does something else to them. A stretch that happens to
    /// span a jump is timed by the jump — and the voice is late across it too, so by
    /// that test alone it looks like a measurement. What it does not look like is the
    /// one before it, or the one after. So it takes two, within half again of each
    /// other; a single figure, or figures that are all over the place, measure
    /// nothing.
    pub(super) fn measured(&self, now: Instant) -> Option<f64> {
        let counts =
            |sample: &Sample| !sample.calm && self.late_at.is_some_and(|at| at > sample.at);
        let recent = self.recent(now, counts);
        let (least, most) = recent
            .iter()
            .fold((f64::MAX, 0.0f64), |(least, most), rate| {
                (least.min(*rate), most.max(*rate))
            });
        (recent.len() >= 2 && most <= least * 1.5).then(|| mean(&recent))
    }

    /// What has lately been crossing, queue or no queue: what the *transport* lets
    /// through, when it is the transport that is refusing more.
    pub(super) fn crossing(&self, now: Instant) -> Option<f64> {
        let recent = self.recent(now, |_| true);
        (!recent.is_empty()).then(|| mean(&recent))
    }

    /// The least the voice has been late by in the last `over` — where a queue shows
    /// and a path's own jitter does not. `None`: nothing was reported in that time.
    pub(super) fn floor(&self, over: Duration, now: Instant) -> Option<i32> {
        self.lates
            .iter()
            .filter(|(at, _)| now.saturating_duration_since(*at) <= over)
            .map(|(_, late)| *late)
            .min()
    }

    fn recent(&self, now: Instant, counts: impl Fn(&Sample) -> bool) -> Vec<f64> {
        self.samples
            .iter()
            .filter(|sample| {
                !sample.floored
                    && now.saturating_duration_since(sample.at) < RECENT
                    && counts(sample)
            })
            .map(|sample| sample.rate)
            .collect()
    }

    pub(super) fn raise(&mut self, rate: f64, now: Instant) {
        let mut to = rate.min(CEILING);
        if let Some(limit) = self.limit(now) {
            to = to.min(limit * UNDER_LIMIT);
        }
        // A step past the most a share ever had that a trial of it was refused is taken by
        // a trial and in no other way, for as long as that refusal stands: until a trial of
        // the step passes (`try_more`), or a refusal of something else takes its place.
        // What the traffic shows can read a link just short of the step as carrying it — on
        // a true 6 Mbit/s link, 7.2 to 7.6 Mbit/s with the voice on time — and the ceiling
        // the refusal left is believed for forty seconds at most: each time it lapsed, the
        // next sample put the share on the rung it had just been refused, the voice was late
        // a couple of seconds later, and the trim for that left nothing behind it. Seven
        // times in five minutes, around a back-off that only ever applied to trials. (Not
        // only while the refusal's wait lasts: let go when it is up, the first sample to
        // read high takes the rung before the trial that is then begun can say whether it
        // should.) The rate a step is offered at is what fits it and 2 % over (`try_more`),
        // so this keeps the rate 3 % short of fitting it — where the refusal's own ceiling
        // holds it for as long as that is believed.
        if let Some((refused, _)) = self.refused.filter(|_| self.refused_extra) {
            to = to.min(refused * UNDER_LIMIT);
        }
        if to > self.verified {
            self.verified = to;
            self.fit(now);
        }
    }

    /// The voice was made late at `hit`: a ceiling, believed for a while.
    ///
    /// One found again after it had been waited out and tried: believed for longer this
    /// time. A different one: start over. And a second finding while the first is
    /// still believed is neither — it is the same finding, still being made.
    fn ceiling(&mut self, hit: f64, now: Instant) {
        if let Some((old, at)) = self.limit {
            if now.saturating_duration_since(at) >= self.limit_ttl {
                self.limit_ttl = if hit > old * 0.75 && hit < old * 1.33 {
                    (self.limit_ttl * 2).min(LIMIT_TTL_MAX)
                } else {
                    LIMIT_TTL
                };
            }
        }
        self.limit = Some((hit, now));
        self.met_ceiling = true;
    }

    /// The rung on trial was more than the link would take. That is all a failed trial
    /// says: the rate from before it had the voice on time, and stands.
    pub(super) fn refuse(&mut self, now: Instant) -> bool {
        let Some((offered, _)) = self.offer.take() else {
            return false;
        };
        // What it failed against: the ceiling already known, if there is one — no
        // trial has got past it since it was found, so this is that ceiling found
        // again — and otherwise the rate that was tried.
        let hit = self.limit.map_or(offered, |(limit, _)| limit.min(offered));
        self.ceiling(hit, now);
        // The same step refused again is left alone for twice as long as last time —
        // and for much longer still if nothing was using the rungs under it: that was
        // a question asked on the picture's behalf by padding, and the picture is not
        // waiting for the answer.
        // (And for as long if the step was past the most a share ever had: see
        // `try_more`.)
        let most = if self.offer_proven && !self.offer_extra {
            LIMIT_TTL_MAX
        } else {
            IDLE_TTL_MAX
        };
        self.refused_ttl = match self.refused {
            Some((before, _)) if offered > before * 0.9 && offered < before * 1.1 => {
                (self.refused_ttl * 2).min(most)
            }
            // A step past the most a share ever had starts where any other step ends up:
            // the share has everything it had before it, and the link has just said no.
            _ if self.offer_extra => LIMIT_TTL_MAX,
            _ => LIMIT_TTL,
        };
        self.refused = Some((offered, now));
        self.refused_extra = self.offer_extra;
        self.retest = false;
        self.trial_wait = (self.trial_wait * 2).min(TRIAL_WAIT_MAX);
        self.streak = 0;
        self.waited = Duration::ZERO;
        self.fit(now);
        true
    }

    /// The link carries less than was being asked of it. `measured` is what it was just
    /// seen to carry, when that is known.
    pub(super) fn cut(&mut self, measured: Option<f64>, now: Instant) {
        let was = self.verified;
        let hit = measured.map_or(was, |m| m.min(was * 1.5)).max(FLOOR);
        self.ceiling(hit, now);
        self.verified = (hit.min(was) * USE).max(FLOOR);
        if was <= FLOOR * 1.25 {
            self.resting_until = Some(now + self.rest);
            self.rest = (self.rest * 2).min(REST_MAX);
        } else if self.verified > FLOOR * 2.0 {
            self.rest = REST;
        }
        if self.offer.take().is_some() {
            // The rung being tried is what the link refused: be slower to try again.
            self.trial_wait = (self.trial_wait * 2).min(TRIAL_WAIT_MAX);
        }
        self.retest = false;
        self.streak = 0;
        self.waited = Duration::ZERO;
        self.settle_until = Some(now + SETTLE + self.trip());
        self.warn_since = None;
        self.samples.clear();
        self.over = 0;
        self.flowing_late = 0;
        self.decode_over = 0;
        self.fit(now);
    }

    /// Read the voice, and decide whether to hold, to cut, or to let go.
    ///
    /// The voice arriving late means a queue somewhere on the path. It does not say
    /// whose, and it does not say for how long. Three things look alike at the moment
    /// they are first seen, and want three different answers:
    ///
    /// * **Our own queue**: more is being sent than the link carries. Sending less
    ///   cures it, and nothing else will.
    /// * **The path's own lateness**: jitter, a route that just got longer, someone
    ///   else's traffic. Sending less buys nothing — the lateness stays and the picture
    ///   is worse.
    /// * **A stall**: the path stopped for a moment (a Wi-Fi scan, a burst of retries,
    ///   the far end's own loop held up) and started again. Nothing needs curing: it is
    ///   already over, and everything held up arrives at once.
    ///
    /// So the first answer to all three is the same, and costs nothing that lasts:
    /// **hold** — send nothing new, and watch. What the voice does next tells them
    /// apart. Back on time within a listening window: a stall, and the hold ends there
    /// with the rate untouched. Still late after one, with video of ours out there to
    /// account for it: a queue, and the rate is **cut** — once, by one step, or to what
    /// the link is then *measured* to carry if that is less (see [`Sample`] for what
    /// counts as a measurement). Still late once nothing of ours has been on the path
    /// for a while: the path's own, so any cut is undone and that much lateness is
    /// expected from then on ([`Path::quiet`]).
    ///
    /// One case skips the wait: voice that keeps *arriving*, late, report after report.
    /// A path that had stopped delivers nothing; one that delivers late has a queue in
    /// it already.
    pub(super) fn judge(&mut self, now: Instant) {
        let late = self
            .late
            .filter(|(_, at)| now.saturating_duration_since(*at) < STALE)
            .map(|(late, _)| late);
        let (low, high) = (self.low(), self.high());

        // Reports arrive and say the voice does not: the uplink is not moving at all.
        let starved = self.stuck > VOICE_GAP
            && self
                .last_report
                .is_some_and(|at| now.saturating_duration_since(at) < STALE);
        let over = late.is_some_and(|late| (late > high && self.over >= 2) || late > high * 5 / 2);
        // The same, of frames missing right now — by the far end's own account of how
        // long it has been without one: no second opinion needed to *hold*.
        let missing = late.is_some() && self.overdue > high;
        let over_by_arrival = over && self.flowing_late > 0;
        // Neither on time nor late enough to act on, for a second: a queue that would
        // sit there for good, and outlive the window its baseline is measured over.
        let lingering = match late {
            Some(late) if late > low && !over => {
                let since = *self.warn_since.get_or_insert(now);
                now.saturating_duration_since(since) >= Duration::from_millis(1000)
            }
            _ => {
                self.warn_since = None;
                false
            }
        };

        if self.draining.is_none() {
            let before = (self.verified, self.limit, self.limit_ttl);
            // A queue is made of what was put in it. Lateness well beyond what our own
            // video on the path could account for — even at half the rate believed —
            // did not come from us, or not all of it: a route that just got longer, a
            // burst of someone else's traffic. That is listened to, and nothing is cut
            // for it.
            let ours = late
                .is_none_or(|late| late as f64 <= 2.0 * self.depth().as_secs_f64() * 1000.0 + 60.0);
            let trial = self.offer.is_some();
            let mut cut = false;
            let mut measured_at_cut = false;
            if self.decode_over >= 2 && self.settled(now) {
                let measured = self.measured(now);
                self.cut(measured, now);
                cut = true;
            } else if (over || missing) && self.settled(now) {
                // Arriving late, twice running, with nothing on trial to blame it on —
                // and for the second time in as long as a trial is given to fail in:
                // the last hold ended with the voice back on time and the rate as it
                // was, and here it is late again. That is a rate the link does not
                // carry, whatever the first time looked like. Anything else waits to be
                // seen through.
                let again = self
                    .passed_at
                    .is_some_and(|at| now.saturating_duration_since(at) < TRIAL + self.trip());
                if ours && over && self.flowing_late >= 2 && !trial && again {
                    let measured = self.measured(now);
                    measured_at_cut = measured.is_some();
                    self.cut(measured, now);
                    cut = true;
                }
            } else if lingering && self.settled(now) {
                self.verified = (self.verified * 0.93).max(FLOOR);
                self.settle_until = Some(now + SETTLE + self.trip());
                self.warn_since = None;
                self.waited = Duration::ZERO;
            } else if !starved {
                return;
            }
            // Whatever was on trial has had its answer — unless this is the voice gone
            // *missing* out of a clear sky: on time in every report that had any of
            // it, and then not there. A trial that is too much for the link does not
            // look like that; the voice comes later and later first. That is the path
            // stopping under the trial, not the trial. It is left standing, and
            // starts again when the path comes back (or is refused with the cut, if
            // it does not).
            //
            // Once. On a link with next to nothing to spare, the trial's own first
            // burst is enough to make the voice wait its turn for longer than a report
            // is apart — missing, out of a clear sky — and it comes back as soon as
            // the hold stops the burst. Left standing every time, that trial is never
            // refused and never over: a hold every second and a half for as long as
            // the share lasts.
            if !(missing && self.arriving_late == 0 && !over_by_arrival && self.stood == 0) {
                self.refuse(now);
            } else if self.offer.is_some() {
                self.stood += 1;
            }
            self.draining = Some(Drain {
                before,
                silent_since: None,
                worst: 0,
                window: None,
                dead: false,
                cut,
                measured: cut && measured_at_cut,
                ours,
                trial,
                proven: trial && self.offer_proven,
                late_since: self.arrived_late.filter(|at| *at > high).map(|_| now),
                late_last: self.arrived_late.unwrap_or(0),
                on_time_since: None,
                began_late: self.arriving_late >= 2 || over_by_arrival,
            });
            return;
        }

        // ── Holding. ──
        let on_path = self.on_path();
        let trip = self.trip();
        let measured = self.measured(now);
        let rungs = self.rungs();
        let Some(drain) = self.draining.as_mut() else {
            return;
        };
        // How long has the voice been *arriving* late? Arriving: voice that is merely
        // missing says the path has stopped, for a moment or for good, and a stop of
        // whatever length is not a queue — it ends, and everything held up arrives at
        // once. Only frames that come through, late, are behind one. (No fresh report,
        // or one with no voice in it: neither late nor not.)
        match self.arrived_late.filter(|_| late.is_some()) {
            // Late, but less so than a moment ago: a backlog that is clearing — which
            // is what a stall leaves behind, on a link with little to spare over what
            // it was carrying. Not a queue that is being fed; the clock starts again.
            Some(arrived) if arrived > high && arrived + 30 < drain.late_last => {
                drain.late_since = Some(now);
                drain.late_last = arrived;
            }
            Some(arrived) if arrived > high => {
                drain.late_since.get_or_insert(now);
                drain.late_last = arrived;
            }
            Some(arrived) => {
                drain.late_since = None;
                drain.late_last = arrived;
            }
            None => {}
        }
        // Late for a whole listening window, and counting: not a stall. Ours to cure,
        // if it was ours to cause — and if the cause is not already known: a trial
        // that was running has been withdrawn, and the rate from before it had the
        // voice on time for as long as it took to earn the trial. (*If it was in use.*
        // On a screen that is not moving, the rate "from before" is a number nothing
        // has sent in a long while; the trial that just failed is then the first the
        // link has been asked in all that time, and what it says is believed.) (Nor is that rate
        // cut on a measurement taken as the trial's queue drains: the voice is
        // catching up through the same link, at more than its own rate, and what is
        // left for video while it does reads a little under what the link gives video
        // the rest of the time — enough, on a link that is mostly voice, to put a rung
        // that was running clean on the wrong side of the figure.)
        let lasting = !drain.proven
            && drain
                .late_since
                .is_some_and(|since| now.saturating_duration_since(since) >= LISTEN);
        // Or no waiting needed: the link has been *measured*, through the queue, to
        // carry less than is being asked of it. That is not a guess about what the
        // lateness means, and holds whatever began this.
        //
        // Less than is being *asked* — the rungs in force — and not merely less than
        // the rate believed: a rung is earned by a trial that sends the rung, and the
        // rate it is then given is that and a margin (see `USE`), so a link measured
        // at more than the rungs ask is one that carries them. That costs nothing but
        // the margin: the rate is brought down to what was measured, never to under
        // what those rungs need.
        let asked = rungs.min(self.verified);
        let shown = !drain.proven && measured.is_some_and(|measured| measured < asked);
        if (lasting || shown) && drain.ours && !drain.cut {
            drain.cut = true;
            drain.measured = measured.is_some();
            self.cut(measured, now);
            return;
        }
        if let Some(measured) = measured.filter(|_| drain.ours && !drain.cut) {
            let keeps = (rungs / USE * 1.02).max(measured);
            if keeps < self.verified {
                self.verified = keeps;
                self.ceiling(keeps, now);
                self.fit(now);
                return;
            }
        }
        if on_path || starved {
            // Still ours out there (or nothing moving at all): keep waiting.
            drain.silent_since = None;
            drain.worst = 0;
            drain.window = None;
            drain.on_time_since = None;
            return;
        }
        if !drain.cut && drain.silent_since.is_none() && late.is_some_and(|late| late <= low) {
            // The last of ours has arrived, nothing was cut, and the voice is on time
            // already: a stall that has passed, or a trial that has been withdrawn.
            // There is nothing further to learn by staying silent. (Still late at this
            // point is another matter — that is lateness with nothing of ours in the
            // way, and is listened to in full, below.)
            self.draining = None;
            self.warn_since = None;
            self.over = 0;
            self.flowing_late = 0;
            self.passed_at = Some(now);
            return;
        }
        // (From here on the share's own sound is silent too — see
        // [`Path::shed_audio`]: it is the one other thing of ours on the path, and
        // what the voice does with *nothing* of ours in its way is the question.)
        // Our last cell has arrived — but the voice that queued behind it has not
        // necessarily: that backlog drains at whatever the link has to spare over the
        // voice's own rate, and until it has, the voice is late *because of us*. Wait
        // that out (plus a trip, for the news to get back) before listening.
        let (since, flush) = *drain.silent_since.get_or_insert_with(|| {
            let backlog = late.unwrap_or(0).max(0) as f64 / 1000.0;
            let spare = self.verified.max(FLOOR);
            let flush = Duration::from_secs_f64((backlog * VOICE_RATE / spare * 1.3).min(10.0));
            (now, flush + trip + Duration::from_millis(60))
        });
        let silent = now.saturating_duration_since(since);
        // That wait is an estimate, and a generous one. The voice on time for a whole
        // listening window, with nothing of ours in the way, is the thing itself: the
        // backlog has gone, however long was allowed for it. Only this way round — a
        // voice still late before the estimate is up proves nothing, and is waited out.
        let cleared = match late {
            Some(late) if late <= low => {
                let since = *drain.on_time_since.get_or_insert(now);
                now.saturating_duration_since(since) >= LISTEN
            }
            Some(_) => {
                drain.on_time_since = None;
                false
            }
            // No fresh report: neither on time nor not.
            None => false,
        };
        if silent < flush && !cleared {
            return;
        }
        let Some(late) = late else {
            return;
        };
        if cleared && drain.window.is_none() {
            // The window just listened through, started when it did.
            drain.window = drain.on_time_since.map(|since| (since, late));
        }
        let (opened, first) = *drain.window.get_or_insert((now, late));
        drain.worst = drain.worst.max(late);
        // The later the voice, the longer the listen: a backlog on a link with little
        // to spare clears slowly, and over a short window slowly looks like not at all.
        let listen = LISTEN.max(Duration::from_millis((first.max(0) as u64 * 2).min(3000)));
        if now.saturating_duration_since(opened) < listen {
            return;
        }
        if late + 30 < first {
            // Getting better as we listen: something is still clearing. Listen again
            // from here.
            drain.window = Some((now, late));
            drain.worst = late;
            return;
        }
        let (worst, before, dead) = (drain.worst, drain.before, drain.dead);
        let (cut, trial, by_measure) = (drain.cut, drain.trial, drain.measured);
        let began_late = drain.began_late;
        // (Not getting better, or the listen would have started again; so steady,
        // unless it has got worse the whole way through and is at its worst now.)
        let steady = !(late > first.saturating_add(30) && late >= worst);
        // Ours, if going silent made it go away. Anything less is the path being late
        // by itself — in part at least, and the part is now known.
        let ours = worst <= low;
        self.draining = None;
        self.warn_since = None;
        self.over = 0;
        self.flowing_late = 0;
        if !ours || dead {
            // ... so whatever was cut, was cut for something sending less cannot cure.
            (self.verified, self.limit, self.limit_ttl) = before;
        } else if cut && !trial && !by_measure {
            // A ceiling met out of the blue, at a rate that had been fine, and with no
            // measurement behind the cut — a step down for want of one: believed, but
            // not for long without being tried. See [`Path::try_more`]. (A link that
            // was *measured* at less is believed for its while like any other.)
            self.retest = true;
        } else if !cut {
            // Nothing of the picture's was cut, and silence cured it — silence that
            // included the share's own sound. Once is a stall being waited out. Twice
            // in as many trials' time is the sound itself being what the link has no
            // room for: with a screen that hardly moves, the video was never the
            // weight. It stays off for a while, and for longer each time that turns
            // out not to have been long enough.
            //
            // Twice, of holds that began with the voice *arriving* late: a queue. A
            // path that merely stops for a moment every few seconds ends a hold just
            // the same, as often as it stops, and is not short of room for anything
            // (counted, as they once were, those cost a share on Wi-Fi that scans
            // its sound for most of the call).
            if began_late {
                if self
                    .sound_passed_at
                    .is_some_and(|at| now.saturating_duration_since(at) < TRIAL * 3)
                {
                    self.audio_rest_until = Some(now + self.audio_rest);
                    self.audio_rest = (self.audio_rest * 2).min(REST_MAX);
                }
                self.sound_passed_at = Some(now);
            }
            self.passed_at = Some(now);
        }
        // Lateness that is still *growing* with nothing of ours in the way is neither a
        // habit of the path's nor a new measure of it: it is a link that cannot carry
        // even the voice (or is being filled by someone else). That is a thing to keep
        // out of the way of for as long as it lasts — not one to call normal. (Called
        // normal, as it once was, it raised what counts as "on time" by whatever the
        // voice had got to, for minutes after the link was itself again, and every
        // queue smaller than that went unseen.)
        if !ours && !dead && steady {
            if (worst as f64) <= QUIET_MAX {
                // Steadily late with nothing of ours in the way: the path's own.
                self.quiet = self.quiet.max(worst as f64);
            } else {
                // Later than any allowance stretches to, and *steadily* so with nothing
                // of ours in the way. No habit of the path's — the measure itself has
                // moved: a route that got very much longer, or our own cadence having
                // shifted under it. Start the measure again from here; holding and
                // listening over and over would find the same thing each time, for as
                // long as the old baseline is remembered.
                self.rebase();
            }
        }
        self.fit(now);
    }
}
