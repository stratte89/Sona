//! The sharer's own uplink in trouble, mid-share (first seen on five real app instances on
//! one machine, 2026-12-12). A home uplink drops from 10 Mb/s to 1.5 Mb/s
//! (or 700 kb/s) behind a router's 500 ms buffer while four viewers watch: the share must come
//! down at once and the sharer's voice — which shares that uplink with every copy — must not
//! be the price.
//!
//! ```text
//! cargo test --release -p client-core --test group_share -- --ignored --nocapture trouble_
//! TROUBLE_UP=1500 TROUBLE_W=4 SMOKE=quic|ws   (the instrument's knobs)
//! ```

use std::sync::Arc;
use std::time::Duration;

use client_core::media::{video, EncoderFactory};

use super::baseline::{delay_ms, home};
use super::engine::GroupMedia;
use super::look::{fan_rungs, notes, share_lines};
use super::mesh::{run_mesh, Action, MemberSpec, MeshOutcome, MeshSpec, Via};
use super::riglock;
use super::shaper::PipeSpec;
use super::smoke::transports;
use super::voice::percentile;

/// A router's buffer in front of the sharer's uplink, as in the real-instance runs: 500 ms,
/// then it drops.
pub const ROUTER_MS: u64 = 500;
/// When the uplink drops, and how long the call runs.
pub const DROP_AT: u32 = 30_000;
const SECS: u64 = 75;

/// One direction of one pair's voice, as a listener hears it: frames played against frames
/// sent, the silences in it.
#[derive(Debug, Clone, Copy)]
pub struct Heard {
    pub sent: usize,
    pub heard: usize,
    /// Silences longer than 60 ms (as the real-instance runs counted them), the longest, and
    /// the longest that began `grace` ms or more into the window.
    pub gaps: usize,
    pub longest: u32,
    pub longest_late: u32,
}

impl Heard {
    pub fn pct(&self) -> f64 {
        100.0 * self.heard as f64 / self.sent.max(1) as f64
    }
}

/// `from`'s voice at `to` over `w` (what was sent in `w`, heard one path later).
pub fn heard(out: &MeshOutcome, from: usize, to: usize, w: (u32, u32), grace: u32) -> Heard {
    heard_after(out, from, to, w, grace, None)
}

/// The pair's median click lateness over `w` (0 with no click heard): how long one path is.
pub fn path_ms(out: &MeshOutcome, from: usize, to: usize, w: (u32, u32)) -> u32 {
    let mut late: Vec<u32> = out.members[to].rec.clicks.lock().unwrap()[from]
        .iter()
        .filter(|(at, _)| (w.0..w.1).contains(at))
        .map(|(_, l)| *l)
        .collect();
    late.sort_unstable();
    if late.is_empty() {
        0
    } else {
        percentile(&late, 0.5)
    }
}

/// As [`heard`], the window shifted by `shift` ms (one path) — by default the pair's median
/// lateness inside the window itself, which for a window whose voice is seconds late counts
/// what arrived seconds late as heard in time. A short window across trouble wants the
/// path as it was before the trouble instead.
pub fn heard_after(
    out: &MeshOutcome,
    from: usize,
    to: usize,
    w: (u32, u32),
    grace: u32,
    shift: Option<u32>,
) -> Heard {
    let v = out.voice(from, to, w);
    let shift = shift.unwrap_or_else(|| path_ms(out, from, to, w));
    let (a, b) = (w.0 + shift, w.1 + shift);
    let mut at: Vec<u32> = out.members[to].rec.heard.lock().unwrap()[from]
        .iter()
        .copied()
        .filter(|t| (a..b).contains(t))
        .collect();
    at.sort_unstable();
    let mut edges = vec![a.saturating_sub(20)];
    edges.extend(at.iter().copied());
    edges.push(b);
    let (mut gaps, mut longest, mut longest_late) = (0, 0, 0);
    let verbose = std::env::var("TROUBLE_GAPS").is_ok();
    for p in edges.windows(2) {
        let gap = p[1].saturating_sub(p[0]).saturating_sub(20);
        if gap > 60 {
            gaps += 1;
            if verbose {
                eprintln!(
                    "  m{from}>m{to} gap {gap} ms at {} (sent ~{})",
                    p[0],
                    p[0] - shift
                );
            }
        }
        longest = longest.max(gap);
        if p[0] >= a + grace {
            longest_late = longest_late.max(gap);
        }
    }
    Heard {
        sent: v.sent,
        heard: at.len(),
        gaps,
        longest,
        longest_late,
    }
}

/// When the sharer's rung last moved by more than one rung from where it ended, after `from`:
/// the share has been within a rung of its final rung since then. `(ms after from, final)`.
pub fn stable_after(out: &MeshOutcome, sharer: usize, from: u32) -> (u32, usize) {
    let rungs: Vec<(u32, usize)> = fan_rungs(out, sharer)
        .into_iter()
        .filter(|(at, _)| *at >= from)
        .collect();
    let Some(&(_, last)) = rungs.last() else {
        return (u32::MAX, usize::MAX);
    };
    let since = rungs
        .iter()
        .rev()
        .find(|(_, r)| r.abs_diff(last) > 1)
        .map_or(from, |(at, _)| *at);
    (since - from, last)
}

/// When the sharer first told the shell some viewer is held back by its uplink (a
/// `Viewers` event with `limited` not empty), at or after `from`.
pub fn limited_at(out: &MeshOutcome, sharer: usize, from: u32) -> Option<u32> {
    notes(out, sharer, (from, u32::MAX))
        .into_iter()
        .find(|(_, n)| n.starts_with("Viewers") && n.contains("limited: [\""))
        .map(|(at, _)| at)
}

/// When the sharer's log first said the uplink cannot carry the share, at or after `from`.
pub fn starved_at(out: &MeshOutcome, sharer: usize, from: u32) -> Option<u32> {
    out.members[sharer]
        .stats
        .iter()
        .find(|(at, l)| *at >= from && l.contains("cannot carry the share"))
        .map(|(at, _)| *at)
}

/// A sharer and `w` viewers on 10 Mb/s uplinks (the sharer's behind a 500 ms router buffer);
/// the share at 2 s; the sharer's uplink to `to` at [`DROP_AT`].
pub fn drop_call(via: Via, w: usize, to: u64, secs: u64) -> MeshSpec {
    drop_call_with(GroupMedia::new(), via, w, to, secs)
}

/// [`drop_call`] with every member on `engine` (e.g. one whose encoder makes keyframes of
/// one frame's worth, as a hardware encoder does).
pub fn drop_call_with(engine: Arc<GroupMedia>, via: Via, w: usize, to: u64, secs: u64) -> MeshSpec {
    drop_call_from(engine, via, w, 10_000_000, to, secs)
}

/// [`drop_call_with`] from uplinks of `from` bits a second.
pub fn drop_call_from(
    engine: Arc<GroupMedia>,
    via: Via,
    w: usize,
    from: u64,
    to: u64,
    secs: u64,
) -> MeshSpec {
    let members = (0..=w)
        .map(|i| {
            let mut link = home(i, from);
            if i == 0 {
                link.up = link.up.queue(ROUTER_MS);
            }
            MemberSpec::new(engine.clone(), link)
        })
        .collect();
    MeshSpec::new(via, members, secs)
        .at(2_000, Action::Share(0, true))
        .at(
            DROP_AT as u64,
            Action::UpSpec(0, PipeSpec::rate(to).delay(delay_ms(0)).queue(ROUTER_MS)),
        )
}

/// What the sharer's voice did at every viewer from the drop on, one line each; the worst.
pub fn sharer_voice(out: &MeshOutcome, w: usize, win: (u32, u32)) -> (Vec<String>, Heard) {
    let mut lines = Vec::new();
    let mut worst: Option<Heard> = None;
    for v in 1..=w {
        let h = heard(out, 0, v, win, 1_000);
        lines.push(format!(
            "m0>m{v}: heard {:.1} % ({} of {}), {} gaps > 60 ms, longest {} ms ({} ms after the first second)",
            h.pct(),
            h.heard,
            h.sent,
            h.gaps,
            h.longest,
            h.longest_late
        ));
        worst = Some(match worst {
            Some(o) if o.pct() <= h.pct() && o.longest_late >= h.longest_late => o,
            Some(o) => Heard {
                heard: if o.pct() < h.pct() { o.heard } else { h.heard },
                sent: if o.pct() < h.pct() { o.sent } else { h.sent },
                gaps: o.gaps.max(h.gaps),
                longest: o.longest.max(h.longest),
                longest_late: o.longest_late.max(h.longest_late),
            },
            None => h,
        });
    }
    (lines, worst.expect("a viewer"))
}

/// The software encoder, taking `ms` longer over every frame: a machine too busy to encode
/// quickly (seen on real instances: a share started under a machine load of ~30).
struct Slow {
    inner: video::Encoder,
    ms: u64,
}

impl video::H264Encode for Slow {
    fn encode(&mut self, frame: &video::Frame) -> Result<Vec<u8>, String> {
        std::thread::sleep(Duration::from_millis(self.ms));
        self.inner.encode(frame)
    }
    fn force_keyframe(&mut self) {
        self.inner.force_keyframe();
    }
    fn set_rate(&mut self, bitrate: u32, fps: f32) {
        self.inner.set_rate(bitrate, fps);
    }
}

pub fn slow_encoders(ms: u64) -> EncoderFactory {
    Arc::new(move |content| {
        let inner = video::Encoder::realtime(content).ok()?;
        Some(Box::new(Slow { inner, ms }) as Box<dyn video::H264Encode>)
    })
}

/// Shares started over and over on an idle uplink: in how many was the full stream refused
/// to everyone (the sharer's "your connection can't carry your share") — `(refused, starts)`
/// with each refusal's start, ms after the share's.
fn refused_starts(out: &MeshOutcome, starts: &[(u32, u32)]) -> (Vec<(u32, u32)>, usize) {
    let mut refused = Vec::new();
    for &(on, off) in starts {
        if let Some(at) = limited_at(out, 0, on).filter(|at| *at < off) {
            refused.push((on, at - on));
        }
    }
    (refused, starts.len())
}

/// A share opening on several viewers must never be refused without evidence — here a
/// share started ten times on an idle 10 Mb/s uplink under conditions that slow its opening
/// climb (`TROUBLE_D3=` a variant's index to run only it): an encoder taking 150 ms a frame
/// on 80 ms one-way paths, four viewers; seven viewers on 80 ms paths; an encoder taking
/// 400 ms a frame on 150 ms paths, four viewers; seven viewers with a 250 ms encoder on 150 ms
/// paths. Before the fix, on real instances: refused at +3…8 s, for 8 min.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "release gate: -- --ignored --nocapture trouble_"]
async fn trouble_a_share_opening_slowly_is_not_refused() {
    let mut bad = Vec::new();
    let only: Option<usize> = std::env::var("TROUBLE_D3")
        .ok()
        .and_then(|v| v.parse().ok());
    for (k, (label, w, encoders, delay)) in [
        (
            "150 ms encoder, W4, 80 ms",
            4usize,
            Some(slow_encoders(150)),
            80u64,
        ),
        ("W7, 80 ms", 7, None, 80),
        (
            "400 ms encoder, W4, 150 ms",
            4,
            Some(slow_encoders(400)),
            150,
        ),
        (
            "250 ms encoder, W7, 150 ms",
            7,
            Some(slow_encoders(250)),
            150,
        ),
    ]
    .into_iter()
    .enumerate()
    {
        if only.is_some_and(|o| o != k) {
            continue;
        }
        let via = Via::Quic;
        let _rig = riglock::take(&format!("trouble opening {label}")).await;
        let engine = match &encoders {
            Some(f) => GroupMedia::with_encoders(f.clone()),
            None => GroupMedia::new(),
        };
        let members = (0..=w)
            .map(|i| {
                let mut link = home(i, 10_000_000);
                link.up = link.up.delay(delay);
                link.down = link.down.delay(delay);
                MemberSpec::new(engine.clone(), link)
            })
            .collect();
        let mut spec = MeshSpec::new(via, members, 152);
        let mut starts = Vec::new();
        for k in 0..10u32 {
            let on = 2_000 + 15_000 * k;
            spec = spec
                .at(on as u64, Action::Share(0, true))
                .at((on + 12_000) as u64, Action::Share(0, false));
            starts.push((on, on + 12_000));
        }
        let out = run_mesh(spec).await;
        for line in share_lines(&out, 0, (0, 30_000)) {
            eprintln!("{line}");
        }
        let (refused, n) = refused_starts(&out, &starts);
        let starved = fan_lines_starved(&out, 0);
        eprintln!(
            "{label}: refused in {} of {n} starts {refused:?}; STARVED lines {starved}",
            refused.len()
        );
        if !refused.is_empty() {
            bad.push(format!("{label}: refused {refused:?} of {n}"));
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

/// A viewer moved to the thumbnail twice by its own link falling (300 kbit/s for 20 s at
/// 20 s and at 110 s), healthy between and after: retried each time on the healthy link and
/// back on the full stream — the second time within two minutes of its link recovering (on
/// real instances its retry, seeded at its old rate, threw its opening keyframe away and
/// moved it again, the wait doubling to 8 min). QUIC; sharer + 3 viewers on 10 Mb/s.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "release gate: -- --ignored --nocapture trouble_"]
async fn trouble_a_viewer_whose_link_recovers_is_back_soon() {
    let _rig = riglock::take("trouble recovers").await;
    let engine = GroupMedia::new();
    let members: Vec<MemberSpec> = (0..4)
        .map(|i| MemberSpec::new(engine.clone(), home(i, 10_000_000)))
        .collect();
    let healthy = members[3].link.down.clone();
    let slow = PipeSpec {
        bps: Some(300_000),
        ..healthy.clone()
    };
    let mut spec = MeshSpec::new(Via::Quic, members, 260).at(2_000, Action::Share(0, true));
    for at in [20_000u64, 110_000] {
        spec = spec
            .at(at, Action::DownSpec(3, slow.clone()))
            .at(at + 20_000, Action::DownSpec(3, healthy.clone()));
    }
    let out = run_mesh(spec).await;
    for line in share_lines(&out, 0, (100_000, 260_000))
        .iter()
        .filter(|l| l.contains("fan r"))
        .step_by(10)
    {
        eprintln!("{line}");
    }
    let served: Vec<(u32, String)> = notes(&out, 3, (0, 260_000))
        .into_iter()
        .filter(|(_, n)| n.starts_with("Serving"))
        .collect();
    for (at, n) in &served {
        eprintln!("[{at:>6}] m3 {n}");
    }
    let moves = served
        .iter()
        .filter(|(_, n)| n.contains("reduced: true"))
        .count();
    let back = served
        .iter()
        .rev()
        .find(|(_, n)| n.contains("layer: Full"))
        .map(|(at, _)| *at)
        .filter(|at| *at >= 130_000);
    let last_reduced = served
        .iter()
        .rev()
        .find(|(_, n)| n.contains("reduced: true"))
        .map(|(at, _)| *at);
    eprintln!("m3: moved {moves} times, back on full at {back:?} (last reduced {last_reduced:?})");
    assert!(
        back.is_some_and(|at| at <= 130_000 + 120_000) && last_reduced < back,
        "m3 back on the full stream at {back:?}, last reduced at {last_reduced:?}"
    );
    assert!(moves <= 3, "moved {moves} times for two falls");
}

/// How many of the sharer's Fan lines say it starves.
fn fan_lines_starved(out: &MeshOutcome, sharer: usize) -> usize {
    out.members[sharer]
        .stats
        .iter()
        .filter(|(_, l)| l.contains("fan r") && l.contains("STARVED"))
        .count()
}

/// D8b: a viewer's path gets 80 ms longer (a route change, a Wi-Fi roam) — no loss, no queue,
/// the same rate. Not a slow link: it is not moved to the thumbnail. Rig (I): "late 81 q81",
/// moved.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "release gate: -- --ignored --nocapture trouble_"]
async fn trouble_a_longer_path_is_not_a_slow_link() {
    let mut bad = Vec::new();
    for via in transports() {
        let _rig = riglock::take(&format!("trouble latency step {via:?}")).await;
        let engine = GroupMedia::new();
        let members: Vec<MemberSpec> = (0..4)
            .map(|i| MemberSpec::new(engine.clone(), home(i, 10_000_000)))
            .collect();
        let step = members[3].link.down.clone();
        let longer = PipeSpec {
            delay_ms: step.delay_ms + 80,
            ..step
        };
        let spec = MeshSpec::new(via, members, 90)
            .at(2_000, Action::Share(0, true))
            .at(30_000, Action::DownSpec(3, longer));
        let out = run_mesh(spec).await;
        for line in share_lines(&out, 0, (28_000, 60_000)) {
            eprintln!("{line}");
        }
        let moved = notes(&out, 3, (30_000, 90_000))
            .into_iter()
            .find(|(_, n)| n.contains("Serving") && n.contains("reduced: true"))
            .map(|(at, _)| at);
        eprintln!("{via:?}: m3 moved at {moved:?}");
        if let Some(at) = moved {
            bad.push(format!("{via:?}: m3 moved at {at} for a longer path"));
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

/// An observation on real instances: after a machine-wide CPU overload every pair's voice
/// stayed ~+100 ms for the rest of that call. Here: five members, one sharing to four, and
/// every core of the machine busy for 10 s mid-call; each pair's click lateness (median)
/// before and 20 s after.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "release check: -- --ignored --nocapture trouble_"]
async fn trouble_voice_after_a_cpu_overload() {
    let _rig = riglock::take("trouble cpu overload").await;
    let engine = GroupMedia::new();
    let members: Vec<MemberSpec> = (0..5)
        .map(|i| MemberSpec::new(engine.clone(), home(i, 10_000_000)).real_mic())
        .collect();
    let burn = Arc::new(|_: &super::mesh::MeshCtl| {
        let cores = std::thread::available_parallelism().map_or(8, |n| n.get());
        for _ in 0..cores * 2 {
            std::thread::spawn(|| {
                let end = std::time::Instant::now() + Duration::from_secs(10);
                let mut x = 0u64;
                while std::time::Instant::now() < end {
                    x = x.wrapping_mul(6364136223846793005).wrapping_add(1);
                }
                std::hint::black_box(x);
            });
        }
    });
    let spec = MeshSpec::new(Via::Quic, members, 70)
        .at(2_000, Action::Share(0, true))
        .at(25_000, Action::Call(burn));
    let out = run_mesh(spec).await;
    let mut worse = Vec::new();
    for from in 0..5 {
        for to in (0..5).filter(|&t| t != from) {
            let med = |w: (u32, u32)| {
                let mut l: Vec<u32> = out.members[to].rec.clicks.lock().unwrap()[from]
                    .iter()
                    .filter(|(at, _)| (w.0..w.1).contains(at))
                    .map(|(_, l)| *l)
                    .collect();
                l.sort_unstable();
                percentile(&l, 0.5)
            };
            let (before, after) = (med((10_000, 25_000)), med((50_000, 69_500)));
            eprintln!("m{from}>m{to}: {before} ms before, {after} ms after");
            if after > before + 40 {
                worse.push(format!("m{from}>m{to}: {before} → {after} ms"));
            }
        }
    }
    eprintln!("{}", out.table((50_000, 69_500)));
    assert!(worse.is_empty(), "{}", worse.join("\n"));
}

/// The fall as a gate, both transports. The sharer's uplink falls from 10 Mb/s to 1.5: the
/// share is at a steady rung within [`STABLE_WITHIN`], the sharer's voice at every ear over
/// the 45 s from the fall at least [`HEARD_1500`] % — a single pair (a 1:1-like share, W1)
/// through the same fall: 94.7–97.8 % — and no silence over [`GAP_AFTER`] ms once
/// [`SETTLE_MS`] has passed. To 0.7 Mb/s: the full stream refused to all (`limited`) within
/// [`LIMITED_WITHIN`], the voice at least [`HEARD_700`] %, and no silence over [`GAP_AFTER`]
/// ms from [`SETTLE_MS`] after the refusal. What is not held: the first seconds after a fall
/// — what the pacers had released into the transports before the first holds drains in
/// front of the voice (see `internal/NOTES.md`, the engine's known limits).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "release gate: -- --ignored --nocapture trouble_"]
async fn trouble_gate_the_sharers_uplink_falling() {
    let mut bad = Vec::new();
    for via in transports() {
        for up in [1_500_000u64, 700_000] {
            let _rig = riglock::take(&format!("trouble gate {via:?} {up}")).await;
            let out = run_mesh(drop_call(via, 4, up, SECS)).await;
            let end = SECS as u32 * 1000 - 500;
            let (stable, rung) = stable_after(&out, 0, DROP_AT);
            let limited = limited_at(&out, 0, DROP_AT);
            // From when the voice is held to have no long silence.
            let calm_from = match (up >= 1_500_000, limited) {
                (true, _) => DROP_AT + SETTLE_MS,
                (false, Some(at)) => at + SETTLE_MS,
                (false, None) => end,
            };
            let mut worst = 100.0f64;
            let mut late_gap = 0;
            for v in 1..=4 {
                worst = worst.min(heard(&out, 0, v, (DROP_AT, end), 0).pct());
                if calm_from + 1_000 < end {
                    let h = heard(&out, 0, v, (calm_from, end), 0);
                    late_gap = late_gap.max(h.longest);
                }
            }
            eprintln!(
                "{via:?} {up}: voice worst {worst:.1} %, longest silence from +{} ms {late_gap} ms, stable r{rung} +{stable} ms, limited {:?}",
                calm_from - DROP_AT,
                limited.map(|at| at - DROP_AT)
            );
            let at_least = if up >= 1_500_000 {
                HEARD_1500
            } else {
                HEARD_700
            };
            if worst < at_least {
                bad.push(format!(
                    "{via:?} {up}: the sharer's voice {worst:.1} % heard"
                ));
            }
            if late_gap > GAP_AFTER {
                bad.push(format!("{via:?} {up}: a {late_gap} ms silence after"));
            }
            if up >= 1_500_000 && stable > STABLE_WITHIN {
                bad.push(format!("{via:?} {up}: stable at r{rung} +{stable} ms"));
            }
            if up < 1_500_000 && limited.is_none_or(|at| at - DROP_AT > LIMITED_WITHIN) {
                bad.push(format!("{via:?} {up}: limited {limited:?}"));
            }
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

/// [`trouble_gate_the_sharers_uplink_falling`]'s bounds. Measured (2026-12-13, load < 5,
/// QUIC / WebSocket): 1.5 Mb/s 98.2 / 95.1 %, silences from +3 s ≤ 120 / 140 ms, steady
/// +0.4 / +0.7 s; 0.7 Mb/s 94.8 / 91.5 % (before: 62.2 / 86.6 %, never refused), refused
/// +12.0 / +8.1 s, silences from then ≤ 159 / 161 ms.
const STABLE_WITHIN: u32 = 10_000;
const LIMITED_WITHIN: u32 = 15_000;
const SETTLE_MS: u32 = 3_000;
const GAP_AFTER: u32 = 200;
const HEARD_1500: f64 = 95.0;
const HEARD_700: f64 = 85.0;

/// The instrument: one drop, printed in full. `TROUBLE_UP` (kbit/s, default 1500),
/// `TROUBLE_W` (viewers, default 4).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "release instrument: -- --ignored --nocapture trouble_"]
async fn trouble_sharer_uplink_drops() {
    let up: u64 = std::env::var("TROUBLE_UP")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(1500)
        * 1000;
    let w: usize = std::env::var("TROUBLE_W")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(4);
    let mut table = Vec::new();
    for via in transports() {
        let _rig = riglock::take(&format!("trouble drop {via:?} {up} W{w}")).await;
        let out = run_mesh(drop_call(via, w, up, SECS)).await;
        for line in share_lines(&out, 0, (DROP_AT - 3_000, DROP_AT + 25_000)) {
            eprintln!("{line}");
        }
        let win = (DROP_AT, SECS as u32 * 1000 - 500);
        let (lines, worst) = sharer_voice(&out, w, win);
        for l in &lines {
            eprintln!("{via:?}: {l}");
        }
        eprintln!("{}", out.table(win));
        let (stable, rung) = stable_after(&out, 0, DROP_AT);
        let limited = limited_at(&out, 0, DROP_AT).map(|at| at - DROP_AT);
        let starved = starved_at(&out, 0, DROP_AT).map(|at| at - DROP_AT);
        let (q95, qmax) = out.up_queue(0, (DROP_AT + 10_000, win.1));
        let row = format!(
            "| {via:?} | W{w} | {} kb/s | sharer's voice worst {:.1} %, {} gaps, longest {} ms ({} after 1 s) | stable r{rung} +{} ms | limited {limited:?} | starved {starved:?} | queue from +10 s p95 {q95:.0} max {qmax:.0} ms |",
            up / 1000,
            worst.pct(),
            worst.gaps,
            worst.longest,
            worst.longest_late,
            stable
        );
        eprintln!("{row}");
        table.push(row);
    }
    eprintln!("{}", table.join("\n"));
}
