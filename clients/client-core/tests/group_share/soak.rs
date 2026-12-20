//! Soak: ten minutes of a group call with shares running, release build. Five members, two
//! sharing; one viewer's downlink changes every minute (fast, slow, very slow, stalled for a
//! moment…); one member leaves at 4 min and is back at 5. Judged on: no engine panics or
//! fails, every engine returns within 2 s of its stop, nothing grows without bound — the
//! process's memory at 1 min against 10 min, its threads before and after the call, the
//! sharers' uplink queues — and the call still carries both shares and every voice at the
//! end.
//!
//! ```text
//! cargo test --release -p client-core --test group_share -- --ignored --nocapture soak
//! SOAK_SECS=120   (shorter)
//! ```

use std::sync::{Arc, Mutex};

use super::engine::GroupMedia;
use super::gates::{members, stage};
use super::look::{fps, full, shown, thumbs};
use super::mesh::{run_mesh, Action, MeshSpec, Via};
use super::riglock;

/// `(VmRSS kB, threads)` of this process.
fn process() -> (u64, u64) {
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let field = |name: &str| {
        status
            .lines()
            .find(|l| l.starts_with(name))
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|v| v.parse().ok())
            .unwrap_or(0)
    };
    (field("VmRSS:"), field("Threads:"))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "release soak: -- --ignored --nocapture soak"]
async fn soak() {
    let secs: u64 = std::env::var("SOAK_SECS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(600);
    let _rig = riglock::take("group_share soak").await;
    let before = process();
    let up = 10_000_000;
    let engine = GroupMedia::new();
    // Every viewer stages m0's share and sees m1's as a thumbnail; m0 stages m1's.
    for v in 0..5 {
        stage(&engine, v, if v == 0 { 1 } else { 0 }, 5);
    }
    let samples: Arc<Mutex<Vec<(u32, u64, u64)>>> = Arc::default();
    let mut spec = MeshSpec::new(Via::Quic, members(5, up, &engine), secs)
        .at(2_000, Action::Share(0, true))
        .at(3_000, Action::Share(1, true));
    // The viewer m2's downlink, minute by minute.
    let downs = [
        Some(20_000_000u64),
        Some(1_000_000),
        Some(300_000),
        Some(5_000_000),
        Some(0),
        Some(20_000_000),
        Some(2_000_000),
        Some(600_000),
        Some(20_000_000),
    ];
    for (k, down) in downs.iter().enumerate() {
        let at = 60_000 * (k as u64 + 1);
        if at + 5_000 >= secs * 1000 {
            break;
        }
        spec = spec.at(at, Action::Down(2, *down));
        if *down == Some(0) {
            // A stall: five seconds, then back.
            spec = spec.at(at + 5_000, Action::Down(2, Some(20_000_000)));
        }
    }
    // (Not while m2's downlink is stalled: the harness applies its plan one action at a
    // time, and the join's pair room with m2 would wait for the stall's end, which waits
    // for the join.)
    if secs >= 360 {
        spec = spec
            .at(240_000, Action::Leave(3))
            .at(320_000, Action::Join(3));
    }
    for at in (30_000..secs * 1000).step_by(30_000) {
        let samples = samples.clone();
        spec = spec.at(
            at,
            Action::Call(Arc::new(move |c| {
                let (rss, threads) = process();
                samples.lock().unwrap().push((c.ms, rss, threads));
            })),
        );
    }
    let out = run_mesh(spec).await;
    // The runtimes are gone; give the codec threads their moment to end.
    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    let after = process();
    let samples = samples.lock().unwrap().clone();
    for (at, rss, threads) in &samples {
        eprintln!("[{at:>6}] RSS {} MB, {threads} threads", rss / 1024);
    }
    eprintln!(
        "before the call: RSS {} MB, {} threads; after: RSS {} MB, {} threads",
        before.0 / 1024,
        before.1,
        after.0 / 1024,
        after.1
    );
    let end = secs as u32 * 1000;
    let w = (end - 30_000, end - 500);
    let mut bad = Vec::new();
    for m in 0..5 {
        for (at, line) in &out.members[m].stats {
            if line.starts_with("ENGINE SLOW TO STOP") {
                bad.push(format!("m{m} at {at}: {line}"));
            }
        }
        let (q95, qmax) = out.up_queue(m, (10_000, end));
        eprintln!("m{m}: uplink queue p95 {q95:.0} ms, peak {qmax:.0} ms");
        if m < 2 && qmax > 3_000.0 {
            bad.push(format!("m{m}: its uplink queued {qmax:.0} ms"));
        }
        let ended_with_error = out.members[m]
            .events
            .iter()
            .any(|(_, e)| format!("{e:?}").contains("error"));
        if ended_with_error {
            bad.push(format!("m{m}: an error event"));
        }
    }
    // Still sharing and talking at the end.
    for v in [2, 3, 4] {
        let f = fps(&full(&shown(&out, v, 0, w)), w.1 - w.0);
        let t = fps(&thumbs(&shown(&out, v, 1, w)), w.1 - w.0);
        eprintln!("m{v} at the end: m0's share {f:.1} fps full, m1's {t:.2} fps thumbnails");
        if v != 2 && (f < 3.0 || t < 0.5) {
            bad.push(format!("m{v} at the end: {f:.1} fps of m0, {t:.2} of m1"));
        }
    }
    let quiet = out.voices(w).into_iter().filter(|v| v.clicks < 20).count();
    if quiet > 0 {
        bad.push(format!("{quiet} pair directions short of voice at the end"));
    }
    // Memory: flat from the first minute on (the codec buffers and queues have all been
    // allocated by then); threads back where they were once the call is over.
    let first = samples.iter().find(|(at, ..)| *at >= 60_000).map(|s| s.1);
    let last = samples.last().map(|s| s.1);
    if let (Some(first), Some(last)) = (first, last) {
        eprintln!(
            "RSS at 1 min {} MB, at the end {} MB",
            first / 1024,
            last / 1024
        );
        if last > first + first / 4 + 50 * 1024 {
            bad.push(format!("RSS grew from {first} kB to {last} kB"));
        }
    }
    if after.1 > before.1 + 4 {
        bad.push(format!(
            "{} threads after the call against {} before",
            after.1, before.1
        ));
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}
