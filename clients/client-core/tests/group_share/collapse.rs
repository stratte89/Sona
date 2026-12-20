//! The sharer's voice through an uplink collapse, window by window. `trouble.rs` judges the
//! 45 s after a fall as a whole; a user hears it second by second. On real app instances
//! (five, 0.1.70) a sharer whose uplink fell from 10 Mb/s to 700 kb/s under four viewers
//! was heard 19–23 % of the first 3 s and 19–27 % of the next 12 s when its legs ran over
//! WebSocket (65–73 % from 15 to 30 s), and 43–75 % of the first 3 s over QUIC: video the
//! pacers had already handed to the transports drained in front of the voice.
//!
//! ```text
//! cargo test --release -p client-core --test group_share -- --ignored --nocapture collapse_
//! COLLAPSE_KEYS=soft|hw   (one keyframe size only; both by default)
//! COLLAPSE_UP=700|1500    (kbit/s after the fall; 700 by default)
//! COLLAPSE_FROM=20000     (kbit/s before it; 10000 by default — 20000 runs the share at
//!                          its top rungs, where the most is in flight when it falls)
//! SMOKE=quic|ws           (one transport only)
//! ```

use std::sync::Arc;

use super::engine::GroupMedia;
use super::mesh::{run_mesh, MeshOutcome, Via};
use super::opening::one_frame_keys;
use super::riglock;
use super::smoke::transports;
use super::trouble::{
    drop_call_from, heard_after, limited_at, path_ms, starved_at, Heard, DROP_AT,
};

/// How long the call runs: the fall at [`DROP_AT`], then 40 s.
const SECS: u64 = 72;
/// The windows judged: this long, the first from the fall itself, the rest from one second
/// after it, back to back, to this long after the fall.
const WINDOW: u32 = 3_000;
const JUDGED_TO: u32 = 31_000;

/// The sharer's voice at the worst ear in one window: `(window, worst %, longest silence)`.
struct Window {
    from: u32,
    worst: f64,
    longest: u32,
    each: Vec<f64>,
}

/// `[from, from + WINDOW)` after the fall, every viewer, each pair's path as it was before.
fn window(out: &MeshOutcome, viewers: usize, from: u32, paths: &[u32]) -> Window {
    let w = (DROP_AT + from, DROP_AT + from + WINDOW);
    let each: Vec<Heard> = (1..=viewers)
        .map(|v| heard_after(out, 0, v, w, 0, Some(paths[v - 1])))
        .collect();
    Window {
        from,
        worst: each.iter().map(Heard::pct).fold(100.0, f64::min),
        longest: each.iter().map(|h| h.longest).max().unwrap_or(0),
        each: each.iter().map(Heard::pct).collect(),
    }
}

/// Every window of one run: the first 3 s, then from +1 s back to back.
fn windows(out: &MeshOutcome, viewers: usize) -> Vec<Window> {
    let paths: Vec<u32> = (1..=viewers)
        .map(|v| path_ms(out, 0, v, (DROP_AT - 10_000, DROP_AT)))
        .collect();
    let mut starts = vec![0];
    starts.extend((1_000..JUDGED_TO - WINDOW + 1).step_by(WINDOW as usize));
    starts
        .into_iter()
        .map(|from| window(out, viewers, from, &paths))
        .collect()
}

fn keys() -> Vec<(&'static str, Arc<GroupMedia>)> {
    let hw = || {
        GroupMedia::with_encoders(
            one_frame_keys().expect("one-frame keyframes (unset OPENING_KEYS)"),
        )
    };
    match std::env::var("COLLAPSE_KEYS").as_deref() {
        Ok("soft") => vec![("soft", GroupMedia::new())],
        Ok("hw") => vec![("hw", hw())],
        _ => vec![("soft", GroupMedia::new()), ("hw", hw())],
    }
}

/// The sharer's uplink falls from 10 Mb/s to 700 kb/s (behind a 500 ms router buffer) under
/// four viewers, with keyframes of the software encoder's size and of one frame's worth.
/// Over WebSocket the sharer is heard at least [`WS_EARLY`] % of +1…4 s at every ear (5–6 %
/// while a leg's kernel held all the video its pacer had let go; see `Pacing::unsent_ms`),
/// at least [`FROM_4S`] % of every 3 s window from +4 s on, and the share is still refused
/// to all (the sharer told it cannot carry it) within [`REFUSED_WITHIN`]. Over QUIC, whose
/// path this does not touch (a regression guard): at least [`QUIC_FIRST`] % of the first
/// 3 s, [`QUIC_DRAIN`] % of +4…7 s and [`FROM_4S`] % of every window from +7 s on. What is
/// left of the first seconds is not the transports': the router's queue, filled with the
/// copies' video in the first round trip after the fall, drains at what four voices leave of
/// 700 kb/s — on QUIC, whose voice takes more of the link on the wire, into +4…7 s — and
/// the bottom rung tried for all before the refusal fills it again for a moment. QUIC's
/// refusal time is the controller's, held by `trouble_gate_the_sharers_uplink_falling`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "release gate: -- --ignored --nocapture collapse_"]
async fn collapse_gate_the_sharers_voice_comes_through_at_once() {
    let up: u64 = std::env::var("COLLAPSE_UP")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(700)
        * 1000;
    let from: u64 = std::env::var("COLLAPSE_FROM")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(10_000)
        * 1000;
    let viewers = 4;
    let mut bad = Vec::new();
    for (key, engine) in keys() {
        for via in transports() {
            let _rig = riglock::take(&format!("collapse {via:?} {key} {up}")).await;
            let out = run_mesh(drop_call_from(engine.clone(), via, viewers, from, up, SECS)).await;
            let ws = windows(&out, viewers);
            let limited = limited_at(&out, 0, DROP_AT).map(|at| at - DROP_AT);
            let starved = starved_at(&out, 0, DROP_AT).map(|at| at - DROP_AT);
            let line: Vec<String> = ws
                .iter()
                .map(|w| format!("+{}s {:.0}%/{}", w.from / 1000, w.worst, w.longest))
                .collect();
            eprintln!(
                "{via:?} {key} {} kb/s: {} | refused {limited:?} starved {starved:?}",
                up / 1000,
                line.join(" ")
            );
            for w in &ws {
                let each: Vec<String> = w.each.iter().map(|p| format!("{p:.0}")).collect();
                eprintln!("  +{:>2} s: {}", w.from / 1000, each.join(" "));
            }
            let mut short = |w: &Window, floor: f64, what: &str| {
                if w.worst < floor {
                    bad.push(format!(
                        "{via:?} {key}: {:.1} % of the sharer's voice at +{}…{} s ({what}: ≥ {floor} %)",
                        w.worst,
                        w.from / 1000,
                        (w.from + WINDOW) / 1000
                    ));
                }
            };
            for w in &ws {
                match (via, w.from) {
                    (Via::Quic, 0) => short(w, QUIC_FIRST, "the first 3 s"),
                    (Via::Quic, 4_000) => short(w, QUIC_DRAIN, "+4…7 s"),
                    (Via::Quic, from) if from >= 7_000 => short(w, FROM_4S, "from +7 s"),
                    (Via::WebSocket, 1_000) => short(w, WS_EARLY, "from +1 s"),
                    (Via::WebSocket, from) if from >= 4_000 => short(w, FROM_4S, "from +4 s"),
                    _ => {}
                }
            }
            if via == Via::WebSocket
                && up < 1_500_000
                && limited.is_none_or(|at| at > REFUSED_WITHIN)
            {
                bad.push(format!("{via:?} {key}: refused at {limited:?}"));
            }
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

/// The gate's bounds. Measured (release, this machine, load < 3 at the start of each run;
/// worst ear, software / one-frame keyframes): WebSocket +1…4 s 43–60 / 42–65 % over six
/// runs (before the bound 5–45 / 5–6: software keyframes vary), the lowest window from +4 s
/// 72 (the bottom rung's try), refused at +6.1…9.2 s (before +10.4…15.8 s). QUIC, the cell
/// that varies most — one-frame keyframes, +4…7 s, the router's queue still draining — over
/// 23 runs of builds whose QUIC path is the same: 55, 56, 59, 70, 73, 74, 75, 77, 79, 81, 81,
/// 83, 85, 86, 86, 86, 87, 90, 92, 92, 96, 99, 99 % (the bound was first 65, from four
/// runs); every QUIC window from +7 s 72 % or more; the first 3 s 31–65 %; refused at
/// +6.2…37.9 s.
const WS_EARLY: f64 = 30.0;
const QUIC_FIRST: f64 = 20.0;
const QUIC_DRAIN: f64 = 45.0;
const FROM_4S: f64 = 65.0;
const REFUSED_WITHIN: u32 = 25_000;

/// The instrument for the way back: the sharer's uplink falls to `COLLAPSE_UP` at
/// [`DROP_AT`] and returns to 10 Mb/s 20 s later; the sharer's rung every 5 s, each
/// viewer's copies thrown away (the Fan's `dropped`), the voice per window.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "release instrument: -- --ignored --nocapture collapse_"]
async fn collapse_instrument_the_way_back() {
    let up: u64 = std::env::var("COLLAPSE_UP")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(1500)
        * 1000;
    let back = DROP_AT as u64 + 20_000;
    for (key, engine) in keys() {
        for via in transports() {
            let _rig = riglock::take(&format!("collapse way back {via:?} {key} {up}")).await;
            let spec = drop_call_from(engine.clone(), via, 4, 10_000_000, up, 110).at(
                back,
                super::mesh::Action::UpSpec(
                    0,
                    super::shaper::PipeSpec::rate(10_000_000)
                        .delay(super::baseline::delay_ms(0))
                        .queue(super::trouble::ROUTER_MS),
                ),
            );
            let out = run_mesh(spec).await;
            let rungs = super::look::fan_rungs(&out, 0);
            let at = |ms: u32| {
                rungs
                    .iter()
                    .rev()
                    .find(|(t, _)| *t <= ms)
                    .map_or("-".to_string(), |(_, r)| format!("r{r}"))
            };
            let line: Vec<String> = (25_000..=108_000u32)
                .step_by(5_000)
                .map(|ms| format!("{}s {}", ms / 1000, at(ms)))
                .collect();
            let last_fan = out.members[0]
                .stats
                .iter()
                .rev()
                .find(|(_, l)| l.contains("screen uplink: fan r"))
                .map(|(_, l)| l.clone())
                .unwrap_or_default();
            let dropped: Vec<&str> = last_fan
                .split(" | ")
                .skip(1)
                .map(|v| v.split(';').next().unwrap_or(v))
                .collect();
            eprintln!(
                "{via:?} {key} {} kb/s, back at {} s: {}",
                up / 1000,
                back / 1000,
                line.join(" ")
            );
            for v in dropped {
                eprintln!("  {v}");
            }
            let ws = windows(&out, 4);
            let line: Vec<String> = ws
                .iter()
                .map(|w| format!("+{}s {:.0}%", w.from / 1000, w.worst))
                .collect();
            eprintln!("  voice from the fall: {}", line.join(" "));
        }
    }
}
