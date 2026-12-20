//! Voice-only group calls on shared uplinks: the "voice unaffected" reference the group
//! media engine is held to. A cross-section runs everywhere (debug); the grid —
//! N ∈ {3, 5, 8} × uplink ∈ {1.5, 3, 10} Mb/s × {QUIC, WebSocket} — is for a release build.

use std::sync::Arc;

use super::mesh::{run_mesh, MemberSpec, MeshOutcome, MeshSpec, Via, Voice069};
use super::riglock;
use super::shaper::{MemberLink, PipeSpec, Split};

/// Member `i`'s one-way latency to the relay, ms, each way: all different, so a pair's
/// path is 10–60 ms one way (the Fan's model, `media::uplink` tests: 15–55).
pub fn delay_ms(i: usize) -> u64 {
    [10, 25, 15, 20, 5, 30, 12, 18][i]
}

/// A home connection: an uplink of `up` bits a second every leg shares, behind an
/// unbounded queue (the hostile case, as `share_uplink.rs`'s default); a 20 Mb/s downlink;
/// member `i`'s latency each way.
pub fn home(i: usize, up: u64) -> MemberLink {
    MemberLink {
        up: PipeSpec::rate(up).delay(delay_ms(i)),
        down: PipeSpec::rate(20_000_000).delay(delay_ms(i)),
        split: Split::PerMember,
    }
}

/// `n` members on 0.1.69's engine, each on a `up` uplink.
pub fn voice_call(via: Via, n: usize, up: u64, secs: u64) -> MeshSpec {
    let members = (0..n)
        .map(|i| MemberSpec::new(Arc::new(Voice069), home(i, up)))
        .collect();
    MeshSpec::new(via, members, secs)
}

/// What a healthy voice-only call stays within, every pair and direction.
#[derive(Clone, Copy, Debug)]
pub struct Bounds {
    /// Click lateness p90 and worst, ms.
    pub p90_ms: u32,
    pub worst_ms: u32,
    /// Frames sent and never played.
    pub loss: f64,
    /// A voice leg's bytes on the wire, kbit/s, each way (CBR: anything else is not voice).
    pub leg_kbps: (f64, f64),
    /// The sender's uplink queue, p95, ms.
    pub queue_p95_ms: f64,
    /// The voice tick, p99, ms (`share_uplink.rs`'s `tick_lateness`); `None`: reported, not
    /// judged (a debug build on a machine others share starves the tick for hundreds of ms:
    /// no bound would mean anything there).
    pub tick_p99_ms: Option<f64>,
}

/// The window a call is judged on: from 2 s after every pair first connected, to half a
/// second before the end (a click sent then is heard after it).
pub fn settled(out: &MeshOutcome) -> (u32, u32) {
    let up = out.mesh_up_at().expect("every pair connected");
    (up + 2000, out.secs as u32 * 1000 - 500)
}

/// Every way `out` breaks `b` in window `w`; empty if none.
pub fn breaches(out: &MeshOutcome, w: (u32, u32), b: &Bounds) -> Vec<String> {
    let mut bad = Vec::new();
    let clicks_due = ((w.1 - w.0) / 1000).saturating_sub(1) as usize;
    for v in out.voices(w) {
        let pair = format!("m{}>m{}", v.from, v.to);
        if v.clicks < clicks_due {
            bad.push(format!("{pair}: {} clicks of {clicks_due}", v.clicks));
        }
        if v.p90 > b.p90_ms || v.worst > b.worst_ms {
            bad.push(format!("{pair}: late p90 {} worst {} ms", v.p90, v.worst));
        }
        if v.loss() > b.loss {
            bad.push(format!("{pair}: lost {:.1} %", v.loss() * 100.0));
        }
        let (up, down) = out.leg_bps(v.from, v.to, w);
        for (dir, bps) in [("up", up), ("down", down)] {
            let kbps = bps / 1000.0;
            if !(b.leg_kbps.0..=b.leg_kbps.1).contains(&kbps) {
                bad.push(format!("{pair}: leg {dir} {kbps:.0} kb/s"));
            }
        }
    }
    for m in 0..out.n() {
        if !out.present(m, w.0, w.1) {
            continue;
        }
        let (q95, _) = out.up_queue(m, w);
        if q95 > b.queue_p95_ms {
            bad.push(format!("m{m}: uplink queue p95 {q95:.0} ms"));
        }
        if let Some(limit) = b.tick_p99_ms {
            match out.tick(m, w) {
                Some(t) if t.p99 <= limit => {}
                t => bad.push(format!("m{m}: tick {t:?}")),
            }
        }
    }
    bad
}

/// Debug-build bounds: an unoptimised build on a machine others share (CI, or this one
/// with other work compiling). Wide: they catch a call that breaks, not one that drifts.
/// Measured at load 18–23 on 12 threads: p90 110 ms (3 members), 160–262 (5), worst 425,
/// loss ≤ 1.7 % (a starved member plays fewer ticks than its peers send).
pub const DEBUG: Bounds = Bounds {
    p90_ms: 350,
    worst_ms: 700,
    loss: 0.04,
    leg_kbps: (100.0, 180.0),
    queue_p95_ms: 30.0,
    tick_p99_ms: None,
};

/// [`DEBUG`] for a call with a share in it: a leg from a sharer carries the share, so its
/// bytes are not a voice leg's (at least the voice's, no upper bound); its uplink queues as
/// a sharer's may (p95 ≤ 300 ms).
pub const SHARE_DEBUG: Bounds = Bounds {
    leg_kbps: (100.0, f64::INFINITY),
    queue_p95_ms: 300.0,
    ..DEBUG
};

/// Release-build bounds for the grid.
/// Measured (module doc of `group_share.rs`): worst pair p90 171 ms (8 on WebSocket at
/// 3 Mb/s), everything else ≤ 143; loss ≤ 0.16 %; queue p95 ≤ 6.1 ms; tick p99 ≤ 1.1 ms.
pub const RELEASE: Bounds = Bounds {
    p90_ms: 200,
    worst_ms: 250,
    loss: 0.02,
    leg_kbps: (100.0, 180.0),
    queue_p95_ms: 20.0,
    tick_p99_ms: Some(20.0),
};

async fn baseline(via: Via, n: usize, up: u64, secs: u64, b: &Bounds) -> String {
    let out = run_mesh(voice_call(via, n, up, secs)).await;
    let w = settled(&out);
    let table = out.table(w);
    eprintln!("{table}");
    let bad = breaches(&out, w, b);
    assert!(
        bad.is_empty(),
        "{n} on {up} b/s, {via:?}:\n{}",
        bad.join("\n")
    );
    table
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn voice_baseline_three_members_on_quic_at_1500k() {
    let _rig = riglock::take("group_share baseline 3 quic").await;
    baseline(Via::Quic, 3, 1_500_000, 14, &DEBUG).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn voice_baseline_five_members_on_websocket_at_3m() {
    let _rig = riglock::take("group_share baseline 5 ws").await;
    baseline(Via::WebSocket, 5, 3_000_000, 14, &DEBUG).await;
}

/// The whole grid, release only; prints each call's table and a summary for the module
/// doc. `GRID=8` / `GRID=quic` narrow it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "the release grid: --release -- --ignored --nocapture grid"]
async fn grid() {
    let only = std::env::var("GRID").unwrap_or_default();
    let mut summary = String::new();
    let mut failed = Vec::new();
    for via in [Via::Quic, Via::WebSocket] {
        for n in [3, 5, 8] {
            for up in [1_500_000u64, 3_000_000, 10_000_000] {
                let name = format!("{n} {via:?} {}k", up / 1000).to_lowercase();
                if !only.is_empty() && !only.split(',').all(|o| name.contains(o)) {
                    continue;
                }
                let _rig = riglock::take(&format!("group_share grid {name}")).await;
                let out = run_mesh(voice_call(via, n, up, 30)).await;
                let w = settled(&out);
                eprintln!("{}", out.table(w));
                let voices = out.voices(w);
                let worst = |f: fn(&super::report::PairVoice) -> u32| {
                    voices.iter().map(f).max().unwrap_or(0)
                };
                let loss = voices.iter().map(|v| v.loss()).fold(0.0, f64::max);
                let q95 = (0..n).map(|m| out.up_queue(m, w).0).fold(0.0, f64::max);
                let tick = (0..n)
                    .filter_map(|m| out.tick(m, w))
                    .map(|t| t.p99)
                    .fold(0.0, f64::max);
                let leg = (0..n)
                    .flat_map(|a| (0..n).filter(move |b| *b != a).map(move |b| (a, b)))
                    .map(|(a, b)| out.leg_bps(a, b, w).0 / 1000.0)
                    .fold(0.0, f64::max);
                let line = format!(
                    "| {n} | {via:?} | {:>5} | {:>3} | {:>3} | {:>3} | {:>4.2} | {leg:>3.0} | {q95:>4.1} | {tick:>4.1} |",
                    up / 1000,
                    worst(|v| v.p50),
                    worst(|v| v.p90),
                    worst(|v| v.worst),
                    loss * 100.0,
                );
                eprintln!("{line}");
                summary += &line;
                summary += "\n";
                let bad = breaches(&out, w, &RELEASE);
                if !bad.is_empty() {
                    failed.push(format!("{name}:\n{}", bad.join("\n")));
                }
            }
        }
    }
    eprintln!(
        "| N | via | up kb/s | p50 | p90 | max | loss % | leg kb/s | queue p95 | tick p99 |\n{summary}"
    );
    assert!(failed.is_empty(), "{}", failed.join("\n"));
}
