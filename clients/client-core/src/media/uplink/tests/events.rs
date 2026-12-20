//! The two promises that a passing moment of trouble must not break, checked on every
//! link: **what one event costs is bounded**, and **there is always a way back**.
//!
//! Both were broken once without a single test noticing (the 2026-12-01 review). A path
//! that stopped for 150 ms every ten seconds — a Wi-Fi scan — walked a 20 Mbit/s link
//! down to its floor, a cut at a time; and a three-second dip left the share pinned at
//! the bottom for the rest of the call, on a link that had long since recovered. The
//! sweeps of the time only ever asked how a call looked on a *steady* link, or after
//! trouble mild enough to stay on the ladder. These ask what is left behind by trouble
//! that passes: stalls of every kind and length, dips to almost nothing, and the
//! sender's own loop standing still — each against the same call without it.

use super::*;

/// Stalls of the path, `len` ms long, every `every` ms from half a minute in.
pub(super) fn stalls(len: u64, every: u64, until: u64) -> Vec<(u64, u64)> {
    (0..)
        .map(|n| 30_000 + n * every)
        .take_while(|at| *at < until)
        .map(|at| (at, at + len))
        .collect()
}

/// The link's capacity with those stalls in it.
pub(super) fn stalled(bps: u64, windows: &[(u64, u64)]) -> Vec<(u64, u64)> {
    let mut capacity = vec![(0, bps)];
    for (from, to) in windows {
        capacity.push((*from, 0));
        capacity.push((*to, bps));
    }
    capacity
}

/// The screen's rung, averaged over a stretch (sampled once a second, between trials
/// as well as during them).
fn rung_over(w: &mut World, from: u64, to: u64) -> f64 {
    let mut sum = 0.0;
    let mut n = 0.0;
    let mut at = from;
    while at <= to {
        w.run(at);
        sum += old_rung(&w.path, SCREEN) as f64;
        n += 1.0;
        at += 1_000;
    }
    sum / n
}

struct Outcome {
    rung: f64,
    fps: f64,
    held: f64,
    verified: f64,
    /// How late each voice frame of those two minutes was, in order.
    voice: Vec<i64>,
}

impl Outcome {
    /// The share of the voice that was later than `ms`.
    fn voice_over(&self, ms: i64) -> f64 {
        let over = self.voice.iter().filter(|late| **late > ms).count();
        over as f64 / self.voice.len().max(1) as f64
    }
}

/// A share on `bps` for five minutes, and how its last two looked.
fn outcome(bps: u64, delay: u64, whole: bool, seed: u32, tune: impl FnOnce(&mut World)) -> Outcome {
    let mut w = World::new(bps);
    w.delay = vec![(0, delay)];
    w.whole_frames = whole;
    w.rng = seed;
    tune(&mut w);
    // (`tune` asks for the camera as well by switching it on before there is a call.)
    let camera = std::mem::take(&mut w.on[CAMERA]);
    w.run(2_000);
    w.share(SCREEN);
    if camera {
        w.share(CAMERA);
    }
    w.run(180_000);
    let held = w.held_ms;
    let rung = rung_over(&mut w, 180_000, 300_000);
    Outcome {
        rung,
        fps: w.video(180_000, 300_000).0,
        held: (w.held_ms - held) as f64 / 120_000.0,
        verified: w.path.verified(),
        voice: w.lateness(180_000, 300_000),
    }
}

const LINKS: [u64; 6] = [
    300_000, 800_000, 2_000_000, 3_000_000, 5_000_000, 20_000_000,
];

/// What is on the screen while the trouble passes. A screen that never moves is the
/// one that matters most and was once not looked at here at all: it is what a share
/// mostly is — a page somebody is reading — and it sends next to nothing at any rung,
/// so a controller that only tries for more with a rung "in use" never tries on it.
const SCREENS: [(Content, &str); 2] = [(Content::Busy, "busy"), (Content::Still, "still")];

/// ... and what is being sent: a screen, a still screen, or a screen and a camera at
/// once — which share the link, and with it everything a stall does to what is on it.
const SENDING: [(Content, bool, &str); 3] = [
    (Content::Busy, false, "a busy screen"),
    (Content::Still, false, "a still screen"),
    (Content::Busy, true, "screen and camera"),
];

/// What kinds of stall there are, and how each is put into the model.
const KINDS: [&str; 3] = ["link", "both ways", "far end"];

fn stall_on(w: &mut World, kind: &str, bps: u64, windows: &[(u64, u64)]) {
    match kind {
        "link" => w.capacity = stalled(bps, windows),
        "both ways" => {
            w.capacity = stalled(bps, windows);
            w.both_ways = true;
        }
        _ => w.rx_stalls = windows.to_vec(),
    }
}

// ── The gates. ──
//
// Every one compares a call with trouble in it against the same call without, or asks
// how long the way back took: what is promised is never a number the controller has to
// hit on some link, but that trouble which passes leaves the call where it found it.

/// Fewer links, seeds and distances in a debug build, where the whole of it is minutes.
fn thorough() -> bool {
    !cfg!(debug_assertions)
}

fn seeds() -> &'static [u32] {
    if thorough() {
        &SEEDS
    } else {
        &SEEDS[..1]
    }
}

/// Every random stream, with each kind of screen.
fn on_every_screen() -> impl Iterator<Item = (u32, (Content, &'static str))> {
    seeds()
        .iter()
        .flat_map(|seed| SCREENS.map(|screen| (*seed, screen)))
}

fn fail_if_any(broken: Vec<String>, runs: usize) {
    assert!(
        broken.is_empty(),
        "{} of {runs} runs broke a promise:\n{}",
        broken.len(),
        broken.join("\n")
    );
}

/// **What one event costs is bounded.** A path that stops for a moment and starts
/// again — the link itself, one way or both, or the far end's own loop held up — costs
/// the frames that could not be sent meanwhile, and a hold while it is made sure of.
/// It does not cost the rate. However often it happens: the share is, minutes later,
/// within a rung of where the same link has it with no stalls at all.
#[test]
fn a_path_that_stops_for_a_moment_now_and_then_is_not_talked_down() {
    let mut broken = Vec::new();
    let mut runs = 0;
    let delays: &[u64] = if thorough() { &[10, 150] } else { &[60] };
    let patterns: &[(u64, u64)] = if thorough() {
        &[
            (100, 5_000),
            (150, 10_000),
            (250, 5_000),
            (400, 10_000),
            (700, 20_000),
        ]
    } else {
        &[(150, 10_000), (250, 5_000)]
    };
    for bps in LINKS {
        for &delay in delays {
            for whole in [false, true] {
                for (&seed, (content, camera, sending)) in
                    seeds().iter().flat_map(|seed| SENDING.map(|s| (seed, s)))
                {
                    let calm = outcome(bps, delay, whole, seed, |w| {
                        w.content = content;
                        w.on[CAMERA] = camera;
                    });
                    for &(len, every) in patterns {
                        for kind in KINDS {
                            runs += 1;
                            let windows = stalls(len, every, 300_000);
                            let o = outcome(bps, delay, whole, seed, |w| {
                                w.content = content;
                                w.on[CAMERA] = camera;
                                stall_on(w, kind, bps, &windows)
                            });
                            let tag = format!(
                                "{bps} bps, {delay} ms, whole {whole}, seed {seed:x}, {sending}, \
                                 {kind} stalls {len} ms every {} s",
                                every / 1000
                            );
                            // The voice is late by a stall for as long as the stall
                            // lasts, and for as long again on a link with little to
                            // spare, while what the stall held up gets through — and
                            // nothing here can help that. What it must not be is late
                            // by *more*: by video that was sent into the stall, or
                            // after it at a rate the link did not have.
                            let most = 2 * len as i64 + 200;
                            let beyond = o.voice_over(most) - calm.voice_over(200);
                            if beyond > 0.01 {
                                broken.push(format!(
                                    "{tag}: {:.1} % of the voice more than {most} ms late",
                                    o.voice_over(most) * 100.0,
                                ));
                            }
                            if o.rung > calm.rung + 1.5 {
                                broken.push(format!(
                                    "{tag}: rung {:.1}, and {:.1} without the stalls",
                                    o.rung, calm.rung
                                ));
                            }
                            // (A rung down is a third fewer frames by itself, and the
                            // stalls and the holds after them are frames not sent: half
                            // is what "within a rung, and not frozen" comes to. What
                            // this was written against managed a fiftieth.)
                            if o.fps < calm.fps * 0.5 {
                                broken.push(format!(
                                    "{tag}: {:.1} fps, and {:.1} without the stalls",
                                    o.fps, calm.fps
                                ));
                            }
                        }
                    }
                }
            }
        }
    }
    fail_if_any(broken, runs);
}

/// The same of the sender's own loop standing still — a laptop suspended for a moment,
/// a process starved of its core. Short, and the voice it owes goes out in a burst;
/// longer, and its cadence starts again from where it woke, every frame from then on
/// offset from the ones before. Neither says anything about the link.
#[test]
fn the_senders_own_loop_standing_still_is_not_held_against_the_link() {
    let mut broken = Vec::new();
    let mut runs = 0;
    let delays: &[u64] = if thorough() { &[10, 60, 150] } else { &[60] };
    for bps in LINKS {
        for &delay in delays {
            for &seed in seeds() {
                let calm = outcome(bps, delay, false, seed, |_| {});
                for (len, every) in [
                    (120u64, 10_000u64),
                    (300, 10_000),
                    (600, 20_000),
                    (1_500, 30_000),
                    (3_000, 60_000),
                ] {
                    runs += 1;
                    let windows = stalls(len, every, 300_000);
                    let o = outcome(bps, delay, false, seed, |w| w.tx_stalls = windows.clone());
                    let tag = format!(
                        "{bps} bps, {delay} ms, seed {seed:x}, sender stalled {len} ms every {} s",
                        every / 1000
                    );
                    if o.rung > calm.rung + 1.0 {
                        broken.push(format!(
                            "{tag}: rung {:.1}, and {:.1} without",
                            o.rung, calm.rung
                        ));
                    }
                    if o.fps < calm.fps * 0.7 {
                        broken.push(format!(
                            "{tag}: {:.1} fps, and {:.1} without",
                            o.fps, calm.fps
                        ));
                    }
                }
            }
        }
    }
    fail_if_any(broken, runs);
}

/// How long the way back may take, from where the trouble ends to the rung it began at.
/// Most of it is not climbing: a link that has just refused more is not asked again at
/// once, and how long it is left alone doubles each time it refuses.
pub(super) const BACK_WITHIN: u64 = 90;

/// **There is always a way back.** A dip to almost nothing — under what the lowest
/// rungs need, under what the voice alone needs — for seconds or for half a minute,
/// and then the link as it was. The share is back on the rung it had within
/// [`BACK_WITHIN`] seconds, from however low it was taken, with the voice on time.
#[test]
fn a_dip_however_deep_leaves_a_way_back() {
    let mut broken = Vec::new();
    let mut runs = 0;
    let delays: &[u64] = if thorough() { &[20, 150] } else { &[20] };
    for slot in [SCREEN, CAMERA] {
        for bps in LINKS {
            for (dip, secs) in [
                (50_000u64, 3u64),
                (100_000, 3),
                (100_000, 10),
                (100_000, 30),
                (200_000, 10),
            ] {
                if dip * 2 > bps {
                    continue;
                }
                for whole in [false, true] {
                    for &delay in delays {
                        for (seed, (content, screen)) in on_every_screen() {
                            runs += 1;
                            let mut w = World::new(bps);
                            w.delay = vec![(0, delay)];
                            w.whole_frames = whole;
                            w.rng = seed;
                            w.content = content;
                            let end = 60_000 + secs * 1000;
                            w.capacity = vec![(0, bps), (60_000, dip), (end, bps)];
                            w.run(2_000);
                            w.share(slot);
                            // The rung it had settled at, a trial's worth of leeway.
                            let mut before = usize::MAX;
                            for at in (40_000..60_000).step_by(1_000) {
                                w.run(at);
                                before = before.min(old_rung(&w.path, slot));
                            }
                            let tag = format!(
                                "{} ({screen}) on {bps} bps, {delay} ms, whole {whole}, seed {seed:x}, \
                                 {} kbit/s for {secs} s",
                                if slot == SCREEN { "screen" } else { "camera" },
                                dip / 1000
                            );
                            let until = end + BACK_WITHIN * 1000;
                            if back_within(&mut w, slot, before + 1, end, until).is_none() {
                                broken.push(format!(
                                    "{tag}: still at rung {} (verified {:.0}) {BACK_WITHIN} s \
                                     later, from rung {before}",
                                    old_rung(&w.path, slot),
                                    w.path.verified()
                                ));
                            }
                            w.run(end + 180_000);
                            let (_, p95, _) = w.voice(end + 15_000, end + 180_000);
                            if p95 > 200 {
                                broken.push(format!("{tag}: voice late p95 {p95} ms afterwards"));
                            }
                        }
                    }
                }
            }
        }
    }
    fail_if_any(broken, runs);
}

/// ... and from wherever it *started*. A share begun on a link that could barely carry
/// the voice has never been anywhere but the bottom; when the link becomes a good one,
/// it gets to the rung a share begun on the good link gets.
#[test]
fn a_share_begun_on_a_poor_link_follows_it_up_when_it_improves() {
    let mut broken = Vec::new();
    let mut runs = 0;
    for slot in [SCREEN, CAMERA] {
        for start in [150_000u64, 200_000, 300_000] {
            for bps in [800_000u64, 3_000_000, 20_000_000] {
                for whole in [false, true] {
                    for (seed, (content, screen)) in on_every_screen() {
                        runs += 1;
                        let mut w = World::new(start);
                        w.whole_frames = whole;
                        w.rng = seed;
                        w.content = content;
                        w.capacity = vec![(0, start), (40_000, bps)];
                        w.run(2_000);
                        w.share(slot);
                        // The rung the good link gives a share that starts on it.
                        let mut calm = World::new(bps);
                        calm.whole_frames = whole;
                        calm.rng = seed;
                        calm.content = content;
                        calm.run(2_000);
                        calm.share(slot);
                        let mut settled = usize::MAX;
                        for at in (40_000..60_000).step_by(1_000) {
                            calm.run(at);
                            settled = settled.min(old_rung(&calm.path, slot));
                        }
                        let until = 40_000 + BACK_WITHIN * 1000;
                        if back_within(&mut w, slot, settled + 1, 40_000, until).is_none() {
                            broken.push(format!(
                                "{} ({screen}) begun on {start} bps, whole {whole}, seed {seed:x}: at rung \
                                 {} (verified {:.0}) {BACK_WITHIN} s after the link became \
                                 {bps} bps, where a share begun there has rung {settled}",
                                if slot == SCREEN { "screen" } else { "camera" },
                                old_rung(&w.path, slot),
                                w.path.verified()
                            ));
                        }
                    }
                }
            }
        }
    }
    fail_if_any(broken, runs);
}

// ── The tables the gates were set from, kept for the next time one is in question:
//    run them on both sides of a change and read them side by side. ──

#[test]
#[ignore = "a table to read: what stalls cost on every link, beside the same link without them"]
fn survey_stalls() {
    for bps in LINKS {
        for delay in [20u64, 150] {
            let calm = outcome(bps, delay, false, SEEDS[0], |_| {});
            eprintln!(
                "{bps:>8} bps {delay:>3} ms  calm: rung {:.1} fps {:.1} verified {:.0}k",
                calm.rung,
                calm.fps,
                calm.verified / 1000.0
            );
            for (len, every) in [
                (100u64, 5_000u64),
                (150, 10_000),
                (250, 5_000),
                (250, 30_000),
                (400, 10_000),
                (700, 20_000),
            ] {
                let mut line = format!("    {len} ms every {:>2} s:", every / 1000);
                for kind in KINDS {
                    for whole in [false, true] {
                        let windows = stalls(len, every, 300_000);
                        let o = outcome(bps, delay, whole, SEEDS[0], |w| {
                            stall_on(w, kind, bps, &windows)
                        });
                        line += &format!(
                            " [{kind}{}] r{:.1} {:.1}fps held {:.0}%",
                            if whole { " whole" } else { "" },
                            o.rung,
                            o.fps,
                            o.held * 100.0
                        );
                    }
                }
                eprintln!("{line}");
            }
        }
    }
}

#[test]
#[ignore = "a trace to read: one stalled link, by BPS / DELAY / WHOLE / KIND / LEN / EVERY / SECS"]
fn trace_stalls() {
    let env = |k: &str| std::env::var(k).ok();
    let num = |k: &str, or: u64| env(k).and_then(|v| v.parse().ok()).unwrap_or(or);
    let bps = num("BPS", 5_000_000);
    let secs = num("SECS", 120);
    let kind = env("KIND").unwrap_or("link".into());
    let windows = stalls(num("LEN", 250), num("EVERY", 5_000), secs * 1000);
    let mut w = World::new(bps);
    w.delay = vec![(0, num("DELAY", 20))];
    w.whole_frames = env("WHOLE").is_some();
    if let Some(seed) = env("SEED").and_then(|v| u32::from_str_radix(&v, 16).ok()) {
        w.rng = seed;
    }
    stall_on(&mut w, &kind, bps, &windows);
    w.run(2_000);
    w.share(SCREEN);
    if env("CAMERA").is_some() {
        w.share(CAMERA);
    }
    w.run(secs * 1000);
}

/// When, after `from`, a track is first back at `rung` or better for five seconds
/// running — in seconds after `from`, looking no further than `until`.
fn back_within(w: &mut World, slot: usize, rung: usize, from: u64, until: u64) -> Option<u64> {
    let mut good = 0;
    let mut at = from;
    while at <= until {
        w.run(at);
        good = if old_rung(&w.path, slot) <= rung {
            good + 1
        } else {
            0
        };
        if good >= 5 {
            return Some((at - from) / 1000 - 4);
        }
        at += 1_000;
    }
    None
}

#[test]
#[ignore = "a table to read: how long the way back from a dip takes, on every link"]
fn survey_dips() {
    for slot in [SCREEN, CAMERA] {
        for bps in LINKS {
            let mut line = format!(
                "{} {bps:>8}:",
                if slot == SCREEN { "screen" } else { "camera" }
            );
            for (dip, secs) in [
                (50_000u64, 3u64),
                (100_000, 3),
                (100_000, 10),
                (100_000, 30),
                (200_000, 10),
            ] {
                if dip * 2 > bps {
                    continue;
                }
                let mut worst = (0u64, 0i64);
                let mut never = 0;
                for whole in [false, true] {
                    for delay in [20u64, 150] {
                        for seed in SEEDS {
                            let mut w = World::new(bps);
                            w.delay = vec![(0, delay)];
                            w.whole_frames = whole;
                            w.rng = seed;
                            let end = 60_000 + secs * 1000;
                            w.capacity = vec![(0, bps), (60_000, dip), (end, bps)];
                            w.run(2_000);
                            w.share(slot);
                            // The rung it had settled at, between trials.
                            let mut before = usize::MAX;
                            for at in (40_000..60_000).step_by(1_000) {
                                w.run(at);
                                before = before.min(old_rung(&w.path, slot));
                            }
                            let before = before + 1;
                            match back_within(&mut w, slot, before, end, end + 180_000) {
                                Some(took) => worst.0 = worst.0.max(took),
                                None => never += 1,
                            }
                            w.run(end + 180_000);
                            worst.1 = worst.1.max(w.voice(end + 15_000, end + 180_000).1);
                        }
                    }
                }
                line += &format!(
                    " [{}k {secs}s] back ≤{}s{} voice p95 ≤{}",
                    dip / 1000,
                    worst.0,
                    if never > 0 {
                        format!(" NEVER×{never}")
                    } else {
                        String::new()
                    },
                    worst.1
                );
            }
            eprintln!("{line}");
        }
    }
}

#[test]
#[ignore = "a table to read: what the sender's own loop standing still costs, on every link"]
fn survey_sender_stalls() {
    for bps in LINKS {
        for delay in [20u64, 150] {
            let calm = outcome(bps, delay, false, SEEDS[0], |_| {});
            let mut line = format!(
                "{bps:>8} bps {delay:>3} ms  calm r{:.1} {:.1}fps |",
                calm.rung, calm.fps
            );
            for (len, every) in [
                (120u64, 10_000u64),
                (300, 10_000),
                (600, 20_000),
                (1_500, 30_000),
                (3_000, 60_000),
            ] {
                let windows = stalls(len, every, 300_000);
                let o = outcome(bps, delay, false, SEEDS[0], |w| {
                    w.tx_stalls = windows.clone()
                });
                line += &format!(
                    " [{len} ms/{} s] r{:.1} {:.1}fps held {:.0}%",
                    every / 1000,
                    o.rung,
                    o.fps,
                    o.held * 100.0
                );
            }
            eprintln!("{line}");
        }
    }
}

#[test]
#[ignore = "a table to read: a share that starts on a slow link which then becomes a fast one"]
fn survey_slow_starts() {
    for slot in [SCREEN, CAMERA] {
        for start in [150_000u64, 200_000, 300_000] {
            let mut line = format!(
                "{} from {start:>6}:",
                if slot == SCREEN { "screen" } else { "camera" }
            );
            for bps in [800_000u64, 3_000_000, 20_000_000] {
                let mut worst = 0;
                let mut never = 0;
                for whole in [false, true] {
                    for seed in SEEDS {
                        let mut w = World::new(start);
                        w.whole_frames = whole;
                        w.rng = seed;
                        w.capacity = vec![(0, start), (40_000, bps)];
                        w.run(2_000);
                        w.share(slot);
                        // The rung the same link gives a share that starts on it.
                        let mut calm = World::new(bps);
                        calm.whole_frames = whole;
                        calm.rng = seed;
                        calm.run(2_000);
                        calm.share(slot);
                        let mut settled = usize::MAX;
                        for at in (40_000..60_000).step_by(1_000) {
                            calm.run(at);
                            settled = settled.min(old_rung(&calm.path, slot));
                        }
                        match back_within(&mut w, slot, settled + 1, 40_000, 220_000) {
                            Some(took) => worst = worst.max(took),
                            None => never += 1,
                        }
                    }
                }
                line += &format!(
                    " [to {}k] there ≤{worst}s{}",
                    bps / 1000,
                    if never > 0 {
                        format!(" NEVER×{never}")
                    } else {
                        String::new()
                    }
                );
            }
            eprintln!("{line}");
        }
    }
}

#[test]
#[ignore = "a trace to read: one dip, by SLOT=camera / BPS / DIP / DIPSECS / DELAY / WHOLE / SEED / CONTENT"]
fn trace_dip() {
    let env = |k: &str| std::env::var(k).ok();
    let num = |k: &str, or: u64| env(k).and_then(|v| v.parse().ok()).unwrap_or(or);
    let bps = num("BPS", 300_000);
    let slot = if env("SLOT").as_deref() == Some("camera") {
        CAMERA
    } else {
        SCREEN
    };
    let mut w = World::new(bps);
    w.delay = vec![(0, num("DELAY", 20))];
    w.whole_frames = env("WHOLE").is_some();
    if let Some(seed) = env("SEED").and_then(|v| u32::from_str_radix(&v, 16).ok()) {
        w.rng = seed;
    }
    if env("CONTENT").as_deref() == Some("still") {
        w.content = Content::Still;
    }
    let end = 60_000 + num("DIPSECS", 3) * 1000;
    w.capacity = vec![(0, bps), (60_000, num("DIP", 100_000)), (end, bps)];
    w.run(2_000);
    w.share(slot);
    w.run(end + 180_000);
    eprintln!(
        "voice afterwards {:?}",
        w.voice(end + 15_000, end + 180_000)
    );
}
