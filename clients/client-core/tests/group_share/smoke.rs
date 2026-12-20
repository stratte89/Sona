//! The smoke test — the first thing to run on the real engine, since the Fan's
//! rules were only ever run in a model without congestion control, relay queues or encoder
//! timing:
//!
//! * a sharer and two viewers through a shaped *shared* uplink at 3 and 10 Mb/s — the model
//!   says r6 (800k@15) and r1–r2, the voice within 50 ms of a voice-only call;
//! * then one viewer's downlink cut to 300 kb/s — moved to thumbnails within ~5–15 s, the
//!   other back at its fair rung;
//! * then a third viewer joining at 30 s — counted within ~3–10 s, nobody under fair.
//!
//! On QUIC and WebSocket. Each prints the sharer's account lines (the Fan's diag per second:
//! per pair verified rate, rung, pace, `quiet`, holds, trials; counted set, binding viewer,
//! starvation; per pair the transport's refusals, waiting, hold starts) and checks the two
//! things the model assumed of real legs: that the pairs' holds on one uplink queue begin
//! within 500 ms of each other (Fan rule 5), and how far apart one frame's copies reach
//! their pacers (rule 1).
//!
//! ```text
//! cargo test --release -p client-core --test group_share -- --ignored --nocapture smoke_
//! SMOKE=quic|ws   (one transport)
//! ```

use super::baseline::home;
use super::engine::GroupMedia;
use super::look::{
    fan_rungs, first_full, full, notes, settled_changes_per_min, share_lines, shown, thumbs,
    viewer_line,
};
use super::mesh::{run_mesh, Action, MemberSpec, MeshOutcome, MeshSpec, Via};
use super::parity::recorded;
use super::riglock;

/// Voice and the share's sound per pair, bits a second, as [`fair_rung`] reckons them.
const VOICE_BPS: f64 = 128_000.0;

/// The rung (index on the screen ladder) expected for `w` viewers of one share among `n`
/// members on an uplink of `up`: 85 % of it, less every pair's voice, shared among the
/// copies — and never above 3 Mb/s @ 20 (r2): the rungs at thirty frames a second are for a
/// source and an encoder that keep up with them, which this reckoning does not count on.
pub fn fair_rung(n: usize, w: usize, up: u64) -> usize {
    let each = (0.85 * up as f64 - (n - 1) as f64 * VOICE_BPS) / w.max(1) as f64;
    client_core::media::uplink::SCREEN_LADDER
        .iter()
        .position(|r| r.bitrate as f64 <= each)
        .unwrap_or(client_core::media::uplink::SCREEN_LADDER.len() - 1)
        .max(2)
}

/// The transports to run (`SMOKE=quic|ws`).
pub fn transports() -> Vec<Via> {
    match std::env::var("SMOKE").as_deref() {
        Ok("quic") => vec![Via::Quic],
        Ok("ws") => vec![Via::WebSocket],
        _ => vec![Via::Quic, Via::WebSocket],
    }
}

/// When each pair's holds began, ms since the share began, from the sharer's pair lines.
pub fn hold_starts(out: &MeshOutcome, sharer: usize) -> Vec<(String, u32)> {
    let mut starts = Vec::new();
    for (_, line) in &out.members[sharer].stats {
        if !line.starts_with("group share pairs") {
            continue;
        }
        for pair in line.split(" | ").skip(1) {
            let who = pair.split(':').next().unwrap_or("").to_string();
            let Some(i) = pair.find("holds began at [") else {
                continue;
            };
            let list = &pair[i + 16..];
            let list = &list[..list.find(']').unwrap_or(0)];
            for ms in list.split(", ").filter_map(|m| m.trim().parse().ok()) {
                starts.push((who.clone(), ms));
            }
        }
    }
    starts.sort_by_key(|(_, ms)| *ms);
    starts
}

/// Holds that began with no other pair's within `within` ms of them (only for shares with
/// more than one pair holding at all): `(pair, ms)`.
pub fn lone_holds(starts: &[(String, u32)], within: u32) -> Vec<(String, u32)> {
    starts
        .iter()
        .filter(|(who, ms)| {
            !starts
                .iter()
                .any(|(w, m)| w != who && m.abs_diff(*ms) <= within)
        })
        .cloned()
        .collect()
}

/// The copies' spread, from the pair lines: `(mean µs, worst µs)` over the call.
pub fn copy_spread(out: &MeshOutcome, sharer: usize) -> (u64, u64) {
    let (mut sum, mut n, mut worst) = (0u64, 0u64, 0u64);
    for (_, line) in &out.members[sharer].stats {
        let Some(i) = line.find("reached their pacers ") else {
            continue;
        };
        let nums: Vec<u64> = line[i..]
            .split(|c: char| !c.is_ascii_digit())
            .filter_map(|t| t.parse().ok())
            .take(3)
            .collect();
        if let [mean, max, frames] = nums[..] {
            sum += mean * frames;
            n += frames;
            worst = worst.max(max);
        }
    }
    (sum / n.max(1), worst)
}

/// A sharer and `viewers` watchers at full quality on uplinks of `up`; optional extra plan.
fn call(via: Via, up: u64, viewers: usize, secs: u64) -> (MeshSpec, std::sync::Arc<GroupMedia>) {
    let engine = GroupMedia::new();
    let members = (0..=viewers)
        .map(|i| MemberSpec::new(engine.clone(), home(i, up)))
        .collect();
    let spec = MeshSpec::new(via, members, secs).at(2_000, Action::Share(0, true));
    (spec, engine)
}

/// Print what the sharer and its viewers saw over a window; the settled rung and changes.
fn account(out: &MeshOutcome, viewers: &[usize], w: (u32, u32)) -> (usize, f64) {
    for line in share_lines(out, 0, (0, u32::MAX)) {
        eprintln!("{line}");
    }
    for &v in viewers {
        eprintln!("{}", viewer_line(out, v, 0, w));
    }
    eprintln!("{}", out.table(w));
    let rungs: Vec<(u32, usize)> = fan_rungs(out, 0);
    let settled = rungs
        .iter()
        .filter(|(at, _)| (w.0..w.1).contains(at))
        .map(|(_, r)| *r)
        .max()
        .unwrap_or(usize::MAX);
    (settled, settled_changes_per_min(&rungs, w))
}

/// Part 1: a shared uplink at 3 and 10 Mb/s.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "release smoke test: -- --ignored --nocapture smoke_"]
async fn smoke_shared_uplink() {
    let mut table = Vec::new();
    for via in transports() {
        for up in [3_000_000u64, 10_000_000] {
            let _rig = riglock::take(&format!("group_share smoke {via:?} {up}")).await;
            let (spec, _) = call(via, up, 2, 60);
            let out = run_mesh(spec).await;
            let w = (30_000, 59_500);
            let (rung, per_min) = account(&out, &[1, 2], w);
            let fair = fair_rung(3, 2, up);
            let base = recorded(3, via, up / 1000).unwrap();
            let p90 = out.voices(w).iter().map(|v| v.p90).max().unwrap_or(0);
            let q95 = out.up_queue(0, w).0;
            let starts = hold_starts(&out, 0);
            let lone = lone_holds(&starts, 500);
            let (mean, worst) = copy_spread(&out, 0);
            let fps: Vec<String> = [1, 2]
                .iter()
                .map(|&v| {
                    let f = full(&shown(&out, v, 0, w));
                    format!("{:.1}", f.len() as f64 * 1000.0 / (w.1 - w.0) as f64)
                })
                .collect();
            let row = format!(
                "| {via:?} | {} Mb/s | model r{fair} | settled r{rung} ({per_min:.1} changes/min) | H fps {} | voice p90 {p90} (baseline {base}) | queue p95 {q95:.0} ms | holds {} ({} alone) | copies {mean}/{worst} µs |",
                up / 1_000_000,
                fps.join("/"),
                starts.len(),
                lone.len(),
            );
            eprintln!("{row}\nholds: {starts:?}");
            table.push(row.clone());
            assert!(rung <= fair + 1, "{row}");
            assert!(p90 <= base + 50, "{row}");
        }
    }
    eprintln!("{}", table.join("\n"));
}

/// Part 2: one viewer's downlink cut to 300 kb/s at 30 s.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "release smoke test: -- --ignored --nocapture smoke_"]
async fn smoke_slow_viewer() {
    let mut table = Vec::new();
    for via in transports() {
        for up in [3_000_000u64, 10_000_000] {
            let _rig = riglock::take(&format!("group_share smoke slow {via:?} {up}")).await;
            let (spec, _) = call(via, up, 2, 75);
            let spec = spec.at(30_000, Action::Down(2, Some(300_000)));
            let out = run_mesh(spec).await;
            // Moved: its share served reduced, and full frames stopping for thumbnails.
            let moved = notes(&out, 2, (30_000, 75_000))
                .into_iter()
                .find(|(_, n)| n.contains("Serving") && n.contains("reduced: true"))
                .map(|(at, _)| at);
            // The other, 10 s after the move.
            let after = moved.unwrap_or(50_000) + 10_000;
            let (rung, _) = account(&out, &[1, 2], (after, 74_500));
            let fair = fair_rung(3, 1, up);
            let t = thumbs(&shown(&out, 2, 0, (55_000, 74_500))).len();
            let row = format!(
                "| {via:?} | {} Mb/s | slow viewer moved at {} | its thumbnails 55–75 s: {t} | other viewer settled r{rung} (fair alone r{fair}) |",
                up / 1_000_000,
                moved.map_or("never".into(), |at| format!("+{:.1} s", (at - 30_000) as f64 / 1000.0)),
            );
            eprintln!("{row}");
            table.push(row.clone());
            assert!(moved.is_some_and(|at| at <= 30_000 + 20_000), "{row}");
            assert!(rung <= fair + 1, "{row}");
        }
    }
    eprintln!("{}", table.join("\n"));
}

/// Part 3: a third viewer joins at 30 s.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "release smoke test: -- --ignored --nocapture smoke_"]
async fn smoke_joiner() {
    let mut table = Vec::new();
    for via in transports() {
        for up in [3_000_000u64, 10_000_000] {
            let _rig = riglock::take(&format!("group_share smoke join {via:?} {up}")).await;
            let engine = GroupMedia::new();
            let members = (0..4)
                .map(|i| {
                    let m = MemberSpec::new(engine.clone(), home(i, up));
                    if i == 3 {
                        m.joins_at(30_000)
                    } else {
                        m
                    }
                })
                .collect();
            let spec = MeshSpec::new(via, members, 60).at(2_000, Action::Share(0, true));
            let out = run_mesh(spec).await;
            let joined = out.members[3].stints[0].0;
            let (rung, _) = account(&out, &[1, 2, 3], (joined + 15_000, 59_500));
            let first = first_full(&out, 3, 0, joined);
            // Counted: the sharer's Fan lists it (`counted [..]`, its Fan id is 2).
            let counted = out.members[0]
                .stats
                .iter()
                .filter(|(at, _)| *at >= joined)
                .find(|(_, l)| {
                    l.contains("fan r")
                        && l.split("counted [")
                            .nth(1)
                            .is_some_and(|c| c[..c.find(']').unwrap_or(0)].contains('2'))
                })
                .map(|(at, _)| *at);
            let fair = fair_rung(4, 3, up);
            let row = format!(
                "| {via:?} | {} Mb/s | joiner's first full frame +{} ms | counted +{} ms | settled r{rung} (fair r{fair}) |",
                up / 1_000_000,
                first.map_or(-1, |f| (f - joined) as i64),
                counted.map_or(-1, |c| (c - joined) as i64),
            );
            eprintln!("{row}");
            table.push(row.clone());
            assert!(rung <= fair + 1, "{row}");
        }
    }
    eprintln!("{}", table.join("\n"));
}
