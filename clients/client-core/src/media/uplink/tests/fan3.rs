//! Group share, what the engine does that the first model (`fan`) did not — viewers
//! switching between the thumbnail and the full stream through their `want`s, legs that
//! drop and come back, trouble on the sharer's uplink, several shares at once (`room`).
//! The cases and their surveys; the gates are `fan3gates`.
//!
//! Tables: `cargo test --release -p client-core --lib fan3::survey -- --ignored --nocapture`
//! (`RULES=` as `fan::survey`'s, `SEED=0..2`, `CASES=` a comma list of the names below; the
//! rooms: `fan3::survey_rooms`).
//!
//! 2026-12-12, `Rules::default()`, W 2/4/7 × 3/10/20 Mbit/s × 3 seeds (27 cells a case):
//!
//! | case | first full frame | the viewer's own voice p90 | the others | moved |
//! |---|---|---|---|---|
//! | to the stage at 30 s | p50 1.25 s, worst 1.80 s | ≤ 120 ms opening | p90 ≤ 58 ms; held under fair > 4 s in 4 cells (≤ 10 s) | none |
//! | … on 300 kbit/s down | (9 never: moved first) | ≤ 1.00 s opening, ≤ 100 ms after | p90 ≤ 50 ms | it, 27 of 27 |
//! | leg back after 10 s | p50 0.57 s, worst 0.80 s | ≤ 88 ms | held under fair > 4 s in 1 cell (6.6 s) | none |
//! | … on 300 kbit/s down | — | ≤ 463 ms in its first 10 s, ≤ 140 after | p90 ≤ 41 ms | it, 27 of 27 |
//!
//! Uplink trouble (seed 0): a 3 s dip to a tenth — back within a rung of fair 18–51 s after
//! (nobody moved; before `starve_patient`, starvation refused the share for 8 min in 6 of
//! 27); a 2 s and a 6 s outage — no rung lost that the settled rung shows; 2 % loss on the
//! uplink — the others' voice p90 47–109 ms, rungs at fair; stalls of 150 ms every 10 s —
//! as the 1:1 promise. Rooms (`survey_rooms`, seed 0, every member staging the earliest
//! share not its own): full streams at the rung's rate (5.7–25 fps), thumbnails 0.93–1.00 a
//! second where the sharer's uplink is not full, voice p90 ≤ 46 ms — except eight members,
//! three sharing, 3 Mbit/s each: the share staged by one member and thumbnailed by six puts
//! its voice at p90 79–84 ms and thumbnails at 0.77–0.85 a second; and one viewer moved,
//! falsely, in five members / two sharing / 10 Mbit/s.
//!
//! A viewer whose path holds a little under 3 s at a time, alone (`flaky`, `flaky25`, seed 0):
//! without `Rules::alone_often` (`RULES=default+noalone`) never moved, held ~105 s of 120, the
//! others at 0.9–3.0 fps, the thumbnail viewer at 0.31 a second; with it moved +12.2–19.0 s
//! after its link turns, the others at 5.8–25 fps (their rung's), thumbnails 0.6–0.7 a second
//! over 60–120 s (its retry at ~103 s included).

use super::events::{stalled, stalls};
use super::fan::{fair, rules_by_name};
use super::mesh::Mesh;
use super::room::Room;
use super::*;
use crate::media::fan::{Layer, Rules};

/// One of these cases on one share (`mesh`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum More {
    /// Viewer 0 watches the thumbnail, puts the share on its stage at [`ON_STAGE`] and off
    /// at [`OFF_STAGE`]; its downlink carries `down`. The others watch the full stream.
    Switch { down: u64 },
    /// Every viewer's page flips between the stage and the strip every `period` ms.
    Flip { period: u64 },
    /// Viewer 0's leg drops at [`DROP_AT`] and is back `gap` ms later, through a downlink of
    /// `down` from then.
    Rejoin { gap: u64, down: u64 },
    /// The sharer's uplink carries `pct` % of itself for `len` ms from [`EVENT_AT`].
    Dip { pct: u64, len: u64 },
    /// The sharer's uplink loses this share of its packets, all call.
    UpLoss(f64),
    /// The sharer's uplink stops for `len` ms every `every` from 30 s (`events`'s stalls).
    Stalls { len: u64, every: u64 },
    /// Viewer 0's downlink carries nothing for `stalled` ms, then everything for `fine` ms,
    /// over and over from [`FLAKY_FROM`]: a link (or a member) whose path holds a little
    /// under three seconds at a time, alone. With three viewers or more, the last watches
    /// the thumbnail.
    Flaky { stalled: u64, fine: u64 },
    /// Viewer 0's downlink falls to `down` for `len` ms at each of [`EPISODES`], and is as
    /// good as everyone's between and after: moved each time, and then fine (seen on real
    /// app instances before `forgive`: every move doubled its retry wait, 60 s to 8 min, and
    /// nothing ever shortened it).
    Episodes { down: u64, len: u64 },
}

/// When [`More::Episodes`]' bad spells begin: after each, the viewer is back on the full
/// stream (its retry, a minute later) for a good while before the next.
pub(super) const EPISODES: [u64; 3] = [20_000, 160_000, 300_000];

pub(super) const ON_STAGE: u64 = 30_000;
pub(super) const OFF_STAGE: u64 = 90_000;
pub(super) const DROP_AT: u64 = 60_000;
pub(super) const EVENT_AT: u64 = 60_000;
pub(super) const FLAKY_FROM: u64 = 30_000;

impl More {
    pub(super) fn name(self) -> String {
        match self {
            More::Switch { down } => format!("switch, {}k down", down / 1000),
            More::Flip { period } => format!("flip every {period} ms"),
            More::Rejoin { gap, down } => format!("rejoin +{gap} ms, {}k down", down / 1000),
            More::Dip { pct, len } => format!("uplink {pct}% for {len} ms"),
            More::UpLoss(p) => format!("uplink loss {:.0}%", p * 100.0),
            More::Stalls { len, every } => format!("uplink stalls {len}/{every} ms"),
            More::Flaky { stalled, fine } => {
                format!("viewer 0 stalled {stalled} ms / fine {fine} ms")
            }
            More::Episodes { down, len } => {
                format!(
                    "viewer 0 down to {}k for {len} ms, three times",
                    down / 1000
                )
            }
        }
    }

    pub(super) fn by_name(name: &str) -> More {
        match name {
            "switch" => More::Switch {
                down: 1_000_000_000,
            },
            "slowswitch" => More::Switch { down: 300_000 },
            "flip300" => More::Flip { period: 300 },
            "flip2000" => More::Flip { period: 2_000 },
            "rejoin" => More::Rejoin {
                gap: 10_000,
                down: 1_000_000_000,
            },
            "slowrejoin" => More::Rejoin {
                gap: 10_000,
                down: 300_000,
            },
            "dip" => More::Dip {
                pct: 10,
                len: 3_000,
            },
            // The sharer's home uplink falls for good (as on real app instances: 10 → 1.5 and
            // 0.7 Mbit/s), and falls and comes back after 40 s.
            "drop15" => More::Dip {
                pct: 15,
                len: 3_600_000,
            },
            "drop7" => More::Dip {
                pct: 7,
                len: 3_600_000,
            },
            "drop15back" => More::Dip {
                pct: 15,
                len: 40_000,
            },
            // ... and to 7 % for a minute: refused, then back before the refusal's retry.
            "drop7back" => More::Dip {
                pct: 7,
                len: 60_000,
            },
            "outage2" => More::Dip { pct: 0, len: 2_000 },
            "outage6" => More::Dip { pct: 0, len: 6_000 },
            "loss2" => More::UpLoss(0.02),
            "stalls" => More::Stalls {
                len: 150,
                every: 10_000,
            },
            "flaky" => More::Flaky {
                stalled: 2_900,
                fine: 300,
            },
            "flaky27" => More::Flaky {
                stalled: 2_700,
                fine: 300,
            },
            "flaky25" => More::Flaky {
                stalled: 2_500,
                fine: 500,
            },
            "episodes" => More::Episodes {
                down: 300_000,
                len: 20_000,
            },
            other => panic!("no such case: {other}"),
        }
    }
}

/// A share among `w` viewers on `up`, with `case`, for `secs`.
pub(super) fn more(up: u64, w: usize, rules: Rules, case: More, secs: u64, seed: u32) -> Mesh {
    more_keyed(up, w, rules, case, secs, seed, super::mesh::keys())
}

/// The same, its forced keyframes `key_frames` frames' worth ([`Mesh::key_frames`]).
pub(super) fn more_keyed(
    up: u64,
    w: usize,
    rules: Rules,
    case: More,
    secs: u64,
    seed: u32,
    key_frames: f64,
) -> Mesh {
    let mut m = Mesh::new(up, w, rules);
    m.key_frames = key_frames;
    m.reseed(seed);
    match case {
        More::Switch { down } => {
            m.pairs[0].page = vec![
                (0, Layer::Thumb),
                (ON_STAGE, Layer::Full),
                (OFF_STAGE, Layer::Thumb),
            ];
            m.pairs[0].down = vec![(0, down)];
        }
        More::Flip { period } => {
            for (i, pair) in m.pairs.iter_mut().enumerate() {
                // (Each a little out of step with the next.)
                let mut at = 0;
                let mut on = i % 2 == 0;
                while at < secs * 1000 {
                    let layer = if on { Layer::Full } else { Layer::Thumb };
                    pair.page.push((at, layer));
                    on = !on;
                    at += period + 7 * i as u64;
                }
            }
        }
        More::Dip { pct, len } => {
            m.up = vec![(0, up), (EVENT_AT, up * pct / 100), (EVENT_AT + len, up)];
        }
        More::UpLoss(p) => m.up_loss = p,
        More::Stalls { len, every } => {
            m.up = stalled(up, &stalls(len, every, secs * 1000));
        }
        More::Flaky { stalled, fine } => {
            m.pairs[0].down = flaky(stalled, fine, secs * 1000);
            if w >= 3 {
                m.pairs[w - 1].page = vec![(0, Layer::Thumb)];
            }
        }
        More::Episodes { down, len } => {
            let all = 1_000_000_000;
            m.pairs[0].down = vec![(0, all)];
            for at in EPISODES {
                m.pairs[0].down.push((at, down));
                m.pairs[0].down.push((at + len, all));
            }
        }
        More::Rejoin { .. } => {}
    }
    m.run(2_000);
    m.share();
    if let More::Rejoin { gap, down } = case {
        m.run(DROP_AT);
        m.drop_leg(0);
        m.run(DROP_AT + gap);
        m.rejoin(0, |p| p.down = vec![(0, down)]);
    }
    m.run(secs * 1000);
    m
}

/// A downlink that carries nothing for `stalled` ms and everything for `fine` ms, by turns,
/// from [`FLAKY_FROM`] to `until`.
pub(super) fn flaky(stalled: u64, fine: u64, until: u64) -> Vec<(u64, u64)> {
    let all = 1_000_000_000;
    let mut down = vec![(0, all)];
    let mut at = FLAKY_FROM;
    while at < until {
        down.push((at, 0));
        down.push((at + stalled, all));
        at += stalled + fine;
    }
    down
}

/// When viewer `i` was first put on the thumbnail at or after `from`, ms after it (for a
/// viewer that never asks for it, a move).
pub(super) fn moved_at(m: &Mesh, i: usize, from: u64) -> Option<u64> {
    m.logged(&format!("{i} → Thumb"), from).map(|at| at - from)
}

/// When viewer `i` was put back on the full stream for good at or after `from` (and stayed
/// there to the end), ms after it.
pub(super) fn back_on_full(m: &Mesh, i: usize, from: u64) -> Option<u64> {
    let (full, thumb) = (format!("{i} → Full"), format!("{i} → Thumb"));
    let change = |line: &String| line.contains(&full) || line.contains(&thumb);
    let after = m
        .log
        .iter()
        .rev()
        .find(|(at, line)| *at >= from && change(line));
    let before = m
        .log
        .iter()
        .rev()
        .find(|(at, line)| *at < from && change(line));
    match after {
        Some((at, line)) => line.contains(&full).then(|| at - from),
        // (No change since: on the full stream all along, or still waiting.)
        None => before
            .map_or(
                m.fan
                    .viewer(i as u32)
                    .is_some_and(|v| v.layer() == Layer::Full),
                |(_, line)| line.contains(&full),
            )
            .then_some(0),
    }
}

/// The first full-stream frame shown to viewer `i` at or after `from`, ms after it.
pub(super) fn first_full(m: &Mesh, i: usize, from: u64) -> Option<u64> {
    m.pairs[i]
        .shown
        .iter()
        .find(|(f, at)| *at >= from && !m.frames[*f].thumb)
        .map(|(_, at)| at - from)
}

/// How long viewer `i` alone held the share under `fair` in `[from, to)`, ms.
pub(super) fn held_under(m: &Mesh, i: usize, fair: usize, from: u64, to: u64) -> u64 {
    m.pairs[i]
        .binding_ms
        .iter()
        .filter(|at| (from..to).contains(*at) && m.rung_at(**at) > fair)
        .count() as u64
        * 100
}

/// Viewers moved to the thumbnail for their link or the uplink (not for asking).
pub(super) fn moved(m: &Mesh) -> Vec<(u32, u32)> {
    m.fan
        .viewers()
        .filter(|v| v.demoted > 0)
        .map(|v| (v.id, v.demoted))
        .collect()
}

/// A share's settled rung over `[from, to)` — the worst of the last few seconds
/// at each 100 ms, its mode.
pub(super) fn settled_mode(m: &Mesh, from: u64, to: u64) -> usize {
    m.rung_changes(from, to).1
}

/// When the share's rung was first within one of `fair` at or after `from`, ms after it.
pub(super) fn back_within(m: &Mesh, fair: usize, from: u64) -> Option<u64> {
    m.rungs
        .iter()
        .find(|(at, r, ..)| *at >= from && *r <= fair + 1)
        .map(|(at, ..)| at - from)
}

/// From `from`, how long until the share's settled rung (the worst of every 5 s,
/// `TRIAL_SPAN`) stays within one of `fair` up to `to`, ms after `from`.
pub(super) fn settled_within(m: &Mesh, fair: usize, from: u64, to: u64) -> Option<u64> {
    let mut t = from;
    let mut since = None;
    while t + 1_000 <= to {
        let worst = m
            .rungs
            .iter()
            .filter(|(at, ..)| (t.saturating_sub(4_000)..t + 1_000).contains(at))
            .map(|(_, r, ..)| *r)
            .max()
            .unwrap_or(usize::MAX);
        let near = worst.abs_diff(fair) <= 1 && worst != usize::MAX;
        match (near, since) {
            (true, None) => since = Some(t),
            (false, _) => since = None,
            _ => {}
        }
        t += 1_000;
    }
    since.map(|at| at - from)
}

fn row(m: &Mesh, up: u64, w: usize, case: More, secs: u64) -> String {
    let end = secs * 1000;
    let voice = |i: usize, from: u64, to: u64| m.voice(i, from, to).1;
    let others_p90 = (1..w).map(|i| voice(i, 30_000, end)).max().unwrap_or(0);
    let (q50, q95, _) = m.queue(60_000, end);
    let base = format!(
        "r{:<2} settled {:.1}/min | others' voice p90 {others_p90:>3} | queue {q50}/{q95} ms | moved {:?}{}",
        settled_mode(m, 60_000, end),
        m.settled_changes(60_000, end),
        moved(m),
        if m.fan.starved() { " STARVED" } else { "" },
    );
    let extra = match case {
        More::Switch { .. } => {
            let (t_fps, _) = m.video(0, 10_000, ON_STAGE, true);
            format!(
                " | v0: T {t_fps:.2} fps, first H +{:?}, voice p90 {} as it opened / {} after, held others under fair {} ms; fair r{} with it",
                first_full(m, 0, ON_STAGE),
                voice(0, ON_STAGE, ON_STAGE + 10_000),
                voice(0, ON_STAGE + 30_000, OFF_STAGE),
                held_under(m, 0, fair(up, w, 0), ON_STAGE, ON_STAGE + 30_000),
                fair(up, w, 0),
            )
        }
        More::Rejoin { gap, .. } => {
            let back = DROP_AT + gap;
            format!(
                " | v0 back: first H +{:?}, voice p90 {} in 10 s / {} after, held others under fair {} ms, layer {:?}",
                first_full(m, 0, back),
                voice(0, back, back + 10_000),
                voice(0, back + 30_000, end),
                held_under(m, 0, fair(up, w, 0), back, back + 30_000),
                m.fan.viewer(0).map(|v| v.layer()),
            )
        }
        More::Dip { pct, len } if len > 10_000 => {
            let low = up * pct / 100;
            let after = (EVENT_AT + len).min(end);
            format!(
                " | at {}k: fair r{}, settled within 1 +{:?} ms, starved +{:?} ms, voice p90 {} from +5 s{}",
                low / 1000,
                fair(low, w, 0),
                settled_within(m, fair(low, w, 0), EVENT_AT, after),
                m.logged("STARVED", EVENT_AT).map(|at| at - EVENT_AT),
                (0..w)
                    .map(|i| voice(i, EVENT_AT + 5_000, after))
                    .max()
                    .unwrap_or(0),
                if after < end {
                    format!(
                        "; back: within 1 of fair r{} +{:?} ms",
                        fair(up, w, 0),
                        back_within(m, fair(up, w, 0), after)
                    )
                } else {
                    String::new()
                }
            )
        }
        More::Episodes { len, .. } => {
            let last = EPISODES[EPISODES.len() - 1] + len;
            format!(
                " | v0 moved {} times, back on the full stream +{:?} ms after its last bad spell",
                m.fan.viewer(0).map_or(0, |v| v.demoted),
                back_on_full(m, 0, last),
            )
        }
        More::Dip { len, .. } => format!(
            " | back within 1 of fair r{} +{:?} ms after",
            fair(up, w, 0),
            back_within(m, fair(up, w, 0), EVENT_AT + len)
        ),
        More::Flaky { .. } => {
            let others: Vec<String> = (1..w)
                .map(|i| {
                    let (h, _) = m.video(i, 60_000, end, false);
                    let (t, _) = m.video(i, 60_000, end, true);
                    format!("v{i} H {h:.1} T {t:.2}")
                })
                .collect();
            format!(
                " | v0 moved +{:?} ms after {}; held {} ms in all | from 60 s: {}",
                moved_at(m, 0, FLAKY_FROM),
                FLAKY_FROM / 1000,
                m.pairs[0].held_ms,
                others.join(", ")
            )
        }
        _ => String::new(),
    };
    format!("W{w} {:>4.1}M {base}{extra}", up as f64 / 1e6)
}

#[test]
#[ignore = "tables: cargo test --release -p client-core --lib fan3::survey -- --ignored --nocapture (CASES=switch,slowswitch,flip300,flip2000,rejoin,slowrejoin,dip,outage2,outage6,loss2,stalls)"]
fn survey() {
    let rules = rules_by_name(std::env::var("RULES").as_deref().unwrap_or("default"));
    let cases = std::env::var("CASES")
        .unwrap_or("switch,slowswitch,rejoin,slowrejoin,dip,outage6,loss2,stalls".into());
    let seed = std::env::var("SEED")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .map_or(SEEDS[0], |i| SEEDS[i % SEEDS.len()]);
    for name in cases.split(',') {
        let case = More::by_name(name);
        let secs = match case {
            More::Episodes { .. } => 480,
            // (Long enough for the refusal's retry after the uplink is back.)
            More::Dip { len: 60_000, .. } => 240,
            _ => 150,
        };
        eprintln!("── {} ──", case.name());
        for w in [2usize, 4, 7] {
            for up in [3_000_000u64, 10_000_000, 20_000_000] {
                let m = more(up, w, rules, case, secs, seed);
                eprintln!("{}", row(&m, up, w, case, secs));
            }
        }
    }
}

/// A room: `members`, of whom the first `sharers` share — each on `up`, one starting every
/// second from 2 s — and every member with the earliest-started share not its own on its
/// stage (the page's default), the rest as thumbnails.
pub(super) fn room(members: usize, sharers: usize, up: u64, rules: Rules, seed: u32) -> Room {
    let ids: Vec<usize> = (0..sharers).collect();
    let mut r = Room::new(members, &ids, &vec![up; sharers], rules);
    r.reseed(seed);
    for member in 0..members {
        let staged = (0..sharers).find(|k| ids[*k] != member);
        r.stage(member, staged, 0);
    }
    for k in 0..sharers {
        r.run(2_000 + 1_000 * k as u64);
        r.share(k);
    }
    r
}

/// One line per share of a room over `[from, to)`: its rung and who watches it how, and
/// per viewer its voice, full-stream and thumbnail frame rates.
pub(super) fn room_rows(r: &Room, from: u64, to: u64) -> Vec<String> {
    let mut rows = Vec::new();
    for (k, m) in r.shares.iter().enumerate() {
        let (_, mode) = m.rung_changes(from, to);
        let rung = SCREEN_LADDER[mode];
        let viewers: Vec<String> = (0..m.pairs.len())
            .map(|i| {
                let member = r.member(k, i);
                let layer = m.fan.viewer(i as u32).map_or(Layer::None, |v| v.layer());
                format!(
                    "m{member}:{} voice {} H {:.1} T {:.2}",
                    match layer {
                        Layer::Full => "H",
                        Layer::Thumb => "T",
                        Layer::None => "-",
                    },
                    m.voice(i, from, to).1,
                    m.video(i, from, to, false).0,
                    m.video(i, from, to, true).0,
                )
            })
            .collect();
        rows.push(format!(
            "share {k} (m{}): r{mode} ({}k@{}) settled {:.1}/min queue p95 {} ms moved {:?} | {}",
            r.sharers[k],
            rung.bitrate / 1000,
            rung.fps,
            m.settled_changes(from, to),
            m.queue(from, to).1,
            moved(m),
            viewers.join(" | ")
        ));
    }
    rows
}

#[test]
#[ignore = "tables: cargo test --release -p client-core --lib fan3::survey_rooms -- --ignored --nocapture"]
fn survey_rooms() {
    let rules = rules_by_name(std::env::var("RULES").as_deref().unwrap_or("default"));
    for (members, sharers) in [(3usize, 1usize), (3, 2), (3, 3), (4, 3), (5, 2), (8, 3)] {
        for up in [3_000_000u64, 10_000_000] {
            let mut r = room(members, sharers, up, rules, SEEDS[0]);
            r.run(120_000);
            eprintln!(
                "── {members} members, {sharers} sharing, {} Mb/s up each ──",
                up / 1_000_000
            );
            for line in room_rows(&r, 60_000, 120_000) {
                eprintln!("  {line}");
            }
        }
    }
}

#[test]
#[ignore = "a trace to read: MESH_TRACE=1 CASE=<name> W= UP= SEED= SECS="]
fn trace() {
    let env = |k: &str| std::env::var(k).ok().and_then(|v| v.parse::<u64>().ok());
    let rules = rules_by_name(std::env::var("RULES").as_deref().unwrap_or("default"));
    let case = More::by_name(std::env::var("CASE").as_deref().unwrap_or("switch"));
    let (w, up) = (
        env("W").unwrap_or(4) as usize,
        env("UP").unwrap_or(10_000_000),
    );
    let seed = SEEDS[env("SEED").unwrap_or(0) as usize % SEEDS.len()];
    let secs = env("SECS").unwrap_or(150);
    let m = more(up, w, rules, case, secs, seed);
    if secs > 90 {
        eprintln!("{}", row(&m, up, w, case, secs));
    }
    for s in 0..secs {
        let (t, _) = m.video(0, s * 1000, s * 1000 + 1000, true);
        let (h, _) = m.video(0, s * 1000, s * 1000 + 1000, false);
        eprint!("{s}:{t:.0}/{h:.0} ");
    }
    eprintln!();
    for (at, line) in &m.log {
        eprintln!("  {at:>6} {line}");
    }
}
