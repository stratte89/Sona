//! The promises, checked on every link rather than on the ones somebody thought of.

use super::*;

#[test]
#[ignore = "a trace to read, not a check: UPLINK_TRACE=1, with BPS / SECS / JITTER / DELAY2 / WHOLE"]
fn trace() {
    let env = |k: &str| std::env::var(k).ok().and_then(|v| v.parse::<u64>().ok());
    let w = shared_with(
        env("BPS").unwrap_or(800_000),
        env("SECS").unwrap_or(30),
        env("CAMERA").is_some(),
        |w| {
            w.jitter = env("JITTER").unwrap_or(0);
            if let Some(seed) = env("SEED") {
                w.rng = seed as u32;
            }
            w.whole_frames = env("WHOLE").is_some();
            w.sound = env("SOUND").is_some();
            match std::env::var("CONTENT").as_deref() {
                Ok("still") => w.content = Content::Still,
                Ok("bursts") => w.content = Content::Bursts,
                _ => {}
            }
            if let Some(later) = env("DELAY2") {
                w.delay = vec![(0, 30), (20_000, later)];
            }
            if let Some(delay) = env("DELAY") {
                w.delay = vec![(0, delay)];
            }
            if let Some(to) = env("COLLAPSE") {
                let bps = w.capacity[0].1;
                w.capacity = vec![(0, bps), (20_000, to), (50_000, bps)];
            }
            if let Some(gap) = env("OUTAGE") {
                let bps = w.capacity[0].1;
                w.capacity = vec![(0, bps), (20_000, 0), (20_000 + gap, bps)];
            }
        },
    );
    let (fps, p90) = w.video(10_000, w.ms);
    eprintln!("fps {fps:.1} p90 {p90} voice {:?}", w.voice(8_000, w.ms));
}

/// Not one link but hundreds: every combination of rate, distance, acknowledgement
/// style and content, several random streams each, five simulated minutes apiece — and
/// the same few promises checked on all of them. The named tests above say what should
/// happen in the cases someone thought of; this is for the ones nobody did.
#[test]
fn the_promises_hold_on_every_link() {
    let mut broken = Vec::new();
    let mut runs = 0;
    // All of it in an optimised build; a cross-section in a debug one, where the full
    // sweep is minutes.
    let thorough = !cfg!(debug_assertions);
    let delays: &[u64] = if thorough {
        &[10, 60, 150, 300]
    } else {
        &[10, 150]
    };
    let seeds: &[u32] = if thorough { &SEEDS } else { &SEEDS[..1] };
    for bps in [
        180_000u64, 250_000, 300_000, 400_000, 600_000, 800_000, 1_200_000, 2_000_000, 5_000_000,
        20_000_000,
    ] {
        for &delay in delays {
            for whole in [false, true] {
                for (content, name) in [
                    (Content::Busy, "busy"),
                    (Content::Bursts, "bursts"),
                    (Content::Still, "still"),
                ] {
                    for &seed in seeds {
                        runs += 1;
                        let w = shared(bps, 300, |w| {
                            w.delay = vec![(0, delay)];
                            w.whole_frames = whole;
                            w.content = content;
                            w.rng = seed;
                        });
                        let tag =
                            format!("{bps} bps, {delay} ms, whole {whole}, {name}, seed {seed:x}");
                        let (_, p95, worst) = w.voice(15_000, 300_000);
                        let (fps, age) = w.video(15_000, 300_000);
                        let hopeless = bps < 250_000;
                        if !w.path.steered() {
                            broken.push(format!("{tag}: stopped steering"));
                        }
                        let bound = match bps {
                            _ if hopeless => 500,
                            // Video has barely more than the voice's own rate to work
                            // with: every attempt at more is felt, and how much is luck
                            // — the same link gives anything from 0 to 400 ms from one
                            // random stream to the next, whatever is changed above.
                            0..=250_000 => 400,
                            _ => 200,
                        };
                        if p95 > bound {
                            broken.push(format!("{tag}: voice late p95 {p95} ms"));
                        }
                        if worst > 1500 {
                            broken.push(format!("{tag}: voice {worst} ms late at worst"));
                        }
                        let least = match content {
                            Content::Still => 0.05,
                            _ if hopeless => 0.1,
                            _ => 1.0,
                        };
                        if fps < least {
                            broken.push(format!("{tag}: {fps:.2} frames a second"));
                        }
                        if !hopeless && age > 2500 {
                            broken.push(format!("{tag}: p90 frame age {age} ms"));
                        }
                        if bps >= 5_000_000
                            && matches!(content, Content::Busy)
                            && (old_rung(&w.path, SCREEN) > 1 || fps < 15.0)
                        {
                            broken.push(format!(
                                "{tag}: an ample link at rung {} and {fps:.1} fps",
                                old_rung(&w.path, SCREEN)
                            ));
                        }
                        // Settled shares do not keep paying for keyframes.
                        let keys = w.keyframes(60_000, 300_000);
                        if keys > 6 {
                            broken.push(format!("{tag}: {keys} keyframes in four minutes"));
                        }
                    }
                }
            }
        }
    }
    assert!(
        broken.is_empty(),
        "{} of {runs} runs broke a promise:\n{}",
        broken.len(),
        broken.join("\n")
    );
}

fn trouble_on(w: &mut World, trouble: &str, bps: u64) {
    match trouble {
        "collapse" => w.capacity = vec![(0, bps), (60_000, bps / 4), (150_000, bps)],
        "outage" => w.capacity = vec![(0, bps), (60_000, 0), (68_000, bps)],
        "longer" => w.delay = vec![(0, 30), (60_000, 230)],
        "jitter" => w.jitter = 150,
        // A route that is longer for twenty seconds and then itself again; a minute of
        // jitter that passes. Trouble that *ends* — which is where what was learned
        // from it has to end too.
        "detour" => w.delay = vec![(0, 30), (60_000, 380), (80_000, 30)],
        "spell" => {
            w.jitter = 150;
            w.jitter_span = Some((60_000, 120_000));
        }
        _ => w.report_gap = Some((60_000, 70_000)),
    }
}

/// The same, for links that change under a call: a collapse and recovery, an outage,
/// a route that gets longer, a path that starts to jitter, the way back going quiet.
/// What is promised is how the call looks once the event is over.
#[test]
fn the_promises_hold_after_every_kind_of_trouble() {
    let mut broken = Vec::new();
    let mut runs = 0;
    let seeds: &[u32] = if cfg!(debug_assertions) {
        &SEEDS[..1]
    } else {
        &SEEDS
    };
    for bps in [400_000u64, 1_200_000, 5_000_000] {
        for trouble in [
            "collapse", "outage", "longer", "jitter", "quiet", "detour", "spell",
        ] {
            for whole in [false, true] {
                for &seed in seeds {
                    runs += 1;
                    let w = shared(bps, 300, |w| {
                        w.whole_frames = whole;
                        w.rng = seed;
                        trouble_on(w, trouble, bps);
                    });
                    let tag = format!("{bps} bps, {trouble}, whole {whole}, seed {seed:x}");
                    if !w.path.steered() {
                        broken.push(format!("{tag}: stopped steering"));
                    }
                    // The last hundred seconds: long after any of it.
                    let (_, p95, _) = w.voice(200_000, 300_000);
                    let (fps, age) = w.video(200_000, 300_000);
                    // A path that jitters, or got longer, is late by itself; what is
                    // promised there is the picture.
                    let own = matches!(trouble, "jitter" | "longer");
                    if !own && p95 > 200 {
                        broken.push(format!("{tag}: voice late p95 {p95} ms afterwards"));
                    }
                    if fps < 2.0 || age > 2500 {
                        broken.push(format!("{tag}: {fps:.1} fps, p90 age {age} ms afterwards"));
                    }
                    // (A path that jitters is offered less, off and on; not much less.)
                    let lowest = if trouble == "jitter" { 4 } else { 2 };
                    if bps >= 5_000_000 && old_rung(&w.path, SCREEN) > lowest {
                        broken.push(format!(
                            "{tag}: still at rung {} long after",
                            old_rung(&w.path, SCREEN)
                        ));
                    }
                }
            }
        }
    }
    assert!(
        broken.is_empty(),
        "{} of {runs} runs broke a promise:\n{}",
        broken.len(),
        broken.join("\n")
    );
}

#[test]
#[ignore = "a trace to read: one case of the trouble sweep, by TROUBLE / BPS / WHOLE / SEED"]
fn trace_trouble() {
    let env = |k: &str| std::env::var(k).ok();
    let bps = env("BPS")
        .and_then(|v| v.parse().ok())
        .unwrap_or(400_000u64);
    let trouble = env("TROUBLE").unwrap_or("collapse".into());
    let w = shared(bps, 300, |w| {
        w.whole_frames = env("WHOLE").is_some();
        if let Some(seed) = env("SEED").and_then(|v| u32::from_str_radix(&v, 16).ok()) {
            w.rng = seed;
        }
        trouble_on(w, &trouble, bps);
    });
    eprintln!(
        "voice 200-300 {:?} video {:?}",
        w.voice(200_000, 300_000),
        w.video(200_000, 300_000)
    );
}

/// ... and on the links *between* the ones anybody would think to name. The ladder has
/// nine rungs; a link sits wherever it sits, and the awkward ones are those just short
/// of a rung, where the next step up almost fits. Every three per cent from 200 kbit/s
/// to 4 Mbit/s, moving screen and still.
#[test]
fn the_promises_hold_between_the_rungs() {
    let mut broken = Vec::new();
    let mut runs = 0;
    let step = if cfg!(debug_assertions) { 1.19 } else { 1.03 };
    let mut bps = 200_000f64;
    while bps < 4_000_000.0 {
        for (content, name) in [(Content::Busy, "busy"), (Content::Still, "still")] {
            for whole in [false, true] {
                runs += 1;
                let w = shared(bps as u64, 240, |w| {
                    w.delay = vec![(0, 60)];
                    w.whole_frames = whole;
                    w.content = content;
                });
                let tag = format!("{:.0} bps, whole {whole}, {name}", bps);
                let (_, p95, _) = w.voice(15_000, 240_000);
                let bound = if bps < 260_000.0 { 400 } else { 200 };
                if p95 > bound {
                    broken.push(format!("{tag}: voice late p95 {p95} ms"));
                }
                // Holding is for trouble. A steady link that has the video held a
                // fifth of the time is being fought, not followed.
                let held = w.held_ms as f64 / 238_000.0;
                if held > 0.2 {
                    broken.push(format!("{tag}: held {:.0} % of the time", held * 100.0));
                }
                if !w.path.steered() {
                    broken.push(format!("{tag}: stopped steering"));
                }
            }
        }
        bps *= step;
    }
    assert!(
        broken.is_empty(),
        "{} of {runs} runs broke a promise:\n{}",
        broken.len(),
        broken.join("\n")
    );
}

/// An encoder that cannot follow every rung — the hardware ones restart to change
/// their rate, and are run at one of three operating points instead (`Path::band`) —
/// is steered by the same trials. They test what they say they test all the same: a
/// rung on trial is padded up to the rung, whatever the encoder under it is set to.
#[test]
fn an_encoder_that_cannot_follow_every_rung_is_steered_all_the_same() {
    let mut broken = Vec::new();
    for bps in [
        300_000u64, 428_000, 800_000, 1_280_000, 2_000_000, 5_000_000, 20_000_000,
    ] {
        for delay in [20u64, 150] {
            for whole in [false, true] {
                let w = shared(bps, 240, |w| {
                    w.coarse = true;
                    w.delay = vec![(0, delay)];
                    w.whole_frames = whole;
                });
                let tag = format!("{bps} bps, {delay} ms, whole {whole}");
                let (_, p95, _) = w.voice(15_000, 240_000);
                let (fps, _) = w.video(15_000, 240_000);
                if p95 > 200 {
                    broken.push(format!("{tag}: voice late p95 {p95} ms"));
                }
                if fps < 1.0 || !w.path.steered() {
                    broken.push(format!("{tag}: {fps:.1} fps"));
                }
            }
        }
    }
    assert!(broken.is_empty(), "{}", broken.join("\n"));
}
