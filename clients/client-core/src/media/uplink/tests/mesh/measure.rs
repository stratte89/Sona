//! What the model measures of a group share: voice, video, the uplink's queue, rungs.

use super::*;

impl Mesh {
    /// What is kept of each millisecond: the uplink's queue, the share's rung and who
    /// counts, viewers moving; and with `MESH_TRACE`, a line every half second.
    pub(super) fn record(&mut self) {
        if self.ms.is_multiple_of(10) {
            let up = Self::at(&self.up, self.ms).max(1);
            self.queue_ms
                .push((self.ms, self.wire_bytes as u64 * 8000 / up));
        }
        if self.on && self.ms.is_multiple_of(100) {
            let full = self
                .fan
                .viewers()
                .filter(|v| v.layer() == Layer::Full)
                .count();
            let counted = self
                .fan
                .viewers()
                .filter(|v| self.fan.counted(v.id))
                .count();
            self.rungs.push((
                self.ms,
                self.fan.rung_index(),
                self.fan.width(),
                counted,
                full,
            ));
            if let Some(id) = self.fan.binding() {
                self.pairs[id as usize].binding_ms.push(self.ms);
            }
        }
        if self.on && self.fan.starved() != self.was_starved {
            self.was_starved = !self.was_starved;
            let said = if self.was_starved {
                "STARVED"
            } else {
                "no longer starved"
            };
            self.log.push((self.ms, said.to_string()));
        }
        for i in 0..self.pairs.len() {
            if self.pairs[i].down_at.is_some() {
                continue;
            }
            let layer = self.fan.viewer(i as u32).map_or(Layer::Full, |v| v.layer());
            if layer != self.was_layer[i] {
                self.was_layer[i] = layer;
                self.log.push((self.ms, format!("{i} → {layer:?}")));
            }
            let counted = self.on && self.fan.counted(i as u32);
            if counted != self.was_counted[i] {
                self.was_counted[i] = counted;
                if counted {
                    self.log.push((self.ms, format!("{i} counted")));
                }
            }
        }
        if self.trace && self.ms.is_multiple_of(500) && self.on {
            let now = self.now();
            let views: Vec<String> = self
                .fan
                .viewers()
                .map(|v| {
                    format!(
                        "{}:{}{}{} r{} v{:.0}k{}{}",
                        v.id,
                        if v.layer() == Layer::Thumb { "T" } else { "" },
                        if v.opening() { "o" } else { "" },
                        if v.keyless() { "k" } else { "" },
                        v.path.rung_index(SCREEN),
                        v.path.verified() / 1000.0,
                        if v.path.holding() { " H" } else { "" },
                        match v.path.quiet().as_millis() {
                            0 => String::new(),
                            q => format!(" q{q}"),
                        },
                    )
                })
                .collect();
            if let Some(id) = std::env::var("MESH_INNER")
                .ok()
                .and_then(|v| v.parse::<u32>().ok())
            {
                if let Some(v) = self.fan.viewer(id) {
                    eprintln!(
                        "{:>6}   {id}: pace {}k late {:?} backlog {} {}",
                        self.ms,
                        v.path.pace(now) / 1000,
                        v.path.late(now),
                        self.pairs[id as usize].backlog,
                        v.path.inner(now)
                    );
                }
            }
            eprintln!(
                "{:>6} fan r{} w{} q{}ms t{} | {}",
                self.ms,
                self.fan.rung_index(),
                self.fan.width(),
                self.queue_ms.last().map_or(0, |(_, q)| *q),
                self.fan.thumb_every().as_millis(),
                views.join(" | ")
            );
        }
    }

    // ── measurements ──

    /// How late a pair's voice landing in `[from, to)` was against the best it ever did,
    /// ms: `(median, 90th percentile, worst)`.
    pub(in super::super) fn voice(&self, i: usize, from: u64, to: u64) -> (i64, i64, i64) {
        let pair = &self.pairs[i];
        let best = pair.voice_late.iter().map(|(_, o)| *o).min().unwrap_or(0);
        let mut late: Vec<i64> = pair
            .voice_late
            .iter()
            .filter(|(at, _)| (from..to).contains(at))
            .map(|(_, o)| o - best)
            .collect();
        late.sort_unstable();
        if late.is_empty() {
            return (i64::MAX, i64::MAX, i64::MAX);
        }
        (
            late[late.len() / 2],
            late[late.len() * 9 / 10],
            *late.last().expect("non-empty"),
        )
    }

    /// Full-stream frames a pair was shown in `[from, to)`: how many a second, and how
    /// old the 90th percentile was.
    pub(in super::super) fn video(&self, i: usize, from: u64, to: u64, thumb: bool) -> (f64, u64) {
        let mut ages: Vec<u64> = self.pairs[i]
            .shown
            .iter()
            .filter(|(f, at)| (from..to).contains(at) && self.frames[*f].thumb == thumb)
            .map(|(f, at)| at - self.frames[*f].captured)
            .collect();
        ages.sort_unstable();
        let fps = ages.len() as f64 * 1000.0 / (to - from) as f64;
        (
            fps,
            ages.get(ages.len() * 9 / 10).copied().unwrap_or(u64::MAX),
        )
    }

    /// The uplink's queue over `[from, to)`, ms: `(median, 95th percentile, worst)`.
    pub(in super::super) fn queue(&self, from: u64, to: u64) -> (u64, u64, u64) {
        let mut q: Vec<u64> = self
            .queue_ms
            .iter()
            .filter(|(at, _)| (from..to).contains(at))
            .map(|(_, q)| *q)
            .collect();
        q.sort_unstable();
        if q.is_empty() {
            return (0, 0, 0);
        }
        (
            q[q.len() / 2],
            q[q.len() * 95 / 100],
            *q.last().expect("non-empty"),
        )
    }

    /// Changes of the full stream's rung in `[from, to)`, per minute; and the rung most
    /// of that time.
    pub(in super::super) fn rung_changes(&self, from: u64, to: u64) -> (f64, usize) {
        let span: Vec<usize> = self
            .rungs
            .iter()
            .filter(|(at, ..)| (from..to).contains(at))
            .map(|(_, r, ..)| *r)
            .collect();
        let changes = span.windows(2).filter(|w| w[0] != w[1]).count();
        let mut counts = [0usize; 16];
        for r in &span {
            counts[*r] += 1;
        }
        let mode = (0..16)
            .max_by_key(|r| (counts[*r], usize::MAX - r))
            .unwrap_or(0);
        (changes as f64 * 60_000.0 / (to - from) as f64, mode)
    }

    /// Changes per minute in `[from, to)` of the rung the share *settles* at: the worst
    /// rung of the last [`TRIAL_SPAN`], so that a trial — up for a moment and back, by
    /// design, at most every 40 s on a link at its ceiling, as in a 1:1 call — is not
    /// counted, and a cut or a step taken for good is.
    pub(in super::super) fn settled_changes(&self, from: u64, to: u64) -> f64 {
        settled_changes(
            &self
                .rungs
                .iter()
                .map(|(at, r, ..)| (*at, *r))
                .collect::<Vec<_>>(),
            from,
            to,
        )
    }

    /// The full stream's rung at `ms`.
    pub(in super::super) fn rung_at(&self, ms: u64) -> usize {
        self.rungs
            .iter()
            .rev()
            .find(|(at, ..)| *at <= ms)
            .map_or(SCREEN_LADDER.len() - 1, |(_, r, ..)| *r)
    }

    /// Full-stream keyframes encoded in `[from, to)`.
    pub(in super::super) fn keyframes(&self, from: u64, to: u64) -> usize {
        self.frames
            .iter()
            .filter(|f| f.key && !f.thumb && (from..to).contains(&f.captured))
            .count()
    }

    /// When a log line containing `what` first appeared at or after `from`.
    pub(in super::super) fn logged(&self, what: &str, from: u64) -> Option<u64> {
        self.log
            .iter()
            .find(|(at, line)| *at >= from && line.contains(what))
            .map(|(at, _)| *at)
    }
}

/// How long a rung on trial can stand before its answer is in, ms: the trial (2 s, `uplink`
/// `TRIAL`), a round trip, and a hold and its listen if it is refused.
pub(in super::super) const TRIAL_SPAN: u64 = 5_000;

/// See [`Mesh::settled_changes`]; `rungs` sampled every 100 ms.
pub(in super::super) fn settled_changes(rungs: &[(u64, usize)], from: u64, to: u64) -> f64 {
    let mut settled = Vec::new();
    for (k, (at, _)) in rungs.iter().enumerate() {
        if !(from..to).contains(at) {
            continue;
        }
        let worst = rungs[..=k]
            .iter()
            .rev()
            .take_while(|(t, _)| at - t <= TRIAL_SPAN)
            .map(|(_, r)| *r)
            .max()
            .unwrap_or(0);
        settled.push(worst);
    }
    let changes = settled.windows(2).filter(|w| w[0] != w[1]).count();
    changes as f64 * 60_000.0 / (to - from) as f64
}
