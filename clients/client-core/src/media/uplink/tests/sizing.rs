//! The size of a share's picture: what its encoder's quantiser says the picture needs,
//! within what the link can afford a keyframe of (`quant`, `climb::size_by_quantiser`).
//!
//! The model's encoder has a quantiser for this (`World::quantiser`): six more per
//! halving of the bits a frame is given, five more per doubling of its pixels, from how
//! hard the motion is to code; a picture that is not moving refined to the floor within
//! a few frames. Those are the measured figures, from game footage through the real
//! screen encoder. What is checked is what that is for, on every link it matters on:
//! a still screen gets its size where the link can afford the keyframe and not where it
//! cannot; fast motion is made smaller and kept so; a picture that comes and goes does
//! not pay a keyframe each time; and without a quantiser to read, the size follows the
//! rung exactly as it did.

use super::*;

const FULL: u32 = 1920;

/// When the screen was first at `width` or wider, ms into the call.
fn first_at(w: &World, width: u32) -> Option<u64> {
    w.widths
        .iter()
        .find(|(_, at)| *at >= width)
        .map(|(ms, _)| *ms)
}

/// Changes of width in `[from, to)`.
fn changes(w: &World, from: u64, to: u64) -> Vec<(u64, u32)> {
    w.widths
        .iter()
        .copied()
        .filter(|(ms, _)| (from..to).contains(ms))
        .collect()
}

/// The random streams: all three in an optimised build, one in a debug one (where these
/// are minutes, not seconds).
fn seeds() -> &'static [u32] {
    if cfg!(debug_assertions) {
        &SEEDS[..1]
    } else {
        &SEEDS
    }
}

fn fail_if_any(broken: Vec<String>, runs: usize) {
    assert!(
        broken.is_empty(),
        "{} of {runs} runs:\n  {}",
        broken.len(),
        broken.join("\n  ")
    );
}

/// A game's menu, a paused video, a slide — not moving, and with a keyframe that a modest
/// link can carry in a second. It used to be held at the rung's width, 1280 or 1440 on
/// these links, and so blurry for nothing: a still picture is refined to the floor
/// quantiser at any size within a second. Now it is shown at full size — and what that
/// costs the voice is held to two bounds: once settled, the one `costs` holds any still
/// screen to (no more than four holds and two seconds of late voice in seven minutes);
/// and on the way, no more than a second more than the same call sized by the rung.
#[test]
fn a_still_screen_on_a_modest_link_is_shown_at_full_size() {
    let mut broken = Vec::new();
    let mut runs = 0;
    for bps in [500_000u64, 650_000, 800_000, 1_200_000] {
        for whole in [false, true] {
            for &seed in seeds() {
                runs += 1;
                let call = |qp: bool, until: u64| {
                    let mut w = World::new(bps);
                    w.content = Content::Still;
                    w.key_scale = 0.25;
                    w.whole_frames = whole;
                    w.rng = seed;
                    w.qp = qp;
                    w.run(2_000);
                    w.share(SCREEN);
                    w.run(60_000);
                    let climb = w.seconds_late(2_000, 60_000, 100);
                    w.run(180_000);
                    let holds = w.holds;
                    w.run(until);
                    (w, climb, holds)
                };
                let tag = format!("{bps} bit/s, whole {whole}, seed {seed:x}");
                let (w, climb, holds) = call(true, 600_000);
                let at = first_at(&w, FULL);
                if at.is_none_or(|ms| ms > 62_000) || w.path.width() != FULL {
                    broken.push(format!(
                        "{tag}: full size at {at:?} ms, {} wide at the end",
                        w.path.width()
                    ));
                }
                let (settled, holds) = (w.seconds_late(180_000, 600_000, 100), w.holds - holds);
                if holds > 4 || settled > 2.0 {
                    broken.push(format!(
                        "{tag}: {holds} holds and {settled:.1} s of late voice in seven minutes"
                    ));
                }
                let (_, by_rung, _) = call(false, 60_000);
                if climb > by_rung + 1.0 {
                    broken.push(format!(
                        "{tag}: {climb:.1} s of late voice in the first minute, {by_rung:.1} s \
                         sized by the rung"
                    ));
                }
            }
        }
    }
    fail_if_any(broken, runs);
}

/// A page of text has a keyframe six times a game menu's; on a link that cannot carry
/// that in a second it is never asked to, however still the page — at no moment of the
/// call, not even briefly.
#[test]
fn a_link_too_small_for_the_full_size_keyframe_never_gets_one() {
    let mut broken = Vec::new();
    let mut runs = 0;
    for bps in [250_000u64, 300_000, 400_000, 500_000] {
        for (content, name) in [(Content::Still, "still"), (Content::Bursts, "bursts")] {
            for &seed in seeds() {
                runs += 1;
                let w = shared(bps, 240, |w| {
                    w.content = content;
                    w.rng = seed;
                });
                if let Some(at) = first_at(&w, FULL) {
                    broken.push(format!(
                        "{bps} bit/s, {name}, seed {seed:x}: full size at {at} ms"
                    ));
                }
            }
        }
    }
    fail_if_any(broken, runs);
}

/// A still screen at full size that starts moving fast — a game: menu, then play. At full
/// size its quantiser is pinned near the top; it is made smaller, and stays smaller for
/// as long as it moves (no climbing back into the size it just drowned in).
#[test]
fn fast_motion_is_made_smaller_and_kept_smaller() {
    let mut broken = Vec::new();
    let mut runs = 0;
    for bps in [800_000u64, 1_200_000, 2_000_000, 5_000_000] {
        for whole in [false, true] {
            for &seed in seeds() {
                runs += 1;
                let mut w = shared(bps, 60, |w| {
                    w.content = Content::Still;
                    w.key_scale = 0.25;
                    w.whole_frames = whole;
                    w.rng = seed;
                });
                let tag = format!("{bps} bit/s, whole {whole}, seed {seed:x}");
                if w.path.width() != FULL {
                    broken.push(format!("{tag}: still screen at {}", w.path.width()));
                    continue;
                }
                w.content = Content::Busy;
                w.motion_qp = 44.0;
                w.run(240_000);
                // Down within a hold and the drowning window of its starting to move.
                let down = changes(&w, 60_000, 240_000).first().copied();
                if down.is_none_or(|(ms, width)| ms > 60_000 + 20_000 || width >= FULL) {
                    broken.push(format!("{tag}: first change after it moved: {down:?}"));
                }
                let back = changes(&w, 60_000, 240_000)
                    .iter()
                    .any(|(_, width)| *width >= FULL);
                if back || w.path.width() >= FULL {
                    broken.push(format!("{tag}: back at full size while moving"));
                }
                // ... and not stepped down and up between sizes either.
                let steps = changes(&w, 60_000, 240_000);
                if steps.len() > 3 {
                    broken.push(format!("{tag}: {} changes of size: {steps:?}", steps.len()));
                }
            }
        }
    }
    fail_if_any(broken, runs);
}

/// The same motion, from the start: never at full size on a link whose top rung cannot
/// carry it (the top rung is 3 Mb/s; fast motion needs about twice that at 1920 wide),
/// and not the smallest picture on a link with room.
#[test]
fn fast_motion_from_the_start_is_never_full_size() {
    let mut broken = Vec::new();
    for bps in [800_000u64, 2_000_000, 5_000_000, 20_000_000] {
        for &seed in seeds() {
            let w = shared(bps, 120, |w| {
                w.motion_qp = 42.0;
                w.rng = seed;
            });
            let tag = format!("{bps} bit/s, seed {seed:x}");
            if let Some(at) = first_at(&w, FULL) {
                broken.push(format!("{tag}: full size at {at} ms"));
            }
            if bps >= 5_000_000 && w.path.width() < 1280 {
                broken.push(format!("{tag}: {} wide on an ample link", w.path.width()));
            }
        }
    }
    assert!(broken.is_empty(), "{}", broken.join("\n"));
}

/// Still for a while, moving for a while, again and again — slides with a video in them,
/// a game between rounds. Every change of size is a keyframe; the picture changes size
/// no more often than the hold between changes allows, and the voice is not late for it.
#[test]
fn a_picture_that_comes_and_goes_changes_size_no_more_often_than_the_hold_allows() {
    let mut broken = Vec::new();
    let mut runs = 0;
    for bps in [800_000u64, 1_500_000, 3_000_000] {
        for period in [10_000u64, 20_000, 30_000] {
            for motion in [32.0, 44.0] {
                for &seed in seeds() {
                    runs += 1;
                    let w = shared(bps, 300, |w| {
                        w.content = Content::Bursts;
                        w.burst_ms = period;
                        w.motion_qp = motion;
                        w.key_scale = 0.25;
                        w.rng = seed;
                    });
                    let tag = format!(
                        "{bps} bit/s, {} s each, motion {motion}, seed {seed:x}",
                        period / 1000
                    );
                    let steps = changes(&w, 30_000, 300_000);
                    let closest = steps
                        .windows(2)
                        .map(|p| p[1].0 - p[0].0)
                        .min()
                        .unwrap_or(u64::MAX);
                    if closest < WIDTH_HOLD.as_millis() as u64 {
                        broken.push(format!("{tag}: two changes {closest} ms apart: {steps:?}"));
                    }
                    // The voice: no worse than the same call, the same content coming and
                    // going, sized by the rung.
                    let (_, p95, _) = w.voice(15_000, 300_000);
                    let late = w.seconds_late(15_000, 300_000, 100);
                    let by_rung = shared(bps, 300, |w| {
                        w.content = Content::Bursts;
                        w.burst_ms = period;
                        w.motion_qp = motion;
                        w.key_scale = 0.25;
                        w.rng = seed;
                        w.qp = false;
                    });
                    let (_, rung_p95, _) = by_rung.voice(15_000, 300_000);
                    let rung_late = by_rung.seconds_late(15_000, 300_000, 100);
                    if p95 > rung_p95.max(60) + 30 || late > rung_late + 1.5 {
                        broken.push(format!(
                            "{tag}: voice late p95 {p95} ms, {late:.1} s; by the rung {rung_p95} \
                             ms, {rung_late:.1} s"
                        ));
                    }
                }
            }
        }
    }
    fail_if_any(broken, runs);
}

/// A backend whose bitstream the reader does not follow: the size is the rung's, exactly
/// as it was before there was a quantiser to read. (`survey_sizing` with `QP=off` beside
/// the same survey on the tree before this, for the whole trace.)
#[test]
fn without_a_quantiser_the_size_follows_the_rung() {
    // The still screen the quantiser takes to full size stays where the rung puts it...
    let w = shared(650_000, 120, |w| {
        w.content = Content::Still;
        w.key_scale = 0.25;
        w.qp = false;
    });
    assert!(w.path.width() <= 1440, "{} wide", w.path.width());
    assert_eq!(w.path.sized_by_qp(), Some(false));
    // ... and fast motion goes where the rung puts it, full size on an ample link.
    let w = shared(20_000_000, 60, |w| {
        w.motion_qp = 42.0;
        w.qp = false;
    });
    assert_eq!(w.path.width(), FULL);
    // A quantiser that stops being readable part of the way through hands the size back
    // to the rung.
    let mut w = shared(650_000, 90, |w| {
        w.content = Content::Still;
        w.key_scale = 0.25;
    });
    assert_eq!((w.path.width(), w.path.sized_by_qp()), (FULL, Some(true)));
    w.qp = false;
    w.run(150_000);
    assert_eq!(w.path.sized_by_qp(), Some(false));
    assert!(w.path.width() <= 1440, "{} wide", w.path.width());
}

/// What the rungs at thirty frames a second are for: motion that drowns at full width at
/// 3 Mb/s and twenty frames a second (a quantiser of 38 there, and more at the size it is
/// predicted from) and does not at 6 Mb/s and thirty (35.5). On a link with room it is
/// shown at full width, at the top of the ladder; the same call kept to the rungs below
/// it (a source that hands over twenty frames a second, see `source`) never is.
#[test]
fn motion_the_top_rung_carries_at_full_width_is_shown_at_full_width() {
    let mut broken = Vec::new();
    let mut runs = 0;
    for bps in [20_000_000u64, 50_000_000] {
        for &seed in seeds() {
            runs += 1;
            let tag = format!("{bps} bit/s, seed {seed:x}");
            let w = shared(bps, 120, |w| {
                w.motion_qp = 38.0;
                w.rng = seed;
            });
            if w.path.width() != FULL || w.path.rung(SCREEN) != SCREEN_LADDER[0] {
                broken.push(format!(
                    "{tag}: {} wide at {:?}, QP {:?}",
                    w.path.width(),
                    w.path.rung(SCREEN),
                    w.path.qp()
                ));
            }
            let kept = shared(bps, 120, |w| {
                w.motion_qp = 38.0;
                w.rng = seed;
                w.source_fps = Some(20.0);
            });
            if let Some(at) = first_at(&kept, FULL) {
                broken.push(format!(
                    "{tag}: kept to the rungs below, full size at {at} ms"
                ));
            }
        }
    }
    fail_if_any(broken, runs);
}

/// `cargo test --release -p client-core --lib sizing::survey -- --ignored --nocapture`
/// (`QP=off`: as a backend whose quantiser cannot be read.)
#[test]
#[ignore = "a table to read: how big the picture is, and what that costs, on every link"]
fn survey_sizing() {
    let qp = std::env::var("QP").map_or(true, |v| v != "off");
    for (name, content, motion, key) in [
        ("still menu", Content::Still, 32.0, 0.25),
        ("still page", Content::Still, 32.0, 1.0),
        ("scrolling", Content::Busy, 32.0, 1.0),
        ("game", Content::Busy, 42.0, 0.25),
        ("bursts 20 s", Content::Bursts, 42.0, 0.25),
    ] {
        eprintln!("── {name} ──");
        for bps in [
            300_000u64, 500_000, 650_000, 800_000, 1_200_000, 2_000_000, 5_000_000, 20_000_000,
        ] {
            let w = shared(bps, 300, |w| {
                w.content = content;
                w.motion_qp = motion;
                w.key_scale = key;
                w.burst_ms = 20_000;
                w.qp = qp;
            });
            let (_, p95, worst) = w.voice(15_000, 300_000);
            let opening = w.seconds_late(2_000, 15_000, 100);
            let widths: Vec<String> = w
                .widths
                .iter()
                .map(|(ms, width)| format!("{}s:{width}", ms / 1000))
                .collect();
            eprintln!(
                "{bps:>9}: end {:>4} wide, rung {}k@{}, QP {:>4}, full size at {:>6}, {:>2} \
                 changes, voice p95 {p95:>3} worst {worst:>4}, late {opening:>4.1} s opening + \
                 {:>4.1} s | {}",
                w.path.width(),
                w.path.rung(SCREEN).bitrate / 1000,
                w.path.rung(SCREEN).fps,
                w.path.qp().map_or("-".into(), |q| format!("{q:.0}")),
                first_at(&w, FULL)
                    .map_or("never".into(), |ms| format!("{:.1}s", ms as f64 / 1000.0)),
                w.widths.len().saturating_sub(1),
                w.seconds_late(15_000, 300_000, 100),
                widths.join(" ")
            );
        }
    }
}

/// Every change of the screen's width, and where the rung ends, on a spread of links —
/// printed, to be compared line for line with the same on another tree.
#[test]
#[ignore = "a trace to compare: QP=off beside the tree before quantiser sizing"]
fn trace_widths() {
    for bps in [
        300_000u64, 500_000, 800_000, 1_200_000, 2_000_000, 5_000_000, 20_000_000,
    ] {
        for (content, name) in [
            (Content::Busy, "busy"),
            (Content::Bursts, "bursts"),
            (Content::Still, "still"),
        ] {
            for whole in [false, true] {
                for camera in [false, true] {
                    let mut w = World::new(bps);
                    w.content = content;
                    w.whole_frames = whole;
                    w.delay = vec![(0, 40)];
                    w.qp = std::env::var("QP").map_or(true, |v| v != "off");
                    w.run(2_000);
                    w.share(SCREEN);
                    if camera {
                        w.share(CAMERA);
                    }
                    let mut seen = Vec::new();
                    let mut last = (0, 0);
                    while w.ms < 300_000 {
                        w.run(w.ms + 100);
                        let now = (w.path.width(), old_rung(&w.path, SCREEN));
                        if now != last {
                            seen.push(format!("{}:{}/{}", w.ms / 100, now.0, now.1));
                            last = now;
                        }
                    }
                    eprintln!(
                        "TRACE {bps} {name} whole={whole} camera={camera} verified={:.0} | {}",
                        w.path.verified(),
                        seen.join(" ")
                    );
                }
            }
        }
    }
}
