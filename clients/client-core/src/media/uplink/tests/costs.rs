//! What a share costs a call in which nothing is going wrong.
//!
//! The other sweeps ask where a share ends up. These ask what it does on the way and
//! while it stays there — the things a rung alone does not show, and which a third
//! review (2026-12-02) found had quietly got worse while the rungs got better: the
//! share's own sound switched off on any path that stalls now and then, filler sent
//! without end from a source slower than its rung, a still screen asking a full link
//! for more every forty seconds at the voice's expense, and a trial that was never
//! over.

use super::events::{stalled, stalls};
use super::*;

/// A screen share on `bps`, tuned, run to `to` ms; what happened in `[from, to)`.
struct Cost {
    /// Share of the time the share's own sound was off, and a trial was running.
    sound_off: f64,
    on_trial: f64,
    /// Filler sent, kbit/s.
    filler: f64,
    /// Holds begun, share of the time spent in one, and seconds of voice > 100 ms late.
    holds: u32,
    held: f64,
    late: f64,
    rung: usize,
}

fn cost(bps: u64, from: u64, to: u64, tune: impl FnOnce(&mut World)) -> Cost {
    let mut w = World::new(bps);
    tune(&mut w);
    w.run(2_000);
    w.share(SCREEN);
    w.run(from);
    let before = (w.sound_shed_ms, w.trial_ms, w.filler, w.holds, w.held_ms);
    w.run(to);
    let span = (to - from) as f64;
    Cost {
        sound_off: (w.sound_shed_ms - before.0) as f64 / span,
        on_trial: (w.trial_ms - before.1) as f64 / span,
        filler: (w.filler - before.2) as f64 * 8.0 / span,
        holds: w.holds - before.3,
        held: (w.held_ms - before.4) as f64 / span,
        late: w.seconds_late(from, to, 100),
        rung: old_rung(&w.path, SCREEN),
    }
}

const SEEDS: [u32; 3] = [0x2545_f491, 0x9e37_79b9, 0x1234_5678];

fn fail_if_any(broken: Vec<String>, runs: usize) {
    assert!(
        broken.is_empty(),
        "{} of {runs} runs:\n  {}",
        broken.len(),
        broken.join("\n  ")
    );
}

/// A path that stops for a moment every few seconds has room for everything the rest
/// of the time. The share's sound stays on.
#[test]
fn the_shares_sound_is_not_given_up_for_a_path_that_merely_stalls() {
    let mut broken = Vec::new();
    let mut runs = 0;
    for bps in [2_000_000u64, 5_000_000, 20_000_000] {
        for (len, every) in [(150u64, 10_000u64), (250, 5_000)] {
            for seed in SEEDS {
                runs += 1;
                let c = cost(bps, 60_000, 300_000, |w| {
                    w.rng = seed;
                    w.sound = true;
                    w.capacity = stalled(bps, &stalls(len, every, 300_000));
                });
                if c.sound_off > 0.15 {
                    broken.push(format!(
                        "{bps} bit/s, {len} ms every {} s, seed {seed:x}: sound off {:.0} % of \
                         the time",
                        every / 1000,
                        c.sound_off * 100.0
                    ));
                }
            }
        }
    }
    fail_if_any(broken, runs);
}

/// A source that hands over fewer frames than the rung would send — a capture capped
/// at ten a second, one that only produces a frame when something changes — is tried
/// like any other where it can carry the rung, and left alone where it cannot. Not
/// padded without end.
#[test]
fn a_source_slower_than_its_rung_is_not_padded_without_end() {
    let mut broken = Vec::new();
    let mut runs = 0;
    for bps in [800_000u64, 2_000_000, 5_000_000, 20_000_000] {
        for (name, source, still) in [
            ("10 fps", Some(10.0), None),
            ("10 fps, 2 when still", Some(10.0), Some(2.0)),
            ("1 fps when still", None, Some(1.0)),
        ] {
            for seed in SEEDS {
                runs += 1;
                let c = cost(bps, 90_000, 300_000, |w| {
                    w.rng = seed;
                    w.content = Content::Still;
                    w.source_fps = source;
                    w.still_fps = still;
                });
                if c.on_trial > 0.25 || c.filler > 0.10 * bps as f64 / 1000.0 {
                    broken.push(format!(
                        "{bps} bit/s, {name}, seed {seed:x}: on trial {:.0} % of the time, \
                         {:.0} kbit/s of filler",
                        c.on_trial * 100.0,
                        c.filler
                    ));
                }
            }
        }
    }
    fail_if_any(broken, runs);
}

/// ... and where it can carry the rung, it gets there: ten frames a second of a still
/// screen on a good link is at full size like any other.
#[test]
fn a_source_at_ten_frames_a_second_still_climbs() {
    for bps in [5_000_000u64, 20_000_000] {
        let c = cost(bps, 60_000, 120_000, |w| {
            w.content = Content::Still;
            w.source_fps = Some(10.0);
        });
        assert!(
            c.rung <= 1,
            "{bps} bit/s: a still screen at 10 fps is at rung {} after two minutes",
            c.rung
        );
    }
}

/// A still screen on a link that is simply full gains nothing from the next rung, and
/// every time it asks for it and is refused, the voice is late for a moment. It asks
/// less and less often.
#[test]
fn a_still_screen_on_a_full_link_asks_for_more_less_and_less_often() {
    let mut broken = Vec::new();
    let mut runs = 0;
    for bps in [
        300_000u64, 500_000, 800_000, 1_200_000, 2_000_000, 3_000_000,
    ] {
        for whole in [false, true] {
            for seed in SEEDS {
                runs += 1;
                let c = cost(bps, 180_000, 600_000, |w| {
                    w.rng = seed;
                    w.content = Content::Still;
                    w.whole_frames = whole;
                });
                if c.holds > 4 || c.late > 2.0 {
                    broken.push(format!(
                        "{bps} bit/s, whole {whole}, seed {seed:x}: {} holds and {:.1} s of \
                         late voice in seven minutes",
                        c.holds, c.late
                    ));
                }
            }
        }
    }
    fail_if_any(broken, runs);
}

/// On a link with next to nothing to spare a trial's own first burst makes the voice
/// wait its turn. That is the trial's answer, not a reason to start it again.
#[test]
fn a_trial_is_never_left_standing_for_good() {
    let mut broken = Vec::new();
    let mut runs = 0;
    for bps in (170_000u64..=210_000).step_by(4_000) {
        for delay in [5u64, 20, 40] {
            runs += 1;
            let c = cost(bps, 60_000, 300_000, |w| {
                w.content = Content::Still;
                w.delay = vec![(0, delay)];
            });
            if c.holds > 30 || c.held > 0.15 {
                broken.push(format!(
                    "{bps} bit/s, {delay} ms: {} holds, held {:.0} % of the time, voice late \
                     {:.1} s of 240",
                    c.holds,
                    c.held * 100.0,
                    c.late
                ));
            }
        }
    }
    fail_if_any(broken, runs);
}

/// `cargo test --release -p client-core --lib costs::survey -- --ignored --nocapture`
#[test]
#[ignore]
fn survey() {
    eprintln!("── sound under stalls (busy screen, 60–300 s) ──");
    for bps in [800_000u64, 2_000_000, 5_000_000, 20_000_000] {
        for (len, every) in [(150u64, 10_000u64), (250, 5_000), (150, 3_000)] {
            let c = cost(bps, 60_000, 300_000, |w| {
                w.sound = true;
                w.capacity = stalled(bps, &stalls(len, every, 300_000));
            });
            eprintln!(
                "{bps:>9} {len} ms every {:>2} s: sound off {:>3.0} %  rung {}  held {:>4.1} %",
                every / 1000,
                c.sound_off * 100.0,
                c.rung,
                c.held * 100.0
            );
        }
    }
    eprintln!("── slow sources (still screen, 90–300 s) ──");
    for bps in [800_000u64, 2_000_000, 5_000_000, 20_000_000] {
        for (name, source, still) in [
            ("10 fps", Some(10.0), None),
            ("10/2 fps", Some(10.0), Some(2.0)),
            ("1 fps", None, Some(1.0)),
        ] {
            let c = cost(bps, 90_000, 300_000, |w| {
                w.content = Content::Still;
                w.source_fps = source;
                w.still_fps = still;
            });
            eprintln!(
                "{bps:>9} {name:>8}: on trial {:>3.0} %  filler {:>5.0} kbit/s  rung {}  holds \
                 {}  late {:.1} s",
                c.on_trial * 100.0,
                c.filler,
                c.rung,
                c.holds,
                c.late
            );
        }
    }
    eprintln!("── still screen on a steady link (180–600 s) ──");
    for bps in [
        200_000u64, 300_000, 500_000, 800_000, 1_200_000, 2_000_000, 3_000_000, 20_000_000,
    ] {
        for whole in [false, true] {
            let c = cost(bps, 180_000, 600_000, |w| {
                w.content = Content::Still;
                w.whole_frames = whole;
            });
            eprintln!(
                "{bps:>9} whole {whole:>5}: holds {:>2}  late {:>4.1} s  on trial {:>3.0} %  \
                 filler {:>4.0} kbit/s  rung {}",
                c.holds,
                c.late,
                c.on_trial * 100.0,
                c.filler,
                c.rung
            );
        }
    }
    eprintln!("── small links, still (60–300 s) ──");
    for bps in (170_000u64..=210_000).step_by(4_000) {
        for delay in [5u64, 20, 40] {
            let c = cost(bps, 60_000, 300_000, |w| {
                w.content = Content::Still;
                w.delay = vec![(0, delay)];
            });
            eprintln!(
                "{bps:>9} {delay:>2} ms: holds {:>3}  held {:>4.1} %  late {:>4.1} s  on trial \
                 {:>3.0} %",
                c.holds,
                c.held * 100.0,
                c.late,
                c.on_trial * 100.0
            );
        }
    }
}

/// How long after the share begins (at 2 s) the screen is first at its top rung, ms —
/// with a moment's trouble `at` ms into the share, of the given kind.
fn top_after(bps: u64, kind: &str, at: u64, len: u64) -> Option<u64> {
    let mut w = World::new(bps);
    let window = vec![(2_000 + at, 2_000 + at + len)];
    match kind {
        "sender" => w.tx_stalls = window,
        "link" => w.capacity = stalled(bps, &window),
        _ => {}
    }
    w.run(2_000);
    w.share(SCREEN);
    while w.ms < 32_000 {
        w.run(w.ms + 50);
        if old_rung(&w.path, SCREEN) == 0 && w.ms > 2_000 + at + len {
            return Some(w.ms - 2_000);
        }
    }
    None
}

/// The opening of a share is when a machine is busiest — an encoder starting, a
/// capture starting. Undisturbed, the opening frame measures a good link in under a
/// second and the share is at full size within three. A moment's trouble in that
/// second spoils the measurement, and the share climbs a rung at a time instead: up to
/// seven seconds, on the links here. That is the bound this holds it to — slower, not
/// stuck. (A CI runner showed it first: a debug build on a machine short of cores
/// hiccups all the way through the opening.)
#[test]
fn a_hiccup_while_a_share_opens_does_not_hold_a_good_link_down() {
    let mut broken = Vec::new();
    let mut runs = 0;
    for bps in [5_000_000u64, 20_000_000, 50_000_000] {
        for kind in ["sender", "link"] {
            for at in [300u64, 600, 900, 1_200, 1_600, 2_000] {
                for len in [150u64, 300] {
                    runs += 1;
                    match top_after(bps, kind, at, len) {
                        Some(ms) if ms <= at + len + 8_000 => {}
                        got => broken.push(format!(
                            "{bps} bit/s, {kind} stops for {len} ms, {at} ms in: top rung {got:?}"
                        )),
                    }
                }
            }
        }
    }
    fail_if_any(broken, runs);
}

#[test]
#[ignore]
fn survey_opening() {
    for bps in [5_000_000u64, 20_000_000, 50_000_000] {
        eprintln!("{bps}: clean {:?}", top_after(bps, "none", 0, 0));
        for kind in ["sender", "link"] {
            for len in [150u64, 300] {
                let row: Vec<String> = [300u64, 600, 900, 1_200, 1_600, 2_000]
                    .iter()
                    .map(|at| format!("{:?}", top_after(bps, kind, *at, len).map(|ms| ms / 100)))
                    .collect();
                eprintln!("  {kind:>6} {len} ms at 0.3/0.6/0.9/1.2/1.6/2.0 s → top rung after (×100 ms): {}", row.join(" "));
            }
        }
    }
}

#[test]
#[ignore]
fn trace_opening() {
    let mut w = World::new(20_000_000);
    w.events = true;
    w.tx_stalls = vec![(2_300, 2_450)];
    w.run(2_000);
    w.share(SCREEN);
    w.run(12_000);
}
