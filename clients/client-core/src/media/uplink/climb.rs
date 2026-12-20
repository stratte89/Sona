//! The way up: trying for more than has been shown to arrive, and which rung and width
//! follow from the rate.

use std::time::{Duration, Instant};

use super::*;

/// How much more than the verified rate is tried at once when the rate is under what
/// the lowest rungs need: about one rung of the ladder, as everywhere else on it.
const STEP: f64 = 1.4;

impl Path {
    /// What the rungs in force ask of the link between them, bits per second.
    pub(super) fn rungs(&self) -> f64 {
        self.tracks
            .iter()
            .filter(|t| t.on)
            .map(|t| t.ladder[t.rung].bitrate as f64)
            .sum()
    }

    /// What a track's frames should be padded up to while a rung is on trial, bits per
    /// second; 0 = leave them as they are (nothing is on trial).
    ///
    /// A trial is of the link carrying a rung, so the rung has to be sent — and a screen
    /// that is not moving sends next to nothing at any rung. Left at that, nothing is
    /// ever tried on a still screen: it keeps the size and frame rate it happened to
    /// open at or was last cut to, on any link, until something moves for long enough
    /// to climb. So for as long as a trial runs, the caller brings each frame up to
    /// what the rung on trial would send (`super::super::pad`), and the trial tests
    /// that rate whatever is on the screen.
    pub fn padding(&self, slot: usize) -> u32 {
        let Some((offered, _)) = self.offer.filter(|_| self.steered) else {
            return 0;
        };
        let track = &self.tracks[slot];
        let rungs = self.rungs();
        if !track.on || rungs <= 0.0 || self.draining.is_some() {
            return 0;
        }
        // The rungs the trial put in force — or, under the bottom of the ladder, as
        // much of them as is being offered.
        let whole = rungs.min(offered);
        (whole * track.ladder[track.rung].bitrate as f64 / rungs) as u32
    }

    /// Has video been leaving at all, lately? (A track that is on and has not produced
    /// a frame yet has nothing to try anything with.)
    fn sending(&self, now: Instant) -> bool {
        self.sent
            .iter()
            .any(|(at, ..)| now.saturating_duration_since(*at) <= RECENT)
    }

    /// Is what is allowed actually being sent? A trial that was not, proved nothing.
    fn in_use(&self, now: Instant) -> bool {
        let rungs = self.rungs();
        // Under the bottom of the ladder it is the pacer, not the content, that limits
        // what leaves: all the pace allows is all there is to use.
        let allowed = rungs.min(self.pace(now) as f64 / REACH);
        let sent: u64 = self
            .sent
            .iter()
            .filter(|(at, ..)| now.saturating_duration_since(*at) <= RECENT)
            .map(|(_, bytes, _)| *bytes as u64)
            .sum();
        allowed > 0.0 && sent as f64 * 8.0 / RECENT.as_secs_f64() >= allowed * IN_USE
    }

    /// Try for more, when the voice has been on time for long enough at this rate — and
    /// take it for good if the voice stays on time while it is used.
    ///
    /// Capacity samples only ever show what the traffic happened to ask of the link,
    /// and frames at a low rung are too small to ask much. So a link that has recovered
    /// looks, from down here, exactly like one that has not; the only way to find out
    /// is to send more and watch the voice. One step at a time, with a wait that
    /// doubles each time the answer is no.
    ///
    /// Two things make that a way back from *anywhere*, which is the point of it:
    ///
    /// * **There is always a next step.** On the ladder it is the next rung. Under it —
    ///   a rate so low that even the bottom rungs are more than it allows, where the
    ///   pacer and the gate are all that shape the video — it is [`STEP`] more of the
    ///   same, until the bottom rungs are paid for. And what is on trial is allowed to
    ///   leave ([`Path::pace`] follows the offer), so a trial at any rate can pass.
    /// * **A ceiling is only as good as its evidence.** One found by a trial is
    ///   believed for its while: it was asked a question and said no. One met out of
    ///   the blue — at a rate that had been fine for as long as anyone was looking — is
    ///   as likely to be a moment's trouble as a new fact about the link, and is tried
    ///   against once, at once, by one step. If the voice stays on time above it, it
    ///   was not a ceiling, and is forgotten: the link is then climbed as one that has
    ///   never shown one, a step every second or so, until it does.
    pub(super) fn try_more(&mut self, now: Instant) {
        // Only while the voice is on time, and counting only that time.
        if !self.clean(now) {
            self.waiting_at = None;
            if self.draining.is_some() || self.silent(now) {
                // A trial left standing through a hold (the path stopped under it) or
                // through a silence starts again when that is over: none of that time
                // was the link being tried.
                if let Some((_, started)) = self.offer.as_mut() {
                    *started = now;
                }
            }
            return;
        }
        // (A tick that comes late — the whole loop held up — is not time watched.)
        let step = self
            .waiting_at
            .map_or(Duration::ZERO, |at| now.saturating_duration_since(at))
            .min(Duration::from_millis(100));
        self.waited += step;
        self.waiting_at = Some(now);
        // Nothing is known against this link: no ceiling in this call, or none left
        // standing.
        let quick = self.limit.is_none() || self.retest;
        // Every trial that succeeds makes the next one quicker: a link that has taken
        // three rungs without complaint has evidently come back, and should not be
        // climbed at the pace of one that might not have.
        let hurry = 1u32 << self.streak.min(4);
        if let Some((offered, started)) = self.offer {
            let held = now.saturating_duration_since(started);
            // ... plus a round trip: what is tried takes half of one to arrive, and
            // what the far end makes of it the other half to come back. On a long path
            // a trial judged without it has passed before the answer could be here.
            //
            // Only the *waits* get shorter as trials succeed, never the trials: a link
            // just short of what is being tried fills slowly — a few milliseconds of
            // lateness a second, seen here a round trip after the fact — and a trial
            // cut short passes it. (A link that has never shown a ceiling at all is
            // the exception. There a trial that passes too easily costs one late
            // moment and finds the ceiling by it, which is what the opening of a share
            // is for; and a share that took three times as long to reach full size on
            // a good link would pay for that caution on every call.)
            let needed = self.trip()
                + if self.met_ceiling {
                    TRIAL
                } else {
                    TRIAL_OPENING
                };
            // And what passes it is not the voice being on time at the moment its time
            // is up. A link filling slowly under a trial has the voice a little later
            // with every report and still short of "late" when the trial ends — and
            // between two large frames, for a moment, shorter still. What a queue
            // cannot do is leave the *least* lateness where it was: it is in front of
            // every frame. So over the second half of the trial the voice must at some
            // point have been as early as it ever is. (A path that jitters passes
            // that; held to "on time throughout" it never could, and was refused more
            // for being jittery than for being full.)
            let settled = self
                .floor(needed / 2, now)
                .is_some_and(|floor| floor <= LATE_LOW / 2);
            if held >= needed && settled && self.in_use(now) {
                self.verified = self.verified.max(offered).min(CEILING);
                self.offer = None;
                self.retest = false;
                if self.refused.is_some_and(|(rate, _)| offered > rate * 0.9) {
                    // What was refused has now been carried: that was then.
                    self.refused = None;
                    self.refused_extra = false;
                    self.refused_ttl = LIMIT_TTL;
                }
                self.trial_wait = TRIAL_WAIT;
                self.unused_wait = UNUSED_WAIT;
                self.audio_rest = REST;
                self.streak = self.streak.saturating_add(1);
                self.waited = Duration::ZERO;
                if self.limit.is_some_and(|(limit, _)| offered * USE > limit) {
                    // More than that has now crossed with the voice on time (what a
                    // trial actually sends is the rung it is of, not the whole of the
                    // rate that rung is given): not a ceiling.
                    self.limit = None;
                    self.limit_ttl = LIMIT_TTL;
                }
            } else if held >= needed * 4 {
                if self.in_use(now) {
                    // Tried in full, four times over, and the voice never once came
                    // all the way back: a queue too small to call late, and there
                    // for as long as this is. That is a no.
                    self.refuse(now);
                } else {
                    // Nothing was sent under it: nothing was shown either way. And
                    // nothing would be by asking again at once — a source that hands
                    // over too few frames to carry the rung does not start handing
                    // over more, and a trial begun again every time the last one runs
                    // out is filler sent without end for a question that cannot be
                    // answered. Later, and later still each time.
                    self.offer = None;
                    self.waited = Duration::ZERO;
                    self.unused_until = Some(now + self.unused_wait);
                    self.unused_wait = (self.unused_wait * 2).min(UNUSED_WAIT_MAX);
                }
            }
            return;
        }
        let wait = if quick {
            TRIAL_WAIT_OPENING
        } else {
            (self.trial_wait / hurry).max(TRIAL_WAIT_OPENING)
        };
        if self.waited < wait
            || !self.sending(now)
            || self.unused_until.is_some_and(|until| now < until)
        {
            return;
        }
        let top = self.screen_top(now);
        let (camera, screen) = (&self.tracks[CAMERA], &self.tracks[SCREEN]);
        let camera_takes = if camera.on {
            CAMERA_LADDER[camera.rung].bitrate as f64
        } else {
            0.0
        };
        let screen_takes = if screen.on {
            SCREEN_LADDER[screen.rung].bitrate as f64
        } else {
            0.0
        };
        // What the rungs in force need. Under that, the rate itself is what is short.
        let needed = (camera_takes + screen_takes) / USE * 1.02;
        let offered = if self.verified < needed {
            needed.min(self.verified * STEP)
        } else {
            // The least budget at which some track would be given a better rung —
            // worked out the way `fit` shares a budget, or the offer would be of
            // something `fit` then declines to hand out.
            let for_screen = (screen.on && screen.rung > top)
                .then(|| camera_takes + SCREEN_LADDER[screen.rung - 1].bitrate as f64);
            let for_camera = (camera.on && camera.rung > 0).then(|| {
                let next = CAMERA_LADDER[camera.rung - 1].bitrate as f64;
                if screen.on {
                    next * 4.0 // a quarter of the budget is the camera's
                } else {
                    next
                }
            });
            let Some(budget) = [for_screen, for_camera]
                .into_iter()
                .flatten()
                .reduce(f64::min)
            else {
                return; // every track is at its best already
            };
            budget / USE * 1.02
        };
        if !self.retest
            && self
                .limit(now)
                .is_some_and(|limit| offered > limit * UNDER_LIMIT)
        {
            return; // would be asking for more than the link was just seen to carry
        }
        let in_use = self.in_use(now);
        // A step past the most a share ever had — the screen at the unsteered rung or
        // above it, where the next step is one of the rungs at thirty frames a second (or
        // the camera's, beside it) — is asked for as rarely as a still screen's: the share
        // is already at everything it had before those rungs existed, and on a link just
        // short of them each refusal is a late moment for the voice that nothing before
        // them ever cost it (measured: ten holds and four seconds of late voice in seven
        // minutes on 3.6 Mbit/s, against none kept to the rungs below).
        let extra = self.beyond_unsteered();
        // (A picture that is using what it has is waiting for the step, and asks again
        // as soon as a picture ever does — however long the same step is being left
        // alone on a still screen's account.)
        let ttl = if in_use && !extra {
            self.refused_ttl.min(LIMIT_TTL_MAX)
        } else {
            self.refused_ttl
        };
        if self.refused.is_some_and(|(rate, at)| {
            offered > rate * 0.9 && now.saturating_duration_since(at) < ttl
        }) {
            return; // would be asking for what the link refused a moment ago
        }
        if offered > self.verified {
            self.offer_proven = in_use;
            self.offer_extra = extra;
            self.offer = Some((offered, now));
            self.stood = 0;
        }
    }

    /// Is the screen at or above [`SCREEN_UNSTEERED`] — at everything a share had before
    /// there were rungs above it?
    fn beyond_unsteered(&self) -> bool {
        let screen = &self.tracks[SCREEN];
        screen.on && screen.rung <= screen.blind
    }

    /// Choose each track's rung, and the screen's width, for the verified rate.
    pub(super) fn fit(&mut self, now: Instant) {
        let offered = self.offer.map_or(0.0, |(rate, _)| rate);
        let budget = self.verified.max(offered) * USE;
        let (camera_on, screen_on) = (self.tracks[CAMERA].on, self.tracks[SCREEN].on);
        // The camera is the small one: with a screen alongside it takes a quarter, and
        // the screen what is left.
        let camera_budget = if screen_on { budget * 0.25 } else { budget };
        let camera_fit = best_rung(&CAMERA_LADDER, camera_budget);
        let camera_takes = if camera_on {
            CAMERA_LADDER[camera_fit].bitrate as f64
        } else {
            0.0
        };
        let top = self.screen_top(now);
        let screen_fit = top + best_rung(&SCREEN_LADDER[top..], (budget - camera_takes).max(0.0));
        for (slot, wanted) in [(CAMERA, camera_fit), (SCREEN, screen_fit)] {
            let track = &mut self.tracks[slot];
            if wanted >= track.rung || offered > 0.0 || self.limit.is_none() {
                // Worse, or the same — or a trial, which is the waiting done already,
                // or a link that has never yet shown a ceiling: at once.
                track.rung = wanted;
                track.fits_since = None;
            } else if now.saturating_duration_since(*track.fits_since.get_or_insert(now))
                >= RUNG_UP_AFTER
            {
                // Better, and it has fitted for a moment — so a single generous sample
                // does not bounce the encoder.
                track.rung = wanted;
                track.fits_since = None;
            }
        }

        // ── The screen's width. Sticky in both directions: every change is a keyframe.
        let screen_budget = (budget - camera_takes).max(0.0);
        if self.quant.steers() {
            self.size_by_quantiser(now);
        } else {
            self.size_by_rung(screen_budget, screen_fit, now);
        }

        let resting = self.audio_rest_until.is_some_and(|until| now < until);
        self.audio_shed = resting
            || if self.audio_shed {
                self.verified < AUDIO_BACK_ABOVE
            } else {
                self.verified < AUDIO_SHED_BELOW
            };
    }

    /// The best of the screen's rungs that is its to have: the top of the ladder for a
    /// source that keeps up with it, [`SCREEN_UNSTEERED`] for any other (see `source`).
    fn screen_top(&mut self, now: Instant) -> usize {
        if self.source.fast(now) {
            0
        } else {
            self.tracks[SCREEN].blind
        }
    }

    /// The width the link's rung allows: how the screen is sized when its encoder's
    /// quantiser cannot be read. (The rule from before there was a quantiser to read,
    /// unchanged.)
    fn size_by_rung(&mut self, screen_budget: f64, screen_fit: usize, now: Instant) {
        // A size the ladder would give a rung better than this one is still a size
        // worth having at this one: a share is mostly not moving, and what does not
        // move is drawn sharp at any bitrate. The size is limited by what its keyframe
        // costs (below), not by the rung.
        let roomy = best_rung(&SCREEN_LADDER, screen_budget * 1.4);
        let wanted = SCREEN_LADDER[roomy.min(screen_fit)].width;
        // Giving a size up takes more than no longer earning it: a keyframe to go down,
        // and — the rate being a little over the line one minute and a little under it
        // the next — another to come back. Only when the rate is well short of it.
        let keep =
            SCREEN_LADDER[best_rung(&SCREEN_LADDER, screen_budget * 2.0).min(screen_fit)].width;
        if wanted < self.width && keep >= self.width {
            self.narrower_since = None;
            self.wider_since = None;
        } else if wanted < self.width {
            self.wider_since = None;
            let since = *self.narrower_since.get_or_insert(now);
            if now.saturating_duration_since(since) >= WIDTH_DOWN_AFTER {
                self.resize(wanted, now);
            }
        } else {
            self.narrower_since = None;
            if wanted > self.width {
                // What would the keyframe at the new size cost, at the rate the link
                // is known to carry? Scaled from the last one this share produced.
                let cost = self.key_cost(wanted);
                let since = *self.wider_since.get_or_insert(now);
                if cost <= KEY_CHEAP || (cost <= KEY_AFFORDABLE && self.rested(since, now)) {
                    self.resize(wanted, now);
                }
            } else {
                self.wider_since = None;
            }
        }
        self.why = if self.width >= SIZES[0] {
            Why::Full
        } else {
            Why::Link
        };
    }

    /// The width the picture needs, as its encoder's quantiser shows it (see `quant`),
    /// within what the link can afford a keyframe of.
    ///
    /// * **Smaller**, one size, when the quantiser has sat at [`QP_DROWNING`] or over
    ///   for [`DROWNING_FOR`] of frames sent: fewer pixels, each of them better.
    /// * **Smaller** to a size whose keyframe the link can afford, when the one at this
    ///   size has cost twice [`KEY_AFFORDABLE`] for [`WIDTH_DOWN_AFTER`]: whatever is on
    ///   the screen, a keyframe is what the far end asks for when it loses its place,
    ///   and on a link that has shrunk this far that would be seconds of it.
    /// * **Larger**, to the largest size at which the quantiser is predicted at or under
    ///   [`QP_ROOMY`] *and* whose keyframe the link can afford — with the same waits as
    ///   the rung's width had, and the same exception for a keyframe that costs next to
    ///   nothing, except that it too waits out the hold since the last change. A screen
    ///   that is not moving is at the floor quantiser at any size, and so is held small
    ///   only by the link; one in fast motion is held small by its encoder even on a
    ///   link that would carry the keyframe. Not while the link is held or resting, nor
    ///   within [`WIDTH_HOLD`] of being made smaller for drowning.
    ///
    /// The gap between the two thresholds is about one size's worth of quantiser, so a
    /// size left for drowning does not look roomy from the size below, nor the reverse;
    /// and every change waits out the same hold as any other, so a picture that changes
    /// between still and moving changes size no more often than that.
    fn size_by_quantiser(&mut self, now: Instant) {
        // What the frames are actually encoded at: a smaller source, or the machine's own
        // limit, can keep them under the width this allows.
        let coded = self.quant.width().unwrap_or(self.width);
        // A size is held for [`WIDTH_HOLD`] before the quantiser may take it down — even
        // in a share's opening seconds, when the link's own climb waits less: the size
        // was entered on the quantiser's word, and a picture that has just started
        // moving may as well have just stopped.
        let held = self
            .width_changed
            .is_some_and(|at| now.saturating_duration_since(at) < WIDTH_HOLD);
        let below = |w: u32| SIZES.iter().copied().find(|s| *s < w);

        if self.quant.drowning() && !held {
            if let Some(smaller) = below(coded) {
                self.resize(smaller, now);
                self.drowned_at = Some(now);
                self.why = Why::Encoder;
                return;
            }
        }

        // The link: a keyframe at this size is far beyond what it carries.
        if below(coded).is_some() && self.key_cost(coded) > KEY_AFFORDABLE * 2.0 {
            self.wider_since = None;
            let since = *self.narrower_since.get_or_insert(now);
            if now.saturating_duration_since(since) >= WIDTH_DOWN_AFTER {
                let affordable = SIZES
                    .iter()
                    .copied()
                    .filter(|s| *s < coded)
                    .find(|s| self.key_cost(*s) <= KEY_AFFORDABLE);
                self.resize(affordable.unwrap_or(SIZES[SIZES.len() - 1]), now);
                self.narrower_since = None;
            }
            self.why = Why::Link;
            return;
        }
        self.narrower_since = None;

        if self.width >= SIZES[0] || coded < self.width {
            // Full size — or a source (or a machine) that does not fill what is allowed.
            self.wider_since = None;
            self.why = Why::Full;
            return;
        }
        let resting = self.resting_until.is_some_and(|until| now < until);
        if self.draining.is_some() || resting {
            // Not while the link is in trouble: a keyframe is the last thing it needs.
            self.wider_since = None;
            self.why = Why::Link;
            return;
        }
        if self
            .drowned_at
            .is_some_and(|at| now.saturating_duration_since(at) < WIDTH_HOLD)
        {
            // Just made smaller for drowning: not straight back, however cheap the
            // keyframe — a picture that stops and starts would pay one each time.
            self.wider_since = None;
            self.why = Why::Encoder;
            return;
        }
        let Some(_) = self.quant.ready() else {
            self.wider_since = None;
            self.why = Why::Measuring;
            return;
        };
        let roomy = |s: u32| self.quant.predict(s).is_some_and(|qp| qp <= QP_ROOMY);
        let larger = || SIZES.iter().copied().filter(|s| *s > self.width);
        let Some(next) = larger().find(|s| roomy(*s) && self.key_cost(*s) <= KEY_AFFORDABLE) else {
            self.wider_since = None;
            self.why = if larger().any(roomy) {
                Why::Link
            } else {
                Why::Encoder
            };
            return;
        };
        // A keyframe that costs next to nothing need not wait to be sure the picture
        // stays roomy — but it does wait out the hold since the last change, as every
        // change of size here does: a picture that stops and starts, or one that steps
        // up a size and then finds the next one cheap too, would otherwise change size
        // every few seconds.
        let since = *self.wider_since.get_or_insert(now);
        let cheap = self.key_cost(next) <= KEY_CHEAP && self.held_long_enough(now);
        if cheap || self.rested(since, now) {
            self.resize(next, now);
        } else {
            self.why = Why::Waiting;
        }
    }

    /// What a keyframe at `width` would cost, in seconds of the rate the link is known to
    /// carry. Scaled from the last one this share produced.
    fn key_cost(&self, width: u32) -> f64 {
        let key = match self.key_seen {
            Some((seen, bytes)) if seen > 0 => {
                bytes as f64 * (width as f64 / seen as f64).powf(1.6)
            }
            _ => typical_key_bytes(width),
        };
        key * 8.0 / (self.verified * USE)
    }

    /// Has the picture been its size long enough to change it again, and a larger one
    /// been wanted since `since` for long enough to have it?
    fn rested(&self, since: Instant, now: Instant) -> bool {
        self.held_long_enough(now) && now.saturating_duration_since(since) >= self.wider_wait()
    }

    /// Has the picture been its size long enough to change it again?
    fn held_long_enough(&self, now: Instant) -> bool {
        // A link that has never shown a ceiling is still being found out, and each
        // larger keyframe is part of the finding: no need to sit on a small picture for
        // long.
        let hold = if self.limit.is_none() {
            WIDTH_UP_OPENING
        } else {
            WIDTH_HOLD
        };
        self.width_changed
            .is_none_or(|at| now.saturating_duration_since(at) >= hold)
    }

    /// How long a larger picture must have been wanted before it is had.
    fn wider_wait(&self) -> Duration {
        if self.limit.is_none() {
            WIDTH_UP_OPENING
        } else {
            WIDTH_UP_AFTER
        }
    }

    fn resize(&mut self, width: u32, now: Instant) {
        self.width = width;
        self.width_changed = Some(now);
        self.narrower_since = None;
        self.wider_since = None;
        self.quant.resized();
    }
}
