//! The group media engine's release gates (voice among them: every pair's voice p90 at most
//! the voice-only baseline of the same cell + 30 ms), each a call or two through shaped
//! networks:
//!
//! ```text
//! cargo test --release -p client-core --test group_share -- --ignored --nocapture gate_ --test-threads=1
//! ```
//!
//! How each wording is read is at the gate. Throughout: a frame wider than 480 px is the
//! full stream (H), one at most that a thumbnail (T); "the fps floor for its rung" is 60 % of
//! the rung's frame rate and never under 3 (the 1:1 gates' own reading: 12 at the 20 fps
//! rungs, `share_uplink.rs`; "after ≥ 0.6 × before" for a disturbed share).

use std::sync::Arc;

use client_core::groupshare::api::Layer;
use client_core::media::uplink::SCREEN_LADDER;

use super::baseline::home;
use super::engine::GroupMedia;
use super::look::{
    fan_rungs, first_full, fps, full, notes, settled_changes_per_min, share_lines, shown, thumbs,
    viewer_line,
};
use super::mesh::{run_mesh, Action, MemberSpec, MeshOutcome, MeshSpec, Via, Voice069};
use super::parity::recorded;
use super::riglock;
use super::smoke::{fair_rung, transports};

/// What the voice gate allows over the voice-only baseline of the same cell, ms.
const VOICE_OVER_MS: u32 = 30;
/// Calls the voice is judged on run this long, and are judged from 45 s on: in steady state,
/// as the model judged it (`uplink/tests/fangates.rs`: 60–180 s). A share's first half
/// minute is its opening climb — a joint trial refused every few seconds, each one a moment
/// of every pair's voice late (`TRIAL_WAIT` doubles at each refusal, so they thin out).
pub const STEADY_SECS: u64 = 90;

/// The steady-state window of a [`STEADY_SECS`] call.
pub fn steady() -> (u32, u32) {
    (45_000, STEADY_SECS as u32 * 1000 - 500)
}

/// `n` members on the engine on uplinks of `up`; `thumb[i]`: member `i`'s page shows every
/// share but `stage`'s as a thumbnail (and `stage`'s on stage).
pub fn members(n: usize, up: u64, engine: &Arc<GroupMedia>) -> Vec<MemberSpec> {
    (0..n)
        .map(|i| MemberSpec::new(engine.clone(), home(i, up)))
        .collect()
}

/// Member `viewer`'s page: `stage` on stage, every other member's share a thumbnail.
pub fn stage(engine: &GroupMedia, viewer: usize, stage: usize, n: usize) {
    for owner in (0..n).filter(|&o| o != viewer) {
        let layer = if owner == stage {
            Layer::Full
        } else {
            Layer::Thumb
        };
        engine.show(viewer, owner, layer);
    }
}

/// The rung the sharer's Fan settled at in a window (the worst of its lines).
pub fn settled_rung(out: &MeshOutcome, sharer: usize, w: (u32, u32)) -> usize {
    fan_rungs(out, sharer)
        .iter()
        .filter(|(at, _)| (w.0..w.1).contains(at))
        .map(|(_, r)| *r)
        .max()
        .unwrap_or(usize::MAX)
}

/// The fps floor for a rung (see the module doc).
pub fn fps_floor(rung: usize) -> f64 {
    (SCREEN_LADDER[rung.min(SCREEN_LADDER.len() - 1)].fps as f64 * 0.6).max(3.0)
}

/// Every pair's voice p90 in `w` against the recorded voice-only baseline for `n` members
/// on `up`: the breaches.
pub fn voice_over(out: &MeshOutcome, n: usize, via: Via, up: u64, w: (u32, u32)) -> Vec<String> {
    // (The grid has 3, 5 and 8 members: another count is held to the worse of the cells
    // either side of it.)
    let base = recorded(n, via, up / 1000)
        .or_else(|| {
            let below = (3..n).rev().find_map(|m| recorded(m, via, up / 1000));
            let above = (n..=8).find_map(|m| recorded(m, via, up / 1000));
            below.max(above)
        })
        .expect("a recorded cell");
    out.voices(w)
        .iter()
        .filter(|v| v.p90 > base + VOICE_OVER_MS || v.clicks + 2 < ((w.1 - w.0) / 1000) as usize)
        .map(|v| {
            format!(
                "m{}>m{}: p90 {} ms (baseline {base}), {} clicks",
                v.from, v.to, v.p90, v.clicks
            )
        })
        .collect()
}

/// Each member's voice tick in `w`: breaches of "p99 ≤ 5 ms, ≤ 1 % of ticks over 5 ms late"
/// (the 1:1 tick gate's reading of "no worse than a voice call").
pub fn tick_over(out: &MeshOutcome, w: (u32, u32)) -> Vec<String> {
    (0..out.n())
        .filter(|&m| out.present(m, w.0, w.1))
        .filter_map(|m| {
            let t = out.tick(m, w)?;
            (t.p99 > 5.0 || t.over5 > 0.01).then(|| {
                format!(
                    "m{m}: tick p99 {:.1} ms, {:.1} % over 5 ms (worst {:.0})",
                    t.p99,
                    t.over5 * 100.0,
                    t.worst
                )
            })
        })
        .collect()
}

fn print(out: &MeshOutcome, sharer: usize, viewers: &[usize], w: (u32, u32)) {
    for line in share_lines(out, sharer, (0, u32::MAX)) {
        eprintln!("{line}");
    }
    for &v in viewers {
        eprintln!("{}", viewer_line(out, v, sharer, w));
    }
    eprintln!("{}", out.table(w));
}

/// Per-viewer delivery: two viewers on stage get the full stream at the fps floor of the
/// rung the share settled on, a third gets thumbnails at ≥ 0.8 a second; the sharer's
/// uplink queue p95 ≤ 300 ms once settled (the uplink budget, at 3 and 10 Mb/s).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "release gate: -- --ignored --nocapture gate_"]
async fn gate_each_viewer_gets_its_layer_within_the_uplink_budget() {
    let mut bad = Vec::new();
    for via in transports() {
        for up in [3_000_000u64, 10_000_000] {
            let _rig = riglock::take(&format!("gate layers {via:?} {up}")).await;
            let engine = GroupMedia::new();
            engine.show(3, 0, Layer::Thumb);
            let spec =
                MeshSpec::new(via, members(4, up, &engine), 45).at(2_000, Action::Share(0, true));
            let out = run_mesh(spec).await;
            let w = (20_000, 44_500);
            print(&out, 0, &[1, 2, 3], w);
            let rung = settled_rung(&out, 0, w);
            let floor = fps_floor(rung);
            for v in [1, 2] {
                let h = full(&shown(&out, v, 0, w));
                let f = fps(&h, w.1 - w.0);
                eprintln!("{via:?} {up}: m{v} H {f:.1} fps, rung r{rung} floor {floor:.1}");
                if f < floor {
                    bad.push(format!(
                        "{via:?} {up}: m{v} H {f:.1} fps < {floor:.1} (r{rung})"
                    ));
                }
            }
            let t = thumbs(&shown(&out, 3, 0, w));
            let tf = fps(&t, w.1 - w.0);
            if tf < 0.8 || !full(&shown(&out, 3, 0, w)).is_empty() {
                bad.push(format!("{via:?} {up}: m3 T {tf:.2} fps"));
            }
            let (q95, qmax) = out.up_queue(0, w);
            eprintln!("{via:?} {up}: sharer queue p95 {q95:.0} ms, max {qmax:.0}; T {tf:.2} fps");
            if q95 > 300.0 {
                bad.push(format!("{via:?} {up}: sharer queue p95 {q95:.0} ms"));
            }
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

/// Focus switch: a viewer watching a share as a thumbnail puts it on stage — the last T frame
/// is there at once (one shown within the second and a half before), and the first full
/// frame is painted within 2 s, p90 over six switches, on 10 Mb/s.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "release gate: -- --ignored --nocapture gate_"]
async fn gate_a_thumbnail_put_on_stage_turns_full_within_two_seconds() {
    let mut bad = Vec::new();
    for via in transports() {
        let _rig = riglock::take(&format!("gate focus {via:?}")).await;
        let engine = GroupMedia::new();
        for v in 1..4 {
            engine.show(v, 0, Layer::Thumb);
        }
        let mut spec = MeshSpec::new(via, members(4, 10_000_000, &engine), 72)
            .at(2_000, Action::Share(0, true));
        // On stage at 10/15/20 s, back to thumbnails at 26 s (let go 20 s later), on stage
        // again at 50/55/60 s.
        let mut switches = Vec::new();
        for (k, v) in (1..4).enumerate() {
            for at in [10_000 + 5_000 * k as u64, 50_000 + 5_000 * k as u64] {
                let e = engine.clone();
                spec = spec.at(
                    at,
                    Action::Call(Arc::new(move |_| e.show(v, 0, Layer::Full))),
                );
                switches.push((v, at as u32));
            }
            let e = engine.clone();
            spec = spec.at(
                26_000,
                Action::Call(Arc::new(move |_| e.show(v, 0, Layer::Thumb))),
            );
        }
        let out = run_mesh(spec).await;
        print(&out, 0, &[1, 2, 3], (5_000, 71_500));
        let mut waits = Vec::new();
        for (v, at) in switches {
            let before = thumbs(&shown(&out, v, 0, (at.saturating_sub(1_500), at)));
            let first = first_full(&out, v, 0, at).map(|f| f - at);
            eprintln!(
                "{via:?}: m{v} on stage at {at}: T frames in the 1.5 s before {}, first full +{first:?} ms",
                before.len()
            );
            if before.is_empty() {
                bad.push(format!(
                    "{via:?}: m{v} at {at}: no thumbnail to put on stage"
                ));
            }
            waits.push(first.unwrap_or(u32::MAX));
        }
        waits.sort_unstable();
        let p90 = waits[((waits.len() - 1) as f64 * 0.9) as usize];
        eprintln!("{via:?}: first full frame after a switch, p90 {p90} ms ({waits:?})");
        if p90 > 2_000 {
            bad.push(format!(
                "{via:?}: first full frame p90 {p90} ms ({waits:?})"
            ));
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

/// Voice with one share and with three at once: every pair's p90 within 30 ms of the
/// voice-only baseline of its cell, every member's tick as punctual as a voice call's.
/// Five members on 10 Mb/s; each viewer stages one share (the first sharer's), the rest as
/// thumbnails, as the page does.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "release gate: -- --ignored --nocapture gate_"]
async fn gate_voice_is_unaffected_by_one_or_three_shares() {
    let mut bad = Vec::new();
    for via in transports() {
        for sharers in [1usize, 3] {
            let _rig = riglock::take(&format!("gate voice {via:?} {sharers}")).await;
            let up = 10_000_000;
            let engine = GroupMedia::new();
            for v in 0..5 {
                stage(&engine, v, if v == 0 { 1 } else { 0 }, 5);
            }
            let mut spec = MeshSpec::new(via, members(5, up, &engine), STEADY_SECS);
            for s in 0..sharers {
                spec = spec.at(2_000 + 500 * s as u64, Action::Share(s, true));
            }
            let out = run_mesh(spec).await;
            let w = steady();
            print(&out, 0, &[1, 2], w);
            let over = voice_over(&out, 5, via, up, w);
            let ticks = tick_over(&out, w);
            eprintln!("{via:?} {sharers} share(s): voice {over:?} tick {ticks:?}");
            bad.extend(over.into_iter().map(|b| format!("{via:?} {sharers}: {b}")));
            bad.extend(ticks.into_iter().map(|b| format!("{via:?} {sharers}: {b}")));
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

/// Mixed versions: a member on 0.1.69 among four on the engine, two of whom share. It hears
/// everyone and is heard on time; every leg to it carried voice frames and nothing else (no
/// control cell, no share sound, no video path — the engines' own account — and a voice
/// leg's bytes on the wire); its voice to the others is as a voice-only call's.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "release gate: -- --ignored --nocapture gate_"]
async fn gate_a_member_on_0_1_69_gets_voice_from_all_and_nothing_else() {
    let mut bad = Vec::new();
    for via in transports() {
        let _rig = riglock::take(&format!("gate mixed {via:?}")).await;
        let up = 10_000_000;
        let engine = GroupMedia::new();
        // The page: m0's share on everyone's stage (m0's own: m1's), the other a thumbnail.
        for v in 0..4 {
            stage(&engine, v, if v == 0 { 1 } else { 0 }, 4);
        }
        let old = 4;
        let members: Vec<MemberSpec> = (0..5)
            .map(|i| {
                if i == old {
                    MemberSpec::new(Arc::new(Voice069), home(i, up))
                } else {
                    MemberSpec::new(engine.clone(), home(i, up))
                }
            })
            .collect();
        let spec = MeshSpec::new(via, members, STEADY_SECS)
            .at(2_000, Action::Share(0, true))
            .at(2_500, Action::Share(1, true))
            .at(
                3_000,
                Action::Call(Arc::new(|c| {
                    c.members[0]
                        .toggles
                        .screen_audio_on
                        .store(true, std::sync::atomic::Ordering::Relaxed)
                })),
            );
        let out = run_mesh(spec).await;
        let w = steady();
        print(&out, 0, &[1, 2, 3], w);
        bad.extend(
            voice_over(&out, 5, via, up, w)
                .into_iter()
                .map(|b| format!("{via:?}: {b}")),
        );
        for m in 0..4 {
            let leg = out.members[m]
                .stats
                .iter()
                .find(|(_, l)| l.starts_with(&format!("group leg to m{old}:")))
                .map(|(_, l)| l.clone())
                .unwrap_or_default();
            eprintln!("{via:?} m{m}: {leg}");
            if !leg.contains(" 0 control cells, 0 share-audio cells; voice only (no video path)") {
                bad.push(format!("{via:?}: m{m}'s leg to the 0.1.69 member: {leg:?}"));
            }
            let (up_bps, _) = out.leg_bps(m, old, w);
            let kbps = up_bps / 1000.0;
            if !(100.0..=180.0).contains(&kbps) {
                bad.push(format!("{via:?}: m{m}>m{old} carried {kbps:.0} kb/s"));
            }
        }
        // The capable viewers did get both shares (the call was a real one).
        if full(&shown(&out, 2, 0, w)).is_empty() {
            bad.push(format!("{via:?}: m2 saw nothing of m0's share"));
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

/// A slow viewer (its downlink 1 Mb/s, or 300 kb/s) among two healthy ones on a 3 Mb/s
/// uplink is moved to the thumbnail within 40 s of the share's start (read as: the drag
/// clock starts once the opening has climbed far enough for the gap to exist), and the others
/// are back within a rung of their fair rung 10 s after.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "release gate: -- --ignored --nocapture gate_"]
async fn gate_a_slow_viewer_is_moved_and_the_rest_recover() {
    let mut bad = Vec::new();
    for via in transports() {
        for slow in [1_000_000u64, 300_000] {
            let _rig = riglock::take(&format!("gate slow {via:?} {slow}")).await;
            let up = 3_000_000;
            let engine = GroupMedia::new();
            let mut ms = members(4, up, &engine);
            ms[3].link.down.bps = Some(slow);
            let spec = MeshSpec::new(via, ms, 70).at(2_000, Action::Share(0, true));
            let out = run_mesh(spec).await;
            let moved = notes(&out, 3, (2_000, 70_000))
                .into_iter()
                .find(|(_, n)| n.contains("Serving") && n.contains("reduced: true"))
                .map(|(at, _)| at);
            let after = moved.unwrap_or(42_000) + 10_000;
            let w = (after, 69_500);
            print(&out, 0, &[1, 2, 3], w);
            let rung = settled_rung(&out, 0, w);
            let fair = fair_rung(4, 2, up);
            eprintln!(
                "{via:?} slow {slow}: moved at {moved:?} (share began at 2000), then r{rung} (fair r{fair})"
            );
            if moved.is_none_or(|at| at > 2_000 + 40_000) {
                bad.push(format!("{via:?} {slow}: moved at {moved:?}"));
            }
            if rung > fair + 1 {
                bad.push(format!("{via:?} {slow}: the rest at r{rung}, fair r{fair}"));
            }
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

/// Joint load: four viewers on one 10 Mb/s uplink hold a steady share — at most two settled
/// rung changes a minute from 40 s to 120 s.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "release gate: -- --ignored --nocapture gate_"]
async fn gate_four_viewers_on_one_uplink_hold_a_steady_rung() {
    let mut bad = Vec::new();
    for via in transports() {
        for up in [3_000_000u64, 10_000_000] {
            let _rig = riglock::take(&format!("gate steady {via:?} {up}")).await;
            let engine = GroupMedia::new();
            let spec =
                MeshSpec::new(via, members(5, up, &engine), 120).at(2_000, Action::Share(0, true));
            let out = run_mesh(spec).await;
            let w = (40_000, 119_500);
            print(&out, 0, &[1], w);
            let per_min = settled_changes_per_min(&fan_rungs(&out, 0), w);
            let rung = settled_rung(&out, 0, w);
            let fair = fair_rung(5, 4, up);
            eprintln!("{via:?} {up}: {per_min:.1} settled changes/min, r{rung} (fair r{fair})");
            if per_min > 2.0 {
                bad.push(format!(
                    "{via:?} {up}: {per_min:.1} settled rung changes/min"
                ));
            }
            if rung > fair + 1 {
                bad.push(format!("{via:?} {up}: r{rung} against fair r{fair}"));
            }
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

/// Eight members (seven viewers of one share) on 10 Mb/s uplinks: the share within a rung of
/// fair at its fps floor to every viewer, every pair's voice within 30 ms of the voice-only
/// baseline for eight.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "release gate: -- --ignored --nocapture gate_"]
async fn gate_eight_members_watch_one_share() {
    let mut bad = Vec::new();
    for via in transports() {
        let _rig = riglock::take(&format!("gate eight {via:?}")).await;
        let up = 10_000_000;
        let engine = GroupMedia::new();
        let spec = MeshSpec::new(via, members(8, up, &engine), STEADY_SECS)
            .at(2_000, Action::Share(0, true));
        let out = run_mesh(spec).await;
        let w = steady();
        print(&out, 0, &[1, 7], w);
        let rung = settled_rung(&out, 0, w);
        let fair = fair_rung(8, 7, up);
        if rung > fair + 1 {
            bad.push(format!("{via:?}: r{rung} against fair r{fair}"));
        }
        for v in 1..8 {
            let f = fps(&full(&shown(&out, v, 0, w)), w.1 - w.0);
            if f < fps_floor(rung) {
                bad.push(format!("{via:?}: m{v} {f:.1} fps at r{rung}"));
            }
        }
        bad.extend(
            voice_over(&out, 8, via, up, w)
                .into_iter()
                .map(|b| format!("{via:?}: {b}")),
        );
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

/// When `m` was told `peer`'s share went off (its `video_off`) at or after `after`.
pub fn video_off_at(out: &MeshOutcome, m: usize, peer: usize, after: u32) -> Option<u32> {
    let key = format!("m{peer}");
    out.members[m]
        .frames
        .offs
        .lock()
        .unwrap()
        .iter()
        .find(|(at, k, _)| *at >= after && *k == key)
        .map(|(at, ..)| *at)
}

/// Whether `m` noted an event naming `what` at or after `after` (the engine's
/// `PeerTrack`/`Serving`/`Viewers`, as text).
pub fn noted(out: &MeshOutcome, m: usize, after: u32, what: &str) -> Option<u32> {
    notes(out, m, (after, u32::MAX))
        .into_iter()
        .find(|(_, n)| n.contains(what))
        .map(|(at, _)| at)
}

/// A share started, stopped and started again: the viewers' tiles come down at the stop
/// (`video_off`, `PeerTrack off`), the sharer's audience is emptied, and the full stream is
/// back within 3 s of the restart.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "release gate: -- --ignored --nocapture gate_"]
async fn gate_a_share_started_stopped_and_started_again() {
    let mut bad = Vec::new();
    for via in transports() {
        let _rig = riglock::take(&format!("gate restart {via:?}")).await;
        let engine = GroupMedia::new();
        let spec = MeshSpec::new(via, members(3, 10_000_000, &engine), 30)
            .at(2_000, Action::Share(0, true))
            .at(12_000, Action::Share(0, false))
            .at(17_000, Action::Share(0, true));
        let out = run_mesh(spec).await;
        print(&out, 0, &[1, 2], (20_000, 29_500));
        for v in [1, 2] {
            let off = video_off_at(&out, v, 0, 12_000);
            let track_off = noted(&out, v, 12_000, "on: false");
            let again = first_full(&out, v, 0, 17_000);
            eprintln!("{via:?} m{v}: off {off:?} / {track_off:?}, full again {again:?}");
            if off.is_none_or(|at| at > 14_000) || track_off.is_none_or(|at| at > 14_000) {
                bad.push(format!(
                    "{via:?}: m{v} not told the share stopped ({off:?}, {track_off:?})"
                ));
            }
            if again.is_none_or(|at| at > 20_000) {
                bad.push(format!("{via:?}: m{v} full stream again at {again:?}"));
            }
            // The new share is opened on what is asked of it — the thumbnail first (the
            // page's focus starts again at the track-on) — not on the last share's `want`:
            // its first `serving` is not the full stream (FS2's "stale full label").
            let first = notes(&out, v, (17_000, 30_000))
                .into_iter()
                .find(|(_, n)| n.starts_with("Serving"));
            eprintln!("{via:?} m{v}: first serving after the restart {first:?}");
            if first
                .as_ref()
                .is_some_and(|(_, n)| n.contains("layer: Full"))
            {
                bad.push(format!("{via:?}: m{v} told {first:?} first"));
            }
            let between = shown(&out, v, 0, (13_000, 17_000));
            if !between.is_empty() {
                bad.push(format!(
                    "{via:?}: m{v} shown {} frames while stopped",
                    between.len()
                ));
            }
        }
        let emptied = notes(&out, 0, (12_000, 17_000))
            .iter()
            .any(|(_, n)| n.contains("Viewers { full: [], thumb: [], limited: [] }"));
        if !emptied {
            bad.push(format!(
                "{via:?}: the sharer's audience not emptied at the stop"
            ));
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

/// The sharer leaves mid-share: every viewer's tile comes down (`video_off`) when its leg
/// ends, and the rest of the call talks on.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "release gate: -- --ignored --nocapture gate_"]
async fn gate_the_sharer_leaving_takes_its_share_down() {
    let mut bad = Vec::new();
    for via in transports() {
        let _rig = riglock::take(&format!("gate sharer leaves {via:?}")).await;
        let engine = GroupMedia::new();
        let spec = MeshSpec::new(via, members(4, 10_000_000, &engine), 25)
            .at(2_000, Action::Share(0, true))
            .at(12_000, Action::Leave(0));
        let out = run_mesh(spec).await;
        print(&out, 0, &[1], (5_000, 12_000));
        for v in 1..4 {
            let off = video_off_at(&out, v, 0, 12_000);
            eprintln!("{via:?} m{v}: video_off at {off:?}");
            if off.is_none_or(|at| at > 14_000) {
                bad.push(format!("{via:?}: m{v} kept m0's share up ({off:?})"));
            }
        }
        let voices = out.voices((15_000, 24_500));
        if voices.iter().any(|v| v.clicks < 7) {
            bad.push(format!(
                "{via:?}: the call stopped talking after the sharer left"
            ));
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

/// A viewer's legs drop (its network dead for 10 s: past the 8 s silence rule) and the pairs
/// are re-made (the shell's pair recovery): the sharer says its share again on the new leg
/// (`PeerTrack on`), what it serves (`Serving`), and the full stream resumes within 4 s of
/// the new legs.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "release gate: -- --ignored --nocapture gate_"]
async fn gate_a_viewer_whose_leg_comes_back_gets_the_share_again() {
    let mut bad = Vec::new();
    for via in transports() {
        let _rig = riglock::take(&format!("gate relink {via:?}")).await;
        let engine = GroupMedia::new();
        let spec = MeshSpec::new(via, members(3, 10_000_000, &engine), 40)
            .at(2_000, Action::Share(0, true))
            .at(12_000, Action::Outage(1, true))
            .at(22_000, Action::Up(1, Some(10_000_000)))
            .at(22_000, Action::Down(1, Some(20_000_000)))
            .at(23_000, Action::Relink(1));
        let out = run_mesh(spec).await;
        print(&out, 0, &[1, 2], (26_000, 39_500));
        let left = out.left_at(1, 0, 12_000);
        let back = out.connected_at(1, 0, 23_000);
        let track = noted(&out, 1, 23_000, "PeerTrack");
        let serving = noted(&out, 1, 23_000, "Serving");
        let again = first_full(&out, 1, 0, 23_000);
        eprintln!(
            "{via:?}: m1 lost m0 at {left:?}, back at {back:?}, PeerTrack {track:?}, Serving {serving:?}, full again {again:?}"
        );
        if left.is_none() || back.is_none() || track.is_none() || serving.is_none() {
            bad.push(format!(
                "{via:?}: left {left:?} back {back:?} track {track:?} serving {serving:?}"
            ));
        }
        if again.is_none_or(|at| at > 23_000 + 4_000) {
            bad.push(format!("{via:?}: full stream again at {again:?}"));
        }
        // The other viewer kept watching throughout.
        let other = full(&shown(&out, 2, 0, (14_000, 22_000)));
        if fps(&other, 8_000) < 3.0 {
            bad.push(format!(
                "{via:?}: m2 {:.1} fps while m1 was away",
                fps(&other, 8_000)
            ));
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

/// Two members start sharing in the same second: every viewer gets the one it stages at full
/// quality and the other as a thumbnail, each sharer the other's on stage; voice within 30 ms
/// of the baseline.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "release gate: -- --ignored --nocapture gate_"]
async fn gate_two_members_start_sharing_in_the_same_second() {
    let mut bad = Vec::new();
    for via in transports() {
        let _rig = riglock::take(&format!("gate two {via:?}")).await;
        let up = 10_000_000;
        let engine = GroupMedia::new();
        for v in 0..4 {
            stage(&engine, v, if v == 0 { 1 } else { 0 }, 4);
        }
        let spec = MeshSpec::new(via, members(4, up, &engine), STEADY_SECS)
            .at(2_000, Action::Share(0, true))
            .at(2_300, Action::Share(1, true));
        let out = run_mesh(spec).await;
        let w = steady();
        print(&out, 0, &[1, 2, 3], w);
        print(&out, 1, &[0, 2, 3], w);
        for (v, on_stage, thumb) in [(2, 0, 1), (3, 0, 1), (1, 0, 0), (0, 1, 1)] {
            let h = fps(&full(&shown(&out, v, on_stage, w)), w.1 - w.0);
            if h < 5.0 {
                bad.push(format!("{via:?}: m{v} H of m{on_stage} {h:.1} fps"));
            }
            if thumb != on_stage {
                let t = shown(&out, v, thumb, w);
                if fps(&thumbs(&t), w.1 - w.0) < 0.8 || !full(&t).is_empty() {
                    bad.push(format!("{via:?}: m{v} T of m{thumb}: {}", t.len()));
                }
            }
        }
        bad.extend(
            voice_over(&out, 4, via, up, w)
                .into_iter()
                .map(|b| format!("{via:?}: {b}")),
        );
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}
