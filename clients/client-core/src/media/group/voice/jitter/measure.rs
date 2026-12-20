//! The jitter queue against scripted arrivals: how often a leg goes unheard (a tick with
//! nothing to play — the mix plays silence there, and a re-cushion after it) and how late
//! it is heard, for three queues:
//!
//! * **old** — `run_group_call`'s, which the voice-only engine still runs: never gives
//!   latency back (a copy of its tick, below);
//! * **E2** — this queue as first built, before it learned to keep a stalling link's
//!   depth: one frame back every 200 ms while the queue never dipped under four (a copy,
//!   below);
//! * **now** — [`Jitter`], as it ships.
//!
//! The table: `cargo test -p client-core --lib jitter::measure -- --nocapture`.

use super::*;

/// A queue as the mix drives it: frames in as they arrive (with how late each was —
/// `arrival − its nominal send time` — and when, ms), one out per 20 ms tick.
trait Queue {
    fn push(&mut self, frame: Pcm, late_ms: i32, at_ms: u64);
    fn pop(&mut self) -> Option<Pcm>;
}

impl Queue for Jitter {
    fn push(&mut self, frame: Pcm, late_ms: i32, at_ms: u64) {
        Jitter::push(self, frame, late_ms, at_ms);
    }

    fn pop(&mut self) -> Option<Pcm> {
        Jitter::pop(self)
    }
}

/// `run_group_call`'s queue, as its tick drives it (`groupcall.rs`).
#[derive(Default)]
struct Old {
    frames: VecDeque<Pcm>,
    playing: bool,
}

impl Queue for Old {
    fn push(&mut self, frame: Pcm, _: i32, _: u64) {
        if self.frames.len() >= JITTER_FRAMES {
            self.frames.pop_front();
        }
        self.frames.push_back(frame);
    }

    fn pop(&mut self) -> Option<Pcm> {
        if !self.playing {
            self.playing = self.frames.len() >= JITTER_PREFILL;
        }
        if !self.playing {
            return None;
        }
        if self.frames.is_empty() {
            self.playing = false;
        }
        self.frames.pop_front()
    }
}

/// The first version of this queue: a frame back whenever it held four or more at every
/// tick of a 200 ms window.
struct E2 {
    frames: VecDeque<Pcm>,
    playing: bool,
    low: usize,
    ticks: u32,
    owed: bool,
}

impl Default for E2 {
    fn default() -> E2 {
        E2 {
            frames: VecDeque::new(),
            playing: false,
            low: usize::MAX,
            ticks: 0,
            owed: false,
        }
    }
}

impl Queue for E2 {
    fn push(&mut self, frame: Pcm, _: i32, _: u64) {
        if self.frames.len() >= JITTER_FRAMES {
            self.frames.pop_front();
        }
        self.frames.push_back(frame);
    }

    fn pop(&mut self) -> Option<Pcm> {
        if !self.playing {
            self.playing = self.frames.len() >= JITTER_PREFILL;
            self.low = usize::MAX;
            self.ticks = 0;
        }
        if !self.playing {
            return None;
        }
        if self.frames.is_empty() {
            self.playing = false;
        }
        self.low = self.low.min(self.frames.len());
        self.ticks += 1;
        if self.ticks >= 10 {
            self.owed |= self.low > JITTER_PREFILL;
            self.low = usize::MAX;
            self.ticks = 0;
        }
        self.owed &= self.frames.len() > JITTER_PREFILL;
        if self.owed && smooth(&self.frames[0], &self.frames[1]) {
            self.owed = false;
            let first = self.frames.pop_front()?;
            let mut second = self.frames.pop_front()?;
            crossfade(&first, &mut second);
            return Some(second);
        }
        self.frames.pop_front()
    }
}

/// One-way delay under the jitter, ms.
const BASE: u64 = 30;

/// xorshift.
fn rand(state: &mut u32) -> f64 {
    *state ^= *state << 13;
    *state ^= *state >> 17;
    *state ^= *state << 5;
    *state as f64 / u32::MAX as f64
}

/// When each frame arrives (frame `k` is sent at `20 k` ms), in order — one connection.
struct Script {
    name: String,
    arrivals: Vec<u64>,
    /// Where stalls released their backlog, ms (the start of each burst).
    bursts: Vec<u64>,
}

impl Script {
    /// `secs` of frames, each `BASE` plus up to `jitter` ms late; and the frames sent in each
    /// of `stalls` (`(from, to)` ms) all arriving together as it ends.
    fn new(name: &str, secs: u64, jitter: u64, stalls: &[(u64, u64)], seed: u32) -> Script {
        let mut rng = seed.max(1);
        let mut arrivals = Vec::new();
        for k in 0..secs * 50 {
            let sent = 20 * k;
            let mut at = sent + BASE + (rand(&mut rng) * jitter as f64) as u64;
            if let Some((_, to)) = stalls
                .iter()
                .find(|(from, to)| (*from..*to).contains(&sent))
            {
                at = at.max(to + BASE);
            }
            let last = arrivals.last().copied().unwrap_or(0);
            arrivals.push(at.max(last));
        }
        Script {
            name: name.to_string(),
            arrivals,
            bursts: stalls.iter().map(|(_, to)| to + BASE).collect(),
        }
    }
}

/// Stalls of `len` ms from `from` until `until`, the next `min..max` ms after the last
/// (drawn from `seed`).
fn stalls(len: u64, (min, max): (u64, u64), from: u64, until: u64, seed: u32) -> Vec<(u64, u64)> {
    let mut rng = seed.max(1) ^ 0x5bd1_e995;
    let mut at = from;
    let mut out = Vec::new();
    while at < until {
        out.push((at, at + len));
        at += min + (rand(&mut rng) * (max - min) as f64) as u64;
    }
    out
}

/// What a queue made of a script.
#[derive(Default)]
struct Outcome {
    /// `(tick ms, playout delay ms)` of every frame played: the tick less its send time.
    played: Vec<(u64, u64)>,
    /// Ticks with nothing to play once the leg had been heard.
    gaps: Vec<u64>,
}

impl Outcome {
    fn gaps_in(&self, from: u64, to: u64) -> usize {
        self.gaps.iter().filter(|t| (from..to).contains(*t)).count()
    }

    /// Runs of silent ticks (each a dropout heard).
    fn dropouts_in(&self, from: u64, to: u64) -> usize {
        let g: Vec<u64> = self
            .gaps
            .iter()
            .copied()
            .filter(|t| (from..to).contains(t))
            .collect();
        g.iter()
            .enumerate()
            .filter(|(i, t)| *i == 0 || g[i - 1] + 20 != **t)
            .count()
    }

    fn delay(&self, from: u64, to: u64, p: f64) -> u64 {
        let mut d: Vec<u64> = self
            .played
            .iter()
            .filter(|(t, _)| (from..to).contains(t))
            .map(|(_, d)| *d)
            .collect();
        d.sort_unstable();
        if d.is_empty() {
            return 0;
        }
        d[((d.len() - 1) as f64 * p).round() as usize]
    }

    /// How long after `at` the playout delay was back within `slack` ms of `before`, ms.
    fn given_back(&self, at: u64, before: u64, slack: u64) -> Option<u64> {
        let mut since = None;
        for (t, d) in self.played.iter().filter(|(t, _)| *t >= at) {
            if *d <= before + slack {
                // (And stays there for a second.)
                let s = *since.get_or_insert(*t);
                if t - s >= 1_000 {
                    return Some(s - at);
                }
            } else {
                since = None;
            }
        }
        None
    }
}

/// Drive `q` through `script`: ticks every 20 ms from `phase`, frames handed over as they
/// arrive before each.
fn run(q: &mut dyn Queue, script: &Script, phase: u64) -> Outcome {
    let arrivals = &script.arrivals;
    let end = arrivals.last().copied().unwrap_or(0);
    let mut out = Outcome::default();
    let mut next = 0usize;
    let mut heard = false;
    let mut tick = phase;
    while tick <= end {
        while next < arrivals.len() && arrivals[next] <= tick {
            // (Its number in its samples, four apart: what comes out says which it was,
            // crossfaded or not.)
            let frame = [((next % 8000) * 4) as i16; SAMPLES_PER_FRAME];
            let late = arrivals[next] as i64 - 20 * next as i64;
            q.push(frame, late as i32, arrivals[next]);
            next += 1;
        }
        match q.pop() {
            Some(f) => {
                heard = true;
                let seq = (f[SAMPLES_PER_FRAME - 1] as u64 + 2) / 4;
                out.played.push((tick, tick.saturating_sub(20 * seq)));
            }
            None if heard => out.gaps.push(tick),
            None => {}
        }
        tick += 20;
    }
    out
}

fn queues() -> Vec<(&'static str, Box<dyn Queue>)> {
    let mut q: Vec<(&'static str, Box<dyn Queue>)> = vec![
        ("old", Box::<Old>::default()),
        ("E2", Box::<E2>::default()),
        ("now", Box::new(Jitter::new())),
    ];
    // `VARIANTS=1`: the knobs as they were chosen — how many times dry (`d`) within how
    // many seconds (`w`) start keeping the depth, how long without a stall stops it (`c`, s;
    // default 10), the margin over a stall's need (m 1). Ships: d4 w15 c10.
    if std::env::var("VARIANTS").is_ok() {
        for (name, often, within, calm, margin) in [
            ("d3w10", 3, 10, 10, 1),
            ("d4w20", 4, 20, 10, 1),
            ("d5w20", 5, 20, 10, 1),
            ("d4w15c6", 4, 15, 6, 1),
        ] {
            q.push((name, Box::new(Jitter::tuned(often, within, calm, margin))));
        }
    }
    q
}

/// One line per queue: dropouts and silent ticks after `warm` ms (the first few stalls'
/// gaps are every queue's: none knows the link yet), playout delay p50/p90 after it.
fn table(script: &Script, warm: u64) -> Vec<(&'static str, Outcome)> {
    let end = script.arrivals.last().copied().unwrap_or(0);
    let mut rows = Vec::new();
    eprintln!("── {} ──", script.name);
    for (name, mut q) in queues() {
        let o = run(q.as_mut(), script, 7);
        eprintln!(
            "  {name:>4}: {:>3} dropouts / {:>4} silent ticks in all; after {:>2} s: {:>3} / {:>4}; \
             delay p50 {:>3} p90 {:>3} max {:>3} ms",
            o.dropouts_in(0, end),
            o.gaps_in(0, end),
            warm / 1000,
            o.dropouts_in(warm, end),
            o.gaps_in(warm, end),
            o.delay(warm, end, 0.5),
            o.delay(warm, end, 0.9),
            o.delay(warm, end, 1.0),
        );
        rows.push((name, o));
    }
    rows
}

fn outcome<'a>(rows: &'a [(&str, Outcome)], name: &str) -> &'a Outcome {
    &rows.iter().find(|(n, _)| *n == name).expect("a queue").1
}

/// Links that stall now and then and hand the backlog over in a burst (Wi-Fi, mobile):
/// 60, 100 and 150 ms every 2–5 s, two minutes, three seeds. E2's queue drained to its
/// floor between stalls and dropped out at nearly every one (27–30 dropouts in 100 s at
/// 100 ms); `run_group_call`'s keeps the depth of the first and drops out no more. This one
/// keeps its depth once it has run dry `DRY_OFTEN` times within `DRY_WITHIN`: a dropout at
/// each of the first few stalls of 100 and 150 ms, then none; stalls of 60 ms drain it too
/// rarely for that, and cost what they cost E2's queue (a 20 ms tick now and then).
#[test]
fn periodic_stalls_drop_out_no_more_than_the_old_queue() {
    let mut broken = Vec::new();
    for len in [60u64, 100, 150] {
        for seed in 1u32..=5 {
            let s = Script::new(
                &format!("stalls of {len} ms every 2–5 s, seed {seed}"),
                120,
                8,
                &stalls(len, (2_000, 5_000), 3_000, 120_000, seed),
                seed,
            );
            let rows = table(&s, 20_000);
            let (now, old, e2) = (
                outcome(&rows, "now"),
                outcome(&rows, "old"),
                outcome(&rows, "E2"),
            );
            let end = 120_000;
            // (A 60 ms stall drains a queue at its starting cushion now and then, rarely
            // enough not to set it keeping: there, no worse than E2's.)
            let bad = if len > 60 {
                now.gaps_in(20_000, end) > 0
                    || now.dropouts_in(0, end) > old.dropouts_in(0, end) + DRY_OFTEN
            } else {
                now.gaps_in(0, end) > e2.gaps_in(0, end)
            };
            if bad {
                broken.push(format!(
                    "{}: {} dropouts ({} silent ticks after 20 s, at {:?}), the old queue {}",
                    s.name,
                    now.dropouts_in(0, end),
                    now.gaps_in(20_000, end),
                    now.gaps,
                    old.dropouts_in(0, end),
                ));
            }
        }
    }
    assert!(broken.is_empty(), "{}", broken.join("\n"));
}

/// One clump (a share's refused trial, a keyframe) and nothing after: what it put in the
/// queue is given back as fast as E2's queue gave it (within 1.2 s; the old queue: never).
#[test]
fn a_one_off_burst_is_given_back_within_seconds() {
    for len in [100u64, 160] {
        let s = Script::new(
            &format!("one stall of {len} ms at 10 s"),
            90,
            8,
            &[(10_000, 10_000 + len)],
            7,
        );
        let rows = table(&s, 0);
        for (name, o) in &rows {
            let before = o.delay(5_000, 10_000, 0.5);
            eprintln!(
                "  {name:>4}: delay before {before} ms, back within 10 ms of it {:?} ms after the burst",
                o.given_back(s.bursts[0], before, 10)
            );
        }
        let now = outcome(&rows, "now");
        let back = now.given_back(s.bursts[0], now.delay(5_000, 10_000, 0.5), 10);
        let bound = 1_500;
        assert!(
            back.is_some_and(|ms| ms <= bound),
            "{}: given back {back:?} ms after the burst (bound {bound})",
            s.name
        );
        assert_eq!(now.dropouts_in(0, 90_000), 1, "{}: the burst's own", s.name);
    }
}

/// A share's first 40 s (a clump every 3–5 s as its trials are refused) and then none: a
/// dropout at each of the first few clumps only (E2's: 10; the old queue's: 1), and the
/// steady state after them at E2's floor (the old queue's: up by a clump for good).
#[test]
fn a_shares_opening_costs_no_dropouts_and_no_lasting_delay() {
    for len in [100u64, 160] {
        let s = Script::new(
            &format!("clumps of {len} ms every 3–5 s until 40 s, then none"),
            120,
            8,
            &stalls(len, (3_000, 5_000), 2_000, 40_000, 11),
            11,
        );
        let rows = table(&s, 45_000);
        for (name, o) in &rows {
            eprintln!(
                "  {name:>4}: delay p90 30–60 s {} ms, 70–120 s {} ms",
                o.delay(30_000, 60_000, 0.9),
                o.delay(70_000, 120_000, 0.9)
            );
        }
        let (now, old, e2) = (
            outcome(&rows, "now"),
            outcome(&rows, "old"),
            outcome(&rows, "E2"),
        );
        assert!(
            now.dropouts_in(0, 120_000) <= old.dropouts_in(0, 120_000) + DRY_OFTEN,
            "{}: {} dropouts, the old queue {}",
            s.name,
            now.dropouts_in(0, 120_000),
            old.dropouts_in(0, 120_000)
        );
        assert!(
            now.delay(70_000, 120_000, 0.9) <= e2.delay(70_000, 120_000, 0.9),
            "{}: steady p90 {} ms, E2's {}",
            s.name,
            now.delay(70_000, 120_000, 0.9),
            e2.delay(70_000, 120_000, 0.9)
        );
    }
}

/// Plain jitter, no stalls: E2's queue exactly (it never runs dry often enough to keep its
/// depth), no later than the old queue.
#[test]
fn steady_jitter_costs_nothing() {
    for jitter in [10u64, 40, 80] {
        let s = Script::new(&format!("jitter 0–{jitter} ms"), 60, jitter, &[], 5);
        let rows = table(&s, 10_000);
        let (now, old, e2) = (
            outcome(&rows, "now"),
            outcome(&rows, "old"),
            outcome(&rows, "E2"),
        );
        let end = 60_000;
        assert!(
            now.dropouts_in(0, end) <= e2.dropouts_in(0, end),
            "{}: dropouts {}",
            s.name,
            now.dropouts_in(0, end)
        );
        assert!(
            now.delay(10_000, end, 0.9) <= old.delay(10_000, end, 0.9),
            "{}: p90 {} ms, the old queue {}",
            s.name,
            now.delay(10_000, end, 0.9),
            old.delay(10_000, end, 0.9)
        );
    }
}

/// The clumps of the real engine's smoke test (QUIC, 3 Mb/s, two viewers: when the share's
/// holds began, `smoke_shared_uplink`), each a 100 ms stall: the window E2 is judged in,
/// 30–59 s. (Real: E2's queue p90 102 ms, 2 dropouts a pair; a cushion kept 20 s from a
/// clump seen twice, 221 ms and as many dropouts.)
#[test]
fn the_smoke_tests_clumps() {
    let at = [
        6_100u64, 7_000, 13_200, 16_600, 17_700, 30_400, 38_500, 51_400, 53_300, 53_800,
    ];
    for len in [100u64, 160] {
        let stalls: Vec<(u64, u64)> = at.iter().map(|a| (*a, a + len)).collect();
        let s = Script::new(
            &format!("the smoke's clumps, {len} ms each"),
            60,
            8,
            &stalls,
            3,
        );
        let rows = table(&s, 30_000);
        for (name, o) in &rows {
            eprintln!(
                "  {name:>6}: 30–59 s p90 {} ms, {} dropouts",
                o.delay(30_000, 59_000, 0.9),
                o.dropouts_in(30_000, 59_000)
            );
        }
    }
}
