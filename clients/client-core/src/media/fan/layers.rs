//! Who is on which layer: viewers opening and counted, the evidence that one is late
//! alone, and moving viewers between the full stream and the thumbnails.

use std::time::{Duration, Instant};

use super::*;

/// How late a `Path`'s voice is now, ms (0 with no recent report).
fn late_ms(path: &Path, now: Instant) -> u64 {
    path.late(now).map_or(0, |d| d.as_millis() as u64)
}

/// Were the others about as late as this viewer — `(own, others)` at their worst through
/// a hold or an opening? Then it was a queue in front of everyone (the sharer's uplink),
/// not this viewer's link: [`Rules::evidence_late`].
pub(super) fn as_late((own, others): (u64, u64)) -> bool {
    others >= (OTHERS_LATE.as_millis() as u64).max(own / 2)
}

/// Copies of one opening thrown away that its own pace explains, past which it is judged
/// as before ([`Rules::own_pace`]): each costs every full viewer a keyframe.
const PACED_MAX: u8 = 3;

impl Viewer {
    /// It opens on the full stream (again): sent nothing until a keyframe, and what its
    /// last opening showed of its link forgotten.
    pub(super) fn begin_opening(&mut self, now: Instant) {
        self.opening = Some(now);
        self.keyless = true;
        self.open_late = (0, 0);
        self.open_held = false;
        self.paced = 0;
    }

    /// Was its opening copy thrown away for want of pace alone ([`Rules::own_pace`])? Its
    /// `Path` never held in this opening, holds no ceiling, and is not holding now: nothing
    /// pushed back — it was still climbing to the share's rate, which the share, not waiting
    /// for an opening viewer, had been sending it at all along.
    pub(super) fn own_pace(&self, rules: &Rules, now: Instant) -> bool {
        rules.own_pace
            && self.paced < PACED_MAX
            && !self.open_held
            && !self.path.holding()
            && self.path.limit(now).is_none()
    }

    pub(super) fn demote(&mut self, rules: &Rules, now: Instant) {
        self.before = Some(self.path.verified());
        self.alone = Duration::ZERO;
        self.alone_at = None;
        self.own_link = false;
        self.layer = Layer::Thumb;
        self.opening = None;
        self.keyless = true;
        self.dragging_since = None;
        self.floor_since = None;
        self.retry_at = Some(now + self.backoff);
        self.backoff = (self.backoff * 2).min(rules.retry_max);
        self.full_since = None;
        self.demoted += 1;
    }
}

impl Fan {
    /// Opening viewers that have caught up with the share — or run out of time to — are
    /// counted from now.
    pub(super) fn settle_openings(&mut self, now: Instant) {
        let rules = self.rules;
        let held: Vec<(u32, Option<Instant>)> = self
            .viewers
            .iter()
            .filter(|v| v.layer == Layer::Full && v.opening.is_none())
            .map(|v| (v.id, v.held_at))
            .collect();
        let (rung, open_max) = (self.rung, rules.open_max);
        let anyone_settled = self
            .viewers
            .iter()
            .any(|v| v.layer == Layer::Full && v.opening.is_none());
        let mut room = false;
        let opened = |v: &Viewer| v.path.steered() && !v.keyless && !v.path.holding();
        // The share's opening cohort — every viewer opening on it while none is counted —
        // and whether all of them have opened, since the first of them began.
        let cohort: Vec<(Instant, bool)> = self
            .viewers
            .iter()
            .filter(|v| v.layer == Layer::Full && !v.reopen)
            .filter_map(|v| v.opening.map(|since| (since, opened(v))))
            .collect();
        let cohort_since = cohort.iter().map(|(since, _)| *since).min();
        let cohort_ready = cohort.iter().all(|(_, opened)| *opened);
        for v in &mut self.viewers {
            let Some(since) = v.opening.filter(|_| !v.reopen) else {
                continue;
            };
            let opened = opened(v);
            let caught_up = opened
                && v.path.rung_index(SCREEN) <= rung
                && now.saturating_duration_since(since) >= OPEN_MIN;
            // (Within a rung by the end: counted, and holding the others a rung down,
            // which is tolerated of any counted viewer — see [`Rules::drag_rungs`].)
            // (Not for a viewer back from thumbnails: it was moved there for holding the
            // others down, and is put back only if it no longer would — unless nothing pushed
            // back on its link in this opening, [`Rules::own_pace`]: a `Path` without a backlog
            // to time climbs past a rung of small frames only by its trials, and ten seconds
            // a rung short of an r0 share on a healthy link was a move, seen on real app
            // instances.)
            let quiet_opening = rules.own_pace && !v.open_held && !v.path.holding();
            let near = opened
                && v.path.rung_index(SCREEN) <= rung + 1
                && (v.demoted == 0 || quiet_opening);
            let open_for = now.saturating_duration_since(since);
            // (A share that has just begun: everyone opened together and the rung is
            // all of theirs, so whoever is past its first second is counted. With
            // [`Rules::cohort`], all of them at once, once every one has opened — or this
            // one has been opening `OPEN_MIN`: see the rule.)
            let together = !anyone_settled
                && opened
                && if rules.cohort {
                    (cohort_ready
                        && cohort_since.is_some_and(|at| {
                            now.saturating_duration_since(at) >= Duration::from_secs(1)
                        }))
                        || open_for >= OPEN_MIN
                } else {
                    open_for >= Duration::from_secs(1)
                };
            if (anyone_settled && caught_up) || together {
                v.opening = None;
            } else if open_for >= open_max {
                if rules.open_fails && anyone_settled && !near {
                    // Ten seconds and still not carrying what the others carry: its
                    // link, not theirs — they have been carrying it all along. Unless
                    // they too were held up meanwhile (see `Fan::failed_opening`).
                    let shared = held
                        .iter()
                        .any(|(id, at)| *id != v.id && at.is_some_and(|at| at >= since))
                        && (!rules.evidence_late || as_late(v.open_late));
                    room |= Self::failed_opening(v, shared, &rules, now);
                } else {
                    v.opening = None;
                }
            }
        }
        self.room_owed |= room;
        // ── Viewers waiting to open again, once the uplink is calm. ──
        let calm = held
            .iter()
            .all(|(_, at)| at.is_none_or(|at| now.saturating_duration_since(at) >= CALM));
        for v in self.viewers.iter_mut().filter(|v| v.reopen) {
            if calm && v.layer == Layer::Full {
                v.path = cold(&v.path, now);
                v.reopen = false;
                v.begin_opening(now);
                self.key_owed = true;
            }
        }
    }

    /// An opening that did not succeed: the viewer's link — thumbnails — or, if the other
    /// viewers were held up while it opened, the uplink making room for one more, which
    /// their `Path`s are already doing. Then it opens again with a `Path` of its own
    /// (the one it had has learned a ceiling from the others' queue, and believes it for
    /// as long as its opening lasts), once the uplink is calm.
    ///
    /// Returns whether it is to open again for that: the uplink is short of room for it.
    pub(super) fn failed_opening(
        v: &mut Viewer,
        shared: bool,
        rules: &Rules,
        now: Instant,
    ) -> bool {
        let reopens = if rules.reopen_more {
            REOPENS_MORE
        } else {
            REOPENS
        };
        if shared && rules.evidence && v.reopened < reopens {
            v.reopen = true;
            v.reopened += 1;
            v.opening = Some(now);
            v.keyless = true;
            true
        } else {
            v.demote(rules, now);
            false
        }
    }

    /// The uplink is short of room for one more copy (a joiner's opening failed while the
    /// others held): each counted viewer's `Path` is told it has a `W/(W+1)` share of what
    /// it had ([`Path::seed`], down only), so that the share's rung makes room at once —
    /// rather than the joiner failing behind the others' rate while their `Path`s, which
    /// learned that rate with one copy fewer, cut by a step at a time. They climb again by
    /// their joint trials once it is counted, if there is room after all.
    pub(super) fn make_room(&mut self, now: Instant) {
        if !std::mem::take(&mut self.room_owed) || !self.rules.make_room {
            return;
        }
        let settled: Vec<u32> = self
            .viewers
            .iter()
            .filter(|v| v.layer == Layer::Full && v.opening.is_none())
            .map(|v| v.id)
            .collect();
        let w = settled.len() as f64;
        if w == 0.0 {
            return;
        }
        for v in self.viewers.iter_mut().filter(|v| settled.contains(&v.id)) {
            let room = v.path.verified() * w / (w + 1.0);
            v.path.seed(room, now);
        }
    }

    /// Follow each counted viewer's holds, and mark the ones nobody else's overlapped.
    pub(super) fn mark_lone(&mut self, now: Instant) {
        let rules = self.rules;
        let counted = self.counted_ids();
        let late_too = self.rules.evidence_late;
        for v in &mut self.viewers {
            if counted.contains(&v.id) && v.path.holding() {
                v.held_at = Some(now);
            }
        }
        let held: Vec<(u32, Option<Instant>)> = self
            .viewers
            .iter()
            .filter(|v| counted.contains(&v.id))
            .map(|v| (v.id, v.held_at))
            .collect();
        // How late each counted viewer's voice is now, ms: what the others' is beside a
        // viewer's own, through its holds and its opening ([`Rules::evidence_late`]).
        let lates: Vec<(u32, u64)> = self
            .viewers
            .iter()
            .filter(|v| counted.contains(&v.id))
            .map(|v| (v.id, late_ms(&v.path, now)))
            .collect();
        for v in self.viewers.iter_mut().filter(|v| v.layer == Layer::Full) {
            let own = late_ms(&v.path, now);
            let others = lates
                .iter()
                .filter(|(id, _)| *id != v.id)
                .map(|(_, l)| *l)
                .max()
                .unwrap_or(0);
            if v.hold.is_some() {
                v.hold_late = (v.hold_late.0.max(own), v.hold_late.1.max(others));
            }
            if v.opening.is_some() {
                v.open_late = (v.open_late.0.max(own), v.open_late.1.max(others));
                // (Its link, or the uplink, pushed back while it opened: see `own_pace`.)
                v.open_held |= !v.reopen && v.path.holding();
            }
        }
        for v in &mut self.viewers {
            if !counted.contains(&v.id) {
                v.hold = None;
                continue;
            }
            let holding = v.path.holding();
            // (A refused trial is over by the time the hold it began is seen: it was
            // trying a moment ago.)
            let tried = v
                .tried_at
                .is_some_and(|at| now.saturating_duration_since(at) <= TRIED_WITHIN);
            if v.path.trying() {
                v.tried_at = Some(now);
            }
            match v.hold {
                None if holding => {
                    v.hold = Some((now, None));
                    v.shared = false;
                    v.hold_trial = tried;
                    v.hold_late = (0, 0);
                }
                Some((began, None)) if !holding => v.hold = Some((began, Some(now))),
                Some((_, Some(_))) if holding => {
                    v.hold = Some((now, None));
                    v.shared = false;
                    v.hold_trial = tried;
                    v.hold_late = (0, 0);
                }
                _ => {}
            }
            let Some((began, ended)) = v.hold else {
                continue;
            };
            let since = began.checked_sub(SHARED_WITHIN).unwrap_or(began);
            if held
                .iter()
                .any(|(id, at)| *id != v.id && at.is_some_and(|at| at >= since))
            {
                v.shared = true;
            }
            if late_too && as_late(v.hold_late) {
                v.shared = true;
            }
            // (A hold of its own that has lasted: its link, trial or not — see
            // [`Rules::lone_long`].)
            if rules.lone_long
                && ended.is_none()
                && !v.shared
                && now.saturating_duration_since(began) >= LONE_LONG
            {
                v.lone_at = Some(now);
            }
            if let Some(ended) = ended {
                if now.saturating_duration_since(ended) >= SHARED_WITHIN {
                    if !v.shared && v.hold_trial {
                        v.lone_at = Some(ended);
                    }
                    v.hold = None;
                }
            }
        }
    }

    /// Who is holding the rest down, and who has had too little for too long: moved to
    /// the thumbnail layer. Who has waited out a move: back on the full layer.
    pub(super) fn demote_and_retry(&mut self, now: Instant) {
        let counted = self.counted_ids();
        let rules = self.rules;
        let fair = self.fair_index();
        let rungs: Vec<(u32, usize, bool)> = self
            .viewers
            .iter()
            .filter(|v| counted.contains(&v.id))
            .map(|v| {
                let under = v.path.steered() && v.path.verified() < floor_rate();
                (v.id, v.path.rung_index(SCREEN), under)
            })
            .collect();
        // Counted viewers holding now ([`Rules::alone_often`]).
        let holding: Vec<u32> = self
            .viewers
            .iter()
            .filter(|v| counted.contains(&v.id) && v.path.holding())
            .map(|v| v.id)
            .collect();
        // Every counted viewer under the floor together: not any one viewer's link — and,
        // with [`Rules::starve_evidence`], the uplink shown not to carry the bottom rung for
        // them all (`collapse`), not merely their `Path`s not yet having climbed to it.
        let all_under = rungs.len() >= 2 && rungs.iter().all(|(_, _, under)| *under);
        let shown = !rules.starve_evidence || self.uplink.confirmed;
        if all_under && shown {
            self.starved_since.get_or_insert(now);
        } else {
            self.starved_since = None;
        }
        if rungs.len() >= 2 && rungs.iter().all(|(_, _, under)| !*under) {
            self.carried_at = Some(now);
        }
        // A share that carried the bottom rung to every viewer a moment ago and now cannot
        // is in a dip of the uplink, which passes — given [`DIP_GRACE`] to before the full
        // stream is refused to all ([`Rules::starve_patient`]). (On evidence, a dip has
        // been told from a link that cannot already: the bottom rung was tried after it.)
        let dipped = rules.starve_patient
            && !rules.starve_evidence
            && self
                .starved_since
                .zip(self.carried_at)
                .is_some_and(|(since, carried)| {
                    since.saturating_duration_since(carried) < DIP_GRACE
                });
        let starve_after = if dipped {
            DIP_GRACE
        } else if rules.starve_evidence {
            Duration::ZERO
        } else {
            rules.floor_for
        };
        let rung = self.rung;
        let mut opening = self
            .viewers
            .iter()
            .any(|v| v.layer == Layer::Full && v.opening.is_some());
        let starved = rules.starve
            && self
                .starved_since
                .is_some_and(|since| now.saturating_duration_since(since) >= starve_after);
        if starved {
            // The sharer's uplink cannot carry the bottom rung to this many viewers.
            // Nobody is held down by anybody: the full stream is refused to all.
            for v in self.viewers.iter_mut().filter(|v| v.layer == Layer::Full) {
                v.demote(&rules, now);
            }
            self.starved_since = None;
            self.refused = Some((self.viewers.len() + self.gone.len(), now));
            self.uplink_spent();
            self.uplink.refusals += 1;
            return;
        }
        if let Some((_, at)) = self.refused {
            // On evidence, tried again as a slow viewer is: after `retry_after`, doubling
            // with each refusal — the evidence may be gone (seen on real app instances:
            // eight minutes of silence for a share refused in its first seconds).
            let refuse_for = if rules.starve_evidence {
                let n = self.uplink.refusals.saturating_sub(1).min(8);
                (rules.retry_after * (1u32 << n)).min(rules.retry_max)
            } else {
                rules.retry_max
            };
            if !self.refusing() || now.saturating_duration_since(at) >= refuse_for {
                self.refused = None;
            } else {
                opening = true; // (nobody is put back while it stands)
            }
        }
        for v in &mut self.viewers {
            // Counted on the full stream for as long as a first retry waits (or, with
            // [`Rules::forgive_sooner`], half that): its next move, if one comes, waits only
            // that long again ([`Rules::forgive`]).
            let forgive_after = if rules.forgive_sooner {
                FORGIVEN_AFTER
            } else {
                rules.retry_after
            };
            if v.layer == Layer::Full && counted.contains(&v.id) {
                let since = *v.full_since.get_or_insert(now);
                if rules.forgive && now.saturating_duration_since(since) >= forgive_after {
                    v.backoff = rules.retry_after;
                }
            } else {
                v.full_since = None;
            }
            match v.layer {
                Layer::Full => {
                    if !counted.contains(&v.id) || counted.len() < 2 {
                        v.dragging_since = None;
                        v.floor_since = None;
                        v.alone = Duration::ZERO;
                        v.alone_at = None;
                        continue;
                    }
                    let own = v.path.rung_index(SCREEN);
                    // The rung the others would be at without this one — no better than
                    // the uplink has been shown to carry for as many copies (see `fair`).
                    let others = rungs
                        .iter()
                        .filter(|(id, ..)| *id != v.id)
                        .map(|(_, r, _)| *r)
                        .max()
                        .unwrap_or(own)
                        .max(fair.unwrap_or(0));
                    let lone = v
                        .lone_at
                        .is_some_and(|at| now.saturating_duration_since(at) <= LONE_RECENT);
                    let drags = own >= others + rules.drag_rungs && (lone || !rules.evidence);
                    if !drags {
                        v.dragging_since = None;
                    }
                    let under = v.path.steered()
                        && v.path.verified() < floor_rate()
                        && (!rules.evidence || (lone && !all_under));
                    if !under {
                        v.floor_since = None;
                    }
                    let dragged = drags
                        && now.saturating_duration_since(*v.dragging_since.get_or_insert(now))
                            >= rules.drag_for;
                    let floored = under
                        && now.saturating_duration_since(*v.floor_since.get_or_insert(now))
                            >= rules.floor_for;
                    // Holding alone — its gate keeping the full stream from every other
                    // viewer — this long: moved, whatever its rate says ([`Rules::stuck`]).
                    let holding_alone =
                        !v.shared && v.hold.is_some_and(|(_, ended)| ended.is_none());
                    let stuck = rules.stuck
                        && holding_alone
                        && v.hold.is_some_and(|(began, _)| {
                            now.saturating_duration_since(began) >= STUCK_FOR
                        });
                    // Holding while nobody else does more than half the time lately, however
                    // short each hold ([`Rules::alone_often`]). (At each moment, not by the
                    // hold: a viewer whose every let-go releases a burst that makes another
                    // hold for a moment had every hold of its own read as shared.)
                    let dt = v
                        .alone_at
                        .map_or(Duration::ZERO, |at| now.saturating_duration_since(at));
                    v.alone_at = Some(now);
                    if holding.as_slice() == [v.id] {
                        v.alone += dt;
                    }
                    v.alone = v.alone.saturating_sub(dt.mul_f64(ALONE_LEAK));
                    let often = rules.alone_often && v.alone >= ALONE_OFTEN;
                    if dragged || floored || stuck || often {
                        v.demote(&rules, now);
                        v.own_link = rules.alone_often;
                    }
                }
                // One at a time: each costs every full viewer a keyframe, and a share
                // that could not carry its viewers is tried one viewer at a time. (A
                // viewer that no longer asks for the full stream waits until it does.)
                Layer::Thumb if v.wanted == Layer::Full => {
                    let waited = v.retry_at.is_some_and(|at| now >= at) && !opening;
                    if waited {
                        v.layer = Layer::Full;
                        v.own_link = false;
                        v.begin_opening(now);
                        v.retry_at = None;
                        v.taught = false;
                        // From what the share needs, or what the full stream was last seen
                        // to carry to it if that was less (with a step's room) — not from
                        // what thumbnails, timed alone on the uplink, made its link look
                        // like: its opening keyframe is paced at that.
                        let needs = SCREEN_LADDER[rung].bitrate as f64 / USE * 1.02;
                        let start = v
                            .before
                            .map_or(needs, |b| needs.min(b.max(floor_rate()) * 1.4));
                        if rules.switch_cold {
                            // (And not with what else its thumbnail-era `Path` learned:
                            // listening while the full stream's copies crossed the uplink,
                            // it took their queue for its own path's lateness, `quiet`, and
                            // let its voice run that much later before it held.)
                            let known = v.path.verified().min(start);
                            v.path = cold_known(&v.path, now);
                            // (With [`Rules::retry_cold`], nothing more: it opens as a
                            // joiner does, finding its link from the first frames.)
                            if !rules.retry_cold {
                                v.path.seed_known(known, now);
                            }
                        } else if v.path.verified() > start {
                            v.path.seed(start, now);
                        }
                        v.rose_with = 0;
                        v.last_verified = v.path.verified();
                        self.key_owed = true;
                        opening = true;
                    }
                }
                _ => {}
            }
        }
    }
}
