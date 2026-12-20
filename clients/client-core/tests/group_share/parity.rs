//! Voice parity: with the flag on, every group call runs the group media engine, sharing
//! or not. Nobody sharing, it must sound as `run_group_call` does — the voice-only grid
//! (`baseline.rs`) with the engine for every member, and with members on both engines.
//!
//! ```text
//! cargo test --release -p client-core --test group_share -- --ignored --nocapture parity_grid
//! PARITY=gshare|mixed|both|mixedboth   (…both: each cell on 0.1.69 too, back to back;
//!                                       default gshare)
//! GRID=8,ws                  (narrow the cells, as `grid`)
//! ```
//!
//! A cell passes when its worst pair's p90 is no more than [`NOISE_MS`] above the recorded
//! voice-only baseline for that cell (`RECORDED`, the module doc of `group_share.rs`) — or,
//! with `both`, above 0.1.69's own in the same minute, whichever is higher — and when it
//! keeps `baseline::RELEASE`'s other bounds (loss, a voice leg's bytes, queue, tick).

use std::sync::Arc;

use super::baseline::{breaches, home, settled, RELEASE};
use super::engine::GroupMedia;
use super::mesh::{run_mesh, Engine, MemberSpec, MeshOutcome, MeshSpec, Via, Voice069};
use super::riglock;

/// What run-to-run noise a cell's worst p90 is allowed (a second WebSocket run moved
/// cells by up to 25 ms; the relative voice gate allows +30).
pub const NOISE_MS: u32 = 30;

/// The recorded voice-only grid (`group_share.rs` module doc): worst pair p90, ms, by
/// `(members, transport, uplink kb/s)`.
const RECORDED: [(usize, Via, u64, u32); 18] = [
    (3, Via::Quic, 1500, 123),
    (3, Via::Quic, 3000, 102),
    (3, Via::Quic, 10000, 103),
    (5, Via::Quic, 1500, 122),
    (5, Via::Quic, 3000, 122),
    (5, Via::Quic, 10000, 108),
    (8, Via::Quic, 1500, 124),
    (8, Via::Quic, 3000, 129),
    (8, Via::Quic, 10000, 126),
    (3, Via::WebSocket, 1500, 122),
    (3, Via::WebSocket, 3000, 122),
    (3, Via::WebSocket, 10000, 122),
    (5, Via::WebSocket, 1500, 122),
    (5, Via::WebSocket, 3000, 122),
    (5, Via::WebSocket, 10000, 124),
    (8, Via::WebSocket, 1500, 126),
    (8, Via::WebSocket, 3000, 171),
    (8, Via::WebSocket, 10000, 143),
];

/// The recorded worst p90 of a cell.
pub fn recorded(n: usize, via: Via, up_kbps: u64) -> Option<u32> {
    RECORDED
        .iter()
        .find(|(rn, rv, ru, _)| *rn == n && *rv == via && *ru == up_kbps)
        .map(|(.., p90)| *p90)
}

/// `n` members on `up` uplinks, member `i` on `engine(i)`.
pub fn call_with(
    via: Via,
    n: usize,
    up: u64,
    secs: u64,
    engine: impl Fn(usize) -> Arc<dyn Engine>,
) -> MeshSpec {
    let members = (0..n)
        .map(|i| MemberSpec::new(engine(i), home(i, up)))
        .collect();
    MeshSpec::new(via, members, secs)
}

/// The worst pair's p90 in the settled window.
pub fn worst_p90(out: &MeshOutcome) -> u32 {
    let w = settled(out);
    out.voices(w)
        .iter()
        .map(|v| v.p90)
        .max()
        .unwrap_or(u32::MAX)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "release: -- --ignored --nocapture parity_grid"]
async fn parity_grid() {
    let only = std::env::var("GRID").unwrap_or_default();
    let mode = std::env::var("PARITY").unwrap_or_else(|_| "gshare".into());
    let gshare: Arc<dyn Engine> = GroupMedia::new();
    let old: Arc<dyn Engine> = Arc::new(Voice069);
    let mut summary = String::new();
    let mut failed = Vec::new();
    for via in [Via::Quic, Via::WebSocket] {
        for n in [3, 5, 8] {
            for up in [1_500_000u64, 3_000_000, 10_000_000] {
                let name = format!("{n} {via:?} {}k", up / 1000).to_lowercase();
                if !only.is_empty() && !only.split(',').all(|o| name.contains(o)) {
                    continue;
                }
                let base = recorded(n, via, up / 1000).expect("a recorded cell");
                let fresh = if mode.ends_with("both") {
                    let _rig = riglock::take(&format!("group_share parity 069 {name}")).await;
                    let out = run_mesh(call_with(via, n, up, 30, |_| old.clone())).await;
                    Some(worst_p90(&out))
                } else {
                    None
                };
                let _rig = riglock::take(&format!("group_share parity {mode} {name}")).await;
                let engine = |i: usize| {
                    if mode.starts_with("mixed") && i % 2 == 1 {
                        old.clone()
                    } else {
                        gshare.clone()
                    }
                };
                let out = run_mesh(call_with(via, n, up, 30, engine)).await;
                let w = settled(&out);
                eprintln!("{}", out.table(w));
                let p90 = worst_p90(&out);
                let bound = base.max(fresh.unwrap_or(0)) + NOISE_MS;
                let tick = (0..n)
                    .filter_map(|m| out.tick(m, w))
                    .map(|t| t.p99)
                    .fold(0.0, f64::max);
                let line = format!(
                    "| {n} | {via:?} | {:>5} | {mode} | {p90:>3} | recorded {base:>3} | 0.1.69 now {} | tick p99 {tick:.1} | dropouts {} |",
                    up / 1000,
                    fresh.map_or("-".into(), |f| f.to_string()),
                    out.dropouts(w),
                );
                eprintln!("{line}");
                summary += &line;
                summary += "\n";
                let mut bad = breaches(&out, w, &RELEASE);
                if p90 > bound {
                    bad.push(format!("worst p90 {p90} ms > {bound} ms"));
                }
                if !bad.is_empty() {
                    failed.push(format!("{name}:\n{}", bad.join("\n")));
                }
            }
        }
    }
    eprintln!("{summary}");
    assert!(failed.is_empty(), "{}", failed.join("\n"));
}
