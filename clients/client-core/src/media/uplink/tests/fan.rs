//! Group share on the model: a [`Fan`] over a `Path` per viewer, on one uplink (`mesh`).

use super::mesh::*;
use super::world::Content;
use super::*;
use crate::media::fan::{Opening, Rules, Trials};

/// Voice and share sound, per pair, bits per second (`world::VOICE_BYTES` at 50 a second).
const VOICE: f64 = 112_000.0;
const THUMB: f64 = 100_000.0;

/// The rung a fair share of the uplink buys each of `w` full-stream viewers: 0.85 of it,
/// less every pair's voice, every viewer's share sound and every thumbnail, over `w` —
/// on the ladder. Without the sound if what is left is under what keeps it (the share's
/// sound is given up below 180 kbit/s of verified rate).
pub(super) fn fair(up: u64, w: usize, thumbs: usize) -> usize {
    let fixed = VOICE * (w + thumbs) as f64 + THUMB * thumbs as f64;
    let with_sound = (0.85 * up as f64 - fixed - VOICE * w as f64) / w as f64;
    let each = if with_sound < 180_000.0 * 0.85 {
        (0.85 * up as f64 - fixed) / w as f64
    } else {
        with_sound
    };
    SCREEN_LADDER
        .iter()
        .position(|r| r.bitrate as f64 <= each)
        .unwrap_or(SCREEN_LADDER.len())
}

#[test]
#[ignore = "a trace to read: MESH_TRACE=1 with UP / W / SECS / SLOW / JOIN / JOINDOWN / RULES"]
fn trace() {
    let env = |k: &str| std::env::var(k).ok().and_then(|v| v.parse::<u64>().ok());
    let rules = rules_by_name(std::env::var("RULES").as_deref().unwrap_or("default"));
    let up = env("UP").unwrap_or(3_000_000);
    let w = env("W").unwrap_or(4) as usize;
    let secs = env("SECS").unwrap_or(120);
    let mut m = Mesh::new(up, w, rules);
    if let Some(seed) = env("SEED") {
        m.reseed(SEEDS[seed as usize % SEEDS.len()]);
    }
    if let Some(slow) = env("SLOW") {
        m.pairs[0].down = vec![(0, slow)];
    }
    if env("STILL").is_some() {
        m.content = Content::Still;
    }
    m.run(2_000);
    m.share();
    if env("JOIN").is_some() || env("JOINDOWN").is_some() {
        m.run(JOIN_AT);
        match env("JOINDOWN") {
            Some(down) => m.join(|p| p.down = vec![(0, down)]),
            None => m.join(|_| {}),
        };
    }
    m.run(secs * 1000);
    let end = secs * 1000;
    let (changes, mode) = m.rung_changes(end / 2, end);
    eprintln!(
        "fair r{} mode r{mode} changes/min {changes:.1} queue {:?}",
        fair(up, w, 0),
        m.queue(end / 2, end)
    );
    for i in 0..m.pairs.len() {
        eprintln!(
            "  pair {i}: voice {:?} video {:?} held {} ms",
            m.voice(i, end / 2, end),
            m.video(i, end / 2, end, false),
            m.pairs[i].held_ms
        );
    }
    for (at, line) in &m.log {
        eprintln!("  {at:>6} {line}");
    }
}

/// What happens to the call in a survey case.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Case {
    Healthy,
    /// Viewer 0's downlink carries this much, all call.
    Slow(u64),
    /// Viewer 0's downlink loses this share of packets (sent again a round trip later).
    Lossy(f64),
    /// One more viewer joins at 30 s ...
    Join,
    /// ... with a downlink of this much.
    SlowJoin(u64),
    /// Viewer 0 leaves at 60 s.
    Leave,
}

impl Case {
    pub(super) fn name(self) -> String {
        match self {
            Case::Healthy => "healthy".into(),
            Case::Slow(bps) => format!("slow {}k", bps / 1000),
            Case::Lossy(p) => format!("lossy {:.0}%", p * 100.0),
            Case::Join => "join@30".into(),
            Case::SlowJoin(bps) => format!("join@30, {}k down", bps / 1000),
            Case::Leave => "leave@60".into(),
        }
    }
}

pub(super) const JOIN_AT: u64 = 30_000;
pub(super) const LEAVE_AT: u64 = 60_000;

/// A share among `w` viewers on `up`, with `case`, for `secs`.
/// `w` is how many watch with everyone in the call: a join is the `w`-th viewer, a leave
/// leaves `w − 1`.
pub(super) fn case(up: u64, w: usize, rules: Rules, case: Case, secs: u64, seed: u32) -> Mesh {
    let joins = matches!(case, Case::Join | Case::SlowJoin(_));
    let first = if joins { w - 1 } else { w };
    let mut m = Mesh::new(up, first, rules);
    m.reseed(seed);
    match case {
        Case::Slow(bps) => m.pairs[0].down = vec![(0, bps)],
        Case::Lossy(p) => m.pairs[0].loss = p,
        _ => {}
    }
    m.run(2_000);
    m.share();
    match case {
        Case::Join => {
            m.run(JOIN_AT);
            m.join(|_| {});
        }
        Case::SlowJoin(bps) => {
            m.run(JOIN_AT);
            m.join(|p| p.down = vec![(0, bps)]);
        }
        Case::Leave => {
            m.run(LEAVE_AT);
            m.leave(0);
        }
        _ => {}
    }
    m.run(secs * 1000);
    m
}

/// The pairs still in the call and watching the full stream at the end.
pub(super) fn watching(m: &Mesh) -> Vec<usize> {
    (0..m.pairs.len())
        .filter(|i| {
            !m.pairs[*i].gone
                && m.fan
                    .viewer(*i as u32)
                    .is_some_and(|v| v.layer() == crate::media::fan::Layer::Full)
        })
        .collect()
}

/// One line of a survey table, over `[from, to)`.
pub(super) fn row(m: &Mesh, up: u64, w: usize, from: u64, to: u64) -> String {
    let full = watching(m);
    let w_now = full.len().max(1);
    let thumbs = m.pairs.iter().filter(|p| !p.gone).count() - full.len();
    let fair = fair(up, w_now, thumbs);
    let (changes, mode) = m.rung_changes(from, to);
    let live: Vec<usize> = (0..m.pairs.len()).filter(|i| !m.pairs[*i].gone).collect();
    let voice: Vec<(i64, i64, i64)> = live.iter().map(|i| m.voice(*i, from, to)).collect();
    let p50 = voice.iter().map(|v| v.0).max().unwrap_or(0);
    let p90 = voice.iter().map(|v| v.1).max().unwrap_or(0);
    let worst = voice.iter().map(|v| v.2).max().unwrap_or(0);
    let video: Vec<(f64, u64)> = full.iter().map(|i| m.video(*i, from, to, false)).collect();
    let fps = video.iter().map(|v| v.0).fold(f64::MAX, f64::min).min(99.0);
    let age = video.iter().map(|v| v.1).max().unwrap_or(0);
    let (q50, q95, qmax) = m.queue(from, to);
    let held: f64 = full.iter().map(|i| m.pairs[*i].held_ms as f64).sum::<f64>()
        / full.len().max(1) as f64
        / m.ms as f64
        * 100.0;
    let rung = SCREEN_LADDER[mode];
    let _ = w;
    let settled = m.settled_changes(from, to);
    format!(
        "fair r{fair:<2} at r{mode:<2} ({:>4}k@{:<2}) Δ{:+} | {changes:>4.1}/min settled {settled:>3.1} | voice p50 {p50:>3} p90 {p90:>3} max {worst:>4} | queue {q50:>3}/{q95:>3}/{qmax:>4} ms | {fps:>4.1} fps age {age:>4} | held {held:>4.1}% | keys {}",
        rung.bitrate / 1000,
        rung.fps as u32,
        mode as i64 - fair as i64,
        m.keyframes(from, to),
    )
}

/// What a join cost, against the fair share for the viewers after it: how long in the
/// 30 s after it the share sat more than one rung under that (ms); the worst rung it
/// went to; when the joiner was first shown a full-stream frame and when it was first
/// counted (ms after joining); the others' worst voice in the ten seconds after.
pub(super) struct JoinCost {
    /// How long in its first 30 s the joiner alone held the others down *and* the share
    /// was under the fair share for the viewers after the join: what it cost them. (The
    /// lowest of the viewers' opinions is often at the fair rung while another `Path`
    /// claims more than the uplink carries for everyone; being that lowest costs nobody
    /// anything, and is not counted.)
    pub(super) binding: u64,
    pub(super) drag: u64,
    pub(super) worst: usize,
    pub(super) fair: usize,
    pub(super) first: Option<u64>,
    pub(super) counted: Option<u64>,
    pub(super) voice: i64,
}

pub(super) fn join_cost(m: &Mesh, up: u64) -> JoinCost {
    let joiner = m.pairs.len() - 1;
    let fair = fair(
        up,
        watching(m).len().max(1),
        m.pairs.len() - watching(m).len(),
    );
    let span = || {
        m.rungs
            .iter()
            .filter(|(at, ..)| (JOIN_AT..JOIN_AT + 30_000).contains(at))
    };
    JoinCost {
        binding: m.pairs[joiner]
            .binding_ms
            .iter()
            .filter(|at| (JOIN_AT..JOIN_AT + 30_000).contains(*at) && m.rung_at(**at) > fair)
            .count() as u64
            * 100,
        drag: span().filter(|(_, r, ..)| *r > fair + 1).count() as u64 * 100,
        worst: span().map(|(_, r, ..)| *r).max().unwrap_or(0),
        fair,
        first: m.pairs[joiner]
            .shown
            .iter()
            .find(|(f, _)| !m.frames[*f].thumb)
            .map(|(_, at)| at - JOIN_AT),
        counted: m
            .logged(&format!("{joiner} counted"), JOIN_AT)
            .map(|at| at - JOIN_AT),
        voice: (0..joiner)
            .map(|i| m.voice(i, JOIN_AT, JOIN_AT + 10_000).2)
            .max()
            .unwrap_or(0),
    }
}

/// A slow viewer (pair 0): when it was moved to thumbnails, and how long after that the
/// rest were back within a rung of their fair share. `None`: never.
pub(super) fn demotion(m: &Mesh, up: u64, w: usize) -> (Option<u64>, Option<u64>) {
    let Some(at) = m.logged("0 → Thumb", 0) else {
        return (None, None);
    };
    let fair = fair(up, w - 1, 1);
    let back = m
        .rungs
        .iter()
        .find(|(t, r, ..)| *t >= at && *r <= fair + 1)
        .map(|(t, ..)| t - at);
    (Some(at), back)
}

#[test]
#[ignore = "tables: cargo test --release -p client-core --lib fan::survey -- --ignored --nocapture (RULES=designed|joint+...|default, CASES=healthy,slow300,slow1000,lossy,join,leave)"]
fn survey() {
    let rules = rules_by_name(std::env::var("RULES").as_deref().unwrap_or("default"));
    let cases =
        std::env::var("CASES").unwrap_or("healthy,slow300,slow1000,lossy,join,leave".into());
    let secs = 180;
    for name in cases.split(',') {
        let case_ = match name {
            "healthy" => Case::Healthy,
            "slow300" => Case::Slow(300_000),
            "slow1000" => Case::Slow(1_000_000),
            "lossy" => Case::Lossy(0.03),
            "join" => Case::Join,
            "slowjoin300" => Case::SlowJoin(300_000),
            "slowjoin1000" => Case::SlowJoin(1_000_000),
            "leave" => Case::Leave,
            other => panic!("no such case: {other}"),
        };
        let from = if case_ == Case::Leave { 90_000 } else { 60_000 };
        eprintln!("── {} ──", case_.name());
        for w in [2usize, 4, 7] {
            for up in [1_500_000u64, 3_000_000, 10_000_000, 20_000_000] {
                let seed = std::env::var("SEED")
                    .ok()
                    .and_then(|v| v.parse::<usize>().ok())
                    .map_or(SEEDS[0], |i| SEEDS[i % SEEDS.len()]);
                let m = case(up, w, rules, case_, secs, seed);
                let moved: Vec<String> = m
                    .log
                    .iter()
                    .filter(|(_, l)| {
                        l.contains("Thumb") || l.contains("Full") || l.contains("abandons")
                    })
                    .take(4)
                    .map(|(at, l)| format!("{:.1}s {l}", *at as f64 / 1000.0))
                    .collect();
                let extra = match case_ {
                    Case::SlowJoin(_) => {
                        let j = join_cost(&m, up);
                        let joiner = m.pairs.len() - 1;
                        format!(
                            " | slow joiner: voice {:?} in 10 s, binding {} ms, moved at {:?}",
                            m.voice(joiner, JOIN_AT, JOIN_AT + 10_000),
                            j.binding,
                            m.logged(&format!("{joiner} → Thumb"), JOIN_AT)
                                .map(|at| at - JOIN_AT)
                        )
                    }
                    Case::Join => {
                        let j = join_cost(&m, up);
                        format!(
                            " | join: binding {} ms; >1 under fair r{} for {} ms (worst r{}), first H +{:?}, counted +{:?}, others' voice ≤{}",
                            j.binding, j.fair, j.drag, j.worst, j.first, j.counted, j.voice
                        )
                    }
                    Case::Slow(_) => {
                        let (at, back) = demotion(&m, up, w);
                        format!(" | demoted at {at:?}, rest within 1 of fair +{back:?}")
                    }
                    Case::Leave => format!(
                        " | r{} before, r{} after",
                        m.rung_at(LEAVE_AT - 1),
                        m.rung_at(secs * 1000 - 1)
                    ),
                    _ => String::new(),
                };
                eprintln!(
                    "W{w} {:>4.1}M {}{extra} {}",
                    up as f64 / 1e6,
                    row(&m, up, w, from, secs * 1000),
                    moved.join(", ")
                );
            }
        }
    }
}

/// The 36 joins of the grid (W 2/4/7 × 1.5/3/10/20 Mbit/s × three seeds), one line each:
/// what the joiner cost the others and whether it was moved to thumbnails.
///
/// 2026-12-12 (`RULES=stage0` reproduces exactly the rows those rules gave when first
/// settled):
///
/// | rules | healthy joiners moved | binding > 2 s | the rows that differ |
/// |---|---|---|---|
/// | `stage0` | 2 of 36 | 2 (3.5 s W4/10 s0, 3.8 s W7/20 s1) | W2/3 s0: 3 copies thrown away, moved +8.7 s for 60 s; W2/3 s2: counted +9.6 s, moved by the drag rule +58.6 s |
/// | `stage0+fair` (the cure first proposed) | 2 of 36 | 2 | none differ from `stage0` |
/// | `stage0+late` | 1 of 36 | 2 | W2/3 s2 not moved |
/// | `stage0+fair+fairenc` | 3 of 36 | 6 (W2/3 ×3 at 6.5 s, W4/20 5.9 and 10.2 s, W4/10 3.9 s) | — |
/// | `stage0+late+room` | 0 of 36 | 4 (+ W2/1.5 s0 6.6 s, W2/3 s0 10 s) | — |
/// | `stage0+late+reopen` = default's | **0 of 36** | 2 (`stage0`'s own) | W2/3 s0 counted +12.9 s, s2 counted +9.6 s and kept |
#[test]
#[ignore = "a table: cargo test --release -p client-core --lib fan::survey_joins -- --ignored --nocapture (RULES=)"]
fn survey_joins() {
    let rules = rules_by_name(std::env::var("RULES").as_deref().unwrap_or("default"));
    let (mut moved, mut over, mut abandons) = (0, 0, 0);
    for w in [2usize, 4, 7] {
        for up in [1_500_000u64, 3_000_000, 10_000_000, 20_000_000] {
            for (s, seed) in SEEDS.iter().enumerate() {
                let m = case(up, w, rules, Case::Join, 180, *seed);
                let j = join_cost(&m, up);
                let joiner = m.pairs.len() - 1;
                let demoted = m.fan.viewer(joiner as u32).map_or(0, |v| v.demoted);
                let refused = m.fan.starved();
                moved += usize::from(demoted > 0 && !refused);
                over += usize::from(j.binding > 2_000);
                let dropped = m
                    .log
                    .iter()
                    .filter(|(at, l)| *at >= JOIN_AT && *l == format!("{joiner} abandons"))
                    .count();
                abandons += dropped;
                eprintln!(
                    "W{w} {:>4.1}M s{s}: binding {:>5} ms, >1 under fair r{} {:>5} ms, first H +{:?}, counted +{:?}, joiner moved {demoted}{}, dropped {dropped}, others' voice ≤{}",
                    up as f64 / 1e6,
                    j.binding,
                    j.fair,
                    j.drag,
                    j.first,
                    j.counted,
                    if refused { " (refused to all)" } else { "" },
                    j.voice
                );
            }
        }
    }
    eprintln!(
        "joiners moved to thumbnails (share not refused): {moved} of 36; binding > 2 s: {over}; joiners' copies thrown away: {abandons}"
    );
}

pub(super) fn rules_by_name(name: &str) -> Rules {
    let mut rules = Rules::designed();
    for part in name.split('+') {
        match part {
            "designed" => {}
            "joint" => rules.trials = Trials::Joint,
            "seeded" => rules.opening = Opening::Seeded,
            "lone" => rules.lone_hold = true,
            "evidence" => rules.evidence = true,
            "stagger" => rules.stagger = true,
            "tgate" => rules.thumb_gate = true,
            "split" => rules.split_opening = true,
            "starve" => rules.starve = true,
            "fails" => rules.open_fails = true,
            "default" => rules = Rules::default(),
            "stage0" => rules = Rules::stage0(),
            "fair" => rules.fair_cap = true,
            "nofair" => rules.fair_cap = false,
            "fairenc" => rules.fair_encoder = true,
            "late" => rules.evidence_late = true,
            "room" => rules.make_room = true,
            "reopen" => rules.reopen_more = true,
            "patient" => rules.starve_patient = true,
            "rejoinseeded" => rules.rejoin_seeded = true,
            "warm" => rules.switch_cold = false,
            "thinfast" => rules.thin_lasting = false,
            "thinshared" => rules.thin_own = false,
            "noalone" => rules.alone_often = false,
            "nocollapse" => rules.collapse = false,
            "noevidence" => rules.starve_evidence = false,
            "noretrycold" => rules.retry_cold = false,
            "noforgive" => rules.forgive = false,
            "noownpace" => rules.own_pace = false,
            "noforgivesooner" => rules.forgive_sooner = false,
            "nostrandedonce" => rules.stranded_once = false,
            "noretryhold" => rules.hold_for_retry = false,
            other => panic!("no such rules: {other}"),
        }
    }
    rules
}

/// The same measures for a 1:1 share (`world`) on the link one viewer of a group share
/// gets: what a `Path` does by itself at its ceiling, to compare the Fan's numbers with.
#[test]
#[ignore = "a table: the 1:1 baseline for the survey's changes a minute"]
fn survey_one_to_one() {
    use super::world::shared;
    for bps in [
        300_000u64, 500_000, 800_000, 1_400_000, 2_600_000, 5_000_000, 9_000_000,
    ] {
        let mut w = shared(bps, 0, |_| {});
        let mut rungs = Vec::new();
        while w.ms < 180_000 {
            w.run(w.ms + 100);
            rungs.push((w.ms, w.path.rung_index(SCREEN)));
        }
        let raw = rungs[600..].windows(2).filter(|p| p[0].1 != p[1].1).count() as f64 / 2.0;
        let settled = super::mesh::settled_changes(&rungs, 60_000, 180_000);
        let (_, p95, worst) = w.voice(60_000, 180_000);
        eprintln!(
            "1:1 {:>5}k: r{} | {raw:.1}/min settled {settled:.1} | voice p95 {p95} max {worst} | held {:.1}%",
            bps / 1000,
            w.path.rung_index(SCREEN),
            w.held_ms as f64 / 1800.0
        );
    }
}
