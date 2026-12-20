//! The two rungs at thirty frames a second above the 3 Mb/s one (`ladder`): reached on a
//! link that carries them, by the climbing every rung is reached by; never by a share
//! nobody steers, a source that cannot feed them, or in a share's opening seconds; and
//! not paid for, over and over, on a link just short of one.
//!
//! The control for each is the same call from a source that hands over twenty frames a
//! second — which the rungs at thirty are never open to (`source`), so that it is the
//! ladder as it was before they existed, on the same link, with the same random streams.

use super::*;

/// The top of the ladder.
fn at_top(w: &World) -> bool {
    w.path.rung(SCREEN) == SCREEN_LADDER[0]
}

fn at_thirty(w: &World) -> bool {
    w.path.rung(SCREEN).fps > SCREEN_UNSTEERED.fps
}

/// The random streams: all three in an optimised build, one in a debug one.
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

struct Climb {
    /// When the screen was first at thirty frames a second, and first at the top, ms after
    /// the share began.
    thirty: Option<u64>,
    top: Option<u64>,
    /// Share of the last minute at the top.
    kept: f64,
    w: World,
}

/// A share on `bps` begun two seconds into the call, run to `secs`, watched every 100 ms.
fn climb(bps: u64, secs: u64, tune: impl FnOnce(&mut World)) -> Climb {
    let mut w = World::new(bps);
    tune(&mut w);
    w.run(2_000);
    w.share(SCREEN);
    let (mut thirty, mut top, mut kept, mut looked) = (None, None, 0u32, 0u32);
    let last_minute = secs.saturating_sub(60) * 1000;
    while w.ms < secs * 1000 {
        w.run(w.ms + 100);
        if at_thirty(&w) {
            thirty.get_or_insert(w.ms - 2_000);
        }
        if at_top(&w) {
            top.get_or_insert(w.ms - 2_000);
        }
        if w.ms >= last_minute {
            looked += 1;
            kept += u32::from(at_top(&w));
        }
    }
    Climb {
        thirty,
        top,
        kept: kept as f64 / looked.max(1) as f64,
        w,
    }
}

/// How long after the share begins a link with room for them is at the top of the
/// ladder: the opening ([`source::OPENING`], ten seconds, in which nothing above the
/// unsteered rung is tried) and then two trials' worth.
const TOP_WITHIN: u64 = 16_000;

/// **A link with room for them gets them**, within [`TOP_WITHIN`] of the share
/// beginning and not before the opening is over, and keeps them — with the voice no later
/// than the same call kept to the rungs below.
#[test]
fn a_fast_link_reaches_the_rungs_at_thirty_frames_a_second() {
    let mut broken = Vec::new();
    let mut runs = 0;
    for bps in [10_000_000u64, 20_000_000, 50_000_000] {
        for (content, name) in [
            (Content::Busy, "busy"),
            (Content::Still, "still"),
            (Content::Bursts, "bursts"),
        ] {
            for whole in [false, true] {
                for &seed in seeds() {
                    runs += 1;
                    let tune = |w: &mut World| {
                        w.content = content;
                        w.whole_frames = whole;
                        w.rng = seed;
                    };
                    let c = climb(bps, 180, tune);
                    let tag = format!("{bps} bit/s, {name}, whole {whole}, seed {seed:x}");
                    if c.thirty
                        .is_some_and(|ms| ms < source::OPENING.as_millis() as u64)
                    {
                        broken.push(format!("{tag}: at thirty a second {:?} ms in", c.thirty));
                    }
                    if c.top.is_none_or(|ms| ms > TOP_WITHIN) {
                        broken.push(format!("{tag}: at the top {:?} ms in", c.top));
                    }
                    if c.kept < 0.9 {
                        broken.push(format!(
                            "{tag}: at the top {:.0} % of the last minute",
                            c.kept * 100.0
                        ));
                    }
                    // The voice: as the named fast-link gate holds it in the opening, and no
                    // later than the same call from a twenty-frame source over the rest.
                    let (_, p95, worst) = c.w.voice(2_000, 14_000);
                    if p95 > 15 || worst > 60 {
                        broken.push(format!(
                            "{tag}: voice late p95 {p95}, worst {worst} ms in the opening"
                        ));
                    }
                    let control = climb(bps, 180, |w| {
                        tune(w);
                        w.source_fps = Some(20.0);
                    });
                    let (_, p95, worst) = c.w.voice(14_000, 180_000);
                    let (_, was_p95, was_worst) = control.w.voice(14_000, 180_000);
                    let late = c.w.seconds_late(14_000, 180_000, 100);
                    let was_late = control.w.seconds_late(14_000, 180_000, 100);
                    if p95 > was_p95.max(15) || worst > was_worst.max(60) + 40 || late > was_late {
                        broken.push(format!(
                            "{tag}: voice late p95 {p95}, worst {worst} ms, {late:.2} s over \
                             100 ms; kept to the rungs below: {was_p95}, {was_worst}, \
                             {was_late:.2} s"
                        ));
                    }
                }
            }
        }
    }
    fail_if_any(broken, runs);
}

/// **A link just short of one does not keep paying for it.** Asked for and refused, a step
/// past the most a share ever had is left alone for longer each time, up to five minutes
/// (`climb::try_more`, `judge::refuse`). What that costs over seven settled minutes is
/// held to the bounds the existing gates hold the same kind of asking to: for a still
/// screen, `costs`' bound on a still screen asking a full link for more (four holds, two
/// seconds of voice over 100 ms late); for a moving one, no more than the step to the
/// 3 Mb/s rung costs on a link just short of *that* (3.2 and 3.4 Mbit/s, the same random
/// stream) — the back-off every link under the old top has always had. And never on
/// trial for more than a quarter of the time (`costs`' bound on a slow source).
#[test]
fn a_link_just_short_of_a_rung_at_thirty_does_not_keep_paying_for_it() {
    let mut broken = Vec::new();
    let mut runs = 0;
    let settled = |bps: u64, content: Content, whole: bool, seed: u32| {
        let mut w = World::new(bps);
        w.content = content;
        w.whole_frames = whole;
        w.rng = seed;
        w.run(2_000);
        w.share(SCREEN);
        w.run(180_000);
        let before = (w.holds, w.trial_ms);
        w.run(600_000);
        (
            w.holds - before.0,
            w.seconds_late(180_000, 600_000, 100),
            (w.trial_ms - before.1) as f64 / 420_000.0,
        )
    };
    for (content, name) in [(Content::Busy, "busy"), (Content::Still, "still")] {
        for whole in [false, true] {
            for &seed in seeds() {
                let allowed = match content {
                    Content::Still => (4, 2.0),
                    _ => {
                        let mut allowed = (0u32, 0.0f64);
                        for bps in [3_200_000u64, 3_400_000] {
                            let (holds, late, _) = settled(bps, content, whole, seed);
                            allowed = (allowed.0.max(holds), allowed.1.max(late));
                        }
                        allowed
                    }
                };
                for bps in [3_600_000u64, 4_000_000, 5_000_000, 6_000_000, 7_000_000] {
                    runs += 1;
                    let tag = format!("{bps} bit/s, {name}, whole {whole}, seed {seed:x}");
                    let (holds, late, trial) = settled(bps, content, whole, seed);
                    if holds > allowed.0 || late > allowed.1 || trial > 0.25 {
                        broken.push(format!(
                            "{tag}: {holds} holds, {late:.2} s of late voice, on trial {:.0} % \
                             of seven minutes; allowed {} and {:.2} s",
                            trial * 100.0,
                            allowed.0,
                            allowed.1
                        ));
                    }
                }
            }
        }
    }
    fail_if_any(broken, runs);
}

/// What a capacity sample read on a link just short of the top rung, with the voice on
/// time: the engine's, on a true 6 Mbit/s link (`judge::raise`).
const READ_HIGH: f64 = 7_600_000.0;

/// **A rung at thirty the link refused is reached by a trial of it, and in no other way**,
/// for as long as that refusal stands — whatever the link is shown to carry. Capacity
/// samples show what the traffic happened to ask of the link, and the engine's read a link
/// just short of the top rung as carrying it; each time the ceiling the refusal left had
/// lapsed, the next one put the share on the rung it had just been refused, and the voice
/// was late a couple of seconds later (`judge::raise`). In the model that never happened
/// by itself (ten minutes on every link from 4.3 to 7 Mbit/s), so samples that read what
/// the engine's did are put in, once a second, while a refusal of a step at thirty stands.
/// And it is no dead end: once the link has room, a trial of that step is begun
/// when the refusal's wait is up, passes, and the share is at the top within the longest
/// such wait of the link growing — and stays there.
#[test]
fn a_refused_rung_at_thirty_is_reached_by_a_trial_and_in_no_other_way() {
    let mut broken = Vec::new();
    let mut runs = 0;
    let mut met = 0;
    let grows = 302_000;
    for bps in [4_600_000u64, 6_000_000] {
        for (content, name) in [(Content::Busy, "busy"), (Content::Still, "still")] {
            for whole in [false, true] {
                for &seed in seeds() {
                    runs += 1;
                    let tag = format!("{bps} bit/s, {name}, whole {whole}, seed {seed:x}");
                    let mut w = World::new(bps);
                    w.content = content;
                    w.whole_frames = whole;
                    w.rng = seed;
                    w.capacity = vec![(0, bps), (grows, 20_000_000)];
                    w.run(2_000);
                    w.share(SCREEN);
                    let blind = w.path.tracks[SCREEN].blind;
                    let mut refused = w.path.refused;
                    // The rate of the step at thirty whose refusal stands.
                    let mut standing: Option<f64> = None;
                    let mut stood = false;
                    while w.ms < grows {
                        w.run(w.ms + 10);
                        if w.path.refused != refused {
                            refused = w.path.refused;
                            standing = refused.filter(|_| w.path.offer_extra).map(|(rate, _)| rate);
                        }
                        let Some(rate) = standing else {
                            continue;
                        };
                        stood = true;
                        if w.ms.is_multiple_of(1_000) {
                            let now = w.now();
                            w.path.raise(READ_HIGH, now);
                        }
                        let rung = w.path.rung_index(SCREEN);
                        let needs = SCREEN_LADDER[rung].bitrate as f64 / USE * 1.02;
                        // (Outside a hold: during one nothing is sent, and a refusal is
                        // followed within it by what the hold makes of the rate.)
                        let held = w.path.holding();
                        if w.path.offer.is_none() && !held && rung < blind && needs > rate * 0.9 {
                            broken.push(format!(
                                "{tag}: at {:?} {} ms in, with no trial of it passed since it \
                                 was refused",
                                w.path.rung(SCREEN),
                                w.ms
                            ));
                            break;
                        }
                    }
                    met += usize::from(stood);
                    w.run(grows);
                    let mut top = None;
                    while w.ms < grows + 420_000 {
                        w.run(w.ms + 100);
                        if top.is_none() && at_top(&w) && w.path.offer.is_none() {
                            top = Some(w.ms - grows);
                        }
                    }
                    let within = IDLE_TTL_MAX.as_millis() as u64 + TOP_WITHIN;
                    if top.is_none_or(|ms| ms > within) || !at_top(&w) {
                        broken.push(format!(
                            "{tag}: at the top {top:?} ms after the link grew (within {within}), \
                             at {:?} at the end",
                            w.path.rung(SCREEN)
                        ));
                    }
                }
            }
        }
    }
    assert!(
        met * 2 > runs,
        "a refusal of a step at thirty stood in {met} of {runs} runs"
    );
    fail_if_any(broken, runs);
}

/// **A share nobody steers is sent at 3 Mb/s and twenty frames a second**, as it was
/// before there were rungs above that — never at the ladder's top, whatever the link.
#[test]
fn a_share_nobody_steers_is_sent_as_it_always_was() {
    let unsteered = |w: &World, tag: &str| {
        let path = &w.path;
        assert!(!path.steered(), "{tag}: steered");
        assert_eq!(path.rung(SCREEN), SCREEN_UNSTEERED, "{tag}: rung");
        assert_eq!(path.band(SCREEN), SCREEN_UNSTEERED, "{tag}: band");
        assert_eq!(path.cadence(SCREEN), SCREEN_UNSTEERED.fps, "{tag}: cadence");
        assert_eq!(path.width(), SCREEN_UNSTEERED.width, "{tag}: width");
        assert_eq!(path.pace(w.now()), 0, "{tag}: paced");
        assert_eq!(
            (SCREEN_UNSTEERED.bitrate, SCREEN_UNSTEERED.fps),
            (3_000_000, 20.0)
        );
    };
    // A peer that does not report.
    unsteered(
        &shared(50_000_000, 60, |w| w.reports = false),
        "never reports",
    );
    // A peer that said it would and never did.
    let mut w = World::new(50_000_000);
    w.run(2_000);
    w.share(SCREEN);
    w.reports = false;
    w.run(30_000);
    unsteered(&w, "said it would report");
    // "Adaptive video" switched off at the top of the ladder.
    let mut w = shared(50_000_000, 60, |_| {});
    assert!(at_top(&w), "not at the top: {:?}", w.path.rung(SCREEN));
    w.path.unsteer();
    unsteered(&w, "switched off");
    // ... and a camera nobody steers is at its best, as ever.
    assert_eq!(w.path.rung(CAMERA), CAMERA_LADDER[0]);
}

/// **A source slower than thirty frames a second is never offered them** — Android's
/// projection at ten, a capture that cannot do more than twenty, a capture of changes on
/// a still screen — and stays where it was before they existed: at the 3 Mb/s rung on a
/// link with room, padded no more than it was.
#[test]
fn a_source_slower_than_the_rungs_at_thirty_is_never_offered_them() {
    let mut broken = Vec::new();
    let mut runs = 0;
    for bps in [10_000_000u64, 50_000_000] {
        for (name, content, source, still) in [
            ("10 fps (Android)", Content::Busy, Some(10.0), None),
            ("10 fps, still", Content::Still, Some(10.0), None),
            ("20 fps", Content::Busy, Some(20.0), None),
            ("changes, still", Content::Still, None, Some(1.0)),
        ] {
            for &seed in seeds() {
                runs += 1;
                let c = climb(bps, 240, |w| {
                    w.content = content;
                    w.source_fps = source;
                    w.still_fps = still;
                    w.rng = seed;
                });
                let tag = format!("{bps} bit/s, {name}, seed {seed:x}");
                if let Some(ms) = c.thirty {
                    broken.push(format!("{tag}: at thirty a second {ms} ms in"));
                }
                if old_rung(&c.w.path, SCREEN) != 0 {
                    broken.push(format!(
                        "{tag}: at {:?}, not the 3 Mb/s rung",
                        c.w.path.rung(SCREEN)
                    ));
                }
            }
        }
    }
    fail_if_any(broken, runs);
}

/// `cargo test --release -p client-core --lib faster::survey -- --ignored --nocapture`:
/// on every link from 3 to 60 Mbit/s, when a share is first at thirty frames a second and
/// at the top, how much of the last minute it is there, and the voice — beside the same
/// call kept to the rungs below.
#[test]
#[ignore = "a table to read: the rungs at thirty frames a second on every link"]
fn survey() {
    for (content, name) in [
        (Content::Busy, "busy"),
        (Content::Still, "still"),
        (Content::Bursts, "bursts"),
    ] {
        eprintln!("── {name} ──");
        let mut bps = 3_000_000f64;
        while bps <= 60_000_000.0 {
            for whole in [false, true] {
                let run = |source: f64| {
                    climb(bps as u64, 300, |w| {
                        w.content = content;
                        w.whole_frames = whole;
                        w.source_fps = Some(source);
                    })
                };
                let (c, control) = (run(30.0), run(20.0));
                let (holds, late) = (c.w.holds, c.w.seconds_late(14_000, 300_000, 100));
                eprintln!(
                    "{:>9.0} whole {whole:>5}: thirty at {:>6} top at {:>6} kept {:>3.0} % end \
                     {:>4}k@{} | voice 2-14 s {:?} 14-300 s {:?} late {late:>5.2} s holds \
                     {holds:>3} | kept below: end {:>4}k voice {:?} late {:>5.2} s holds {:>3}",
                    bps,
                    c.thirty
                        .map_or("-".into(), |ms| format!("{:.1}s", ms as f64 / 1000.0)),
                    c.top
                        .map_or("-".into(), |ms| format!("{:.1}s", ms as f64 / 1000.0)),
                    c.kept * 100.0,
                    c.w.path.rung(SCREEN).bitrate / 1000,
                    c.w.path.rung(SCREEN).fps,
                    c.w.voice(2_000, 14_000),
                    c.w.voice(14_000, 300_000),
                    control.w.path.rung(SCREEN).bitrate / 1000,
                    control.w.voice(14_000, 300_000),
                    control.w.seconds_late(14_000, 300_000, 100),
                    control.w.holds,
                );
            }
            bps *= 1.25;
        }
    }
}

/// `cargo test --release -p client-core --lib faster::survey_collapse -- --ignored --nocapture`:
/// what a link collapsing under a share costs the voice from the top of the ladder, beside
/// the same call kept to the rungs below (a twenty-frame source). What was sent into the
/// link before the first report said so has to drain at the new rate, and the more the
/// share was sending, the more there is.
#[test]
#[ignore = "a table to read: a collapse from the rungs at thirty, beside one from 3 Mb/s"]
fn survey_collapse() {
    for bps in [10_000_000u64, 20_000_000, 50_000_000] {
        for to in [250_000u64, 500_000, 1_000_000, 2_000_000] {
            let mut line = format!("{:>3} M → {:>4} k:", bps / 1_000_000, to / 1000);
            for source in [30.0, 20.0] {
                let mut worst = Vec::new();
                let mut late = 0.0f64;
                for at in [20_000u64, 23_300, 26_700, 30_000] {
                    for whole in [false, true] {
                        let w = shared(bps, (at + 12_000) / 1000, |w| {
                            w.whole_frames = whole;
                            w.source_fps = Some(source);
                            w.capacity = vec![(0, bps), (at, to)];
                        });
                        worst.push(w.voice(at, at + 4_000).2);
                        late = late.max(w.seconds_late(at, at + 10_000, 100));
                    }
                }
                worst.sort_unstable();
                line += &format!(
                    " | from {:>2} fps: worst {:?} ms, up to {late:.1} s over 100 ms",
                    source as u32, worst
                );
            }
            eprintln!("{line}");
        }
    }
}

/// **A collapse under the rungs at thirty costs what they send, and no more.** What has
/// to drain when a link collapses is what was sent into it before the first report said
/// so — the rung's rate times the 180–300 ms that takes (`trace_collapse`) — and a share
/// at 6 Mb/s has sent twice what one at 3 has: the voice is late for longer, once
/// (`survey_collapse`). Held two ways, so that a regression that worsens both sides
/// together still fails: no more than twice the worst of the same collapse from the
/// 3 Mb/s rung (twice the rate in flight, at any of the same moments), and under a ceiling
/// for each depth, the survey's worst with a tenth to spare. And, where the collapsed
/// link carries video at all, to everything else the collapse gate holds a share to: on
/// time once the link has been followed down, moving, and back at 3 Mb/s or better within
/// forty seconds of the link being back — and at the top within the [`events`] gates'
/// way back (`BACK_WITHIN`, ninety).
#[test]
fn a_collapse_under_the_rungs_at_thirty_costs_what_they_send() {
    let mut broken = Vec::new();
    let mut runs = 0;
    // (link, collapsed to, the most the voice may be late in the four seconds after, ms)
    for (bps, to, ceiling) in [
        (20_000_000u64, 1_000_000u64, 1_400i64),
        (20_000_000, 500_000, 2_600),
        (20_000_000, 250_000, 4_000),
        (50_000_000, 500_000, 3_000),
    ] {
        let (mut worst, mut was) = (0i64, 0i64);
        for at in [20_000u64, 23_300, 26_700, 30_000] {
            for whole in [false, true] {
                runs += 1;
                let call = |source: f64| {
                    shared(bps, (at + 70_000) / 1000, |w| {
                        w.whole_frames = whole;
                        w.source_fps = Some(source);
                        w.capacity = vec![(0, bps), (at, to), (at + 30_000, bps)];
                    })
                };
                let (mut w, kept) = (call(30.0), call(20.0));
                let tag = format!("{bps} → {to} bit/s {at} ms in, whole {whole}");
                assert!(
                    at_top(&shared(bps, at / 1000, |w| w.whole_frames = whole)),
                    "{tag}: not at the top when it collapsed"
                );
                let late = w.voice(at, at + 4_000).2;
                worst = worst.max(late);
                was = was.max(kept.voice(at, at + 4_000).2);
                if late > ceiling {
                    broken.push(format!("{tag}: voice {late} ms late, over {ceiling}"));
                }
                if to >= 500_000 {
                    let (_, p95, _) = w.voice(at + 4_000, at + 30_000);
                    let (fps, p90) = w.video(at + 6_000, at + 30_000);
                    if p95 > 150 || fps < 3.0 || p90 > 1200 {
                        broken.push(format!(
                            "{tag}: collapsed, voice p95 {p95} ms, {fps:.1} fps, p90 age {p90} ms"
                        ));
                    }
                }
                if old_rung(&w.path, SCREEN) != 0 {
                    broken.push(format!(
                        "{tag}: at {:?} forty seconds after",
                        w.path.rung(SCREEN)
                    ));
                }
                w.run(at + 30_000 + events::BACK_WITHIN * 1000);
                if !at_top(&w) {
                    broken.push(format!(
                        "{tag}: at {:?} {} seconds after",
                        w.path.rung(SCREEN),
                        events::BACK_WITHIN
                    ));
                }
            }
        }
        if worst > 2 * was {
            broken.push(format!(
                "{bps} → {to} bit/s: voice up to {worst} ms late, {was} from 3 Mb/s"
            ));
        }
    }
    fail_if_any(broken, runs);
}

/// What is in flight when a link collapses under a share: `COLLAPSE_BPS` (50 Mbit/s unless
/// set) to 500 kbit/s at each phase of `survey_collapse`, from the top of the ladder and
/// from 3 Mb/s — the pace, what the encoder had sent in the 200 ms before, and the most
/// that then sat in the bottleneck's queue.
#[test]
#[ignore = "a trace to read: what a collapse catches in flight"]
fn trace_collapse() {
    let bps = std::env::var("COLLAPSE_BPS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(50_000_000u64);
    for source in [30.0, 20.0] {
        for at in [20_000u64, 23_300, 26_700, 30_000] {
            for whole in [false, true] {
                let mut w = World::new(bps);
                w.whole_frames = whole;
                w.source_fps = Some(source);
                w.capacity = vec![(0, bps), (at, 500_000)];
                w.run(2_000);
                w.share(SCREEN);
                w.run(at);
                let (pace, verified, rung) =
                    (w.path.pace(w.now()), w.path.verified(), w.path.rung(SCREEN));
                let before: usize = w
                    .frames
                    .iter()
                    .filter(|f| (at - 200..at).contains(&f.captured))
                    .map(|f| f.bytes)
                    .sum();
                let (mut queued, mut held_at) = (0usize, None);
                while w.ms < at + 1_000 {
                    w.run(w.ms + 1);
                    queued = queued.max(w.wire.iter().map(|(_, b)| *b).sum::<usize>());
                    if held_at.is_none() && w.path.holding() {
                        held_at = Some(w.ms - at);
                    }
                }
                let after: usize = w
                    .frames
                    .iter()
                    .filter(|f| (at..at + held_at.unwrap_or(0)).contains(&f.captured))
                    .map(|f| f.bytes)
                    .sum();
                w.run(at + 4_000);
                eprintln!(
                    "{bps} from {source} fps, {at} ms, whole {whole}: {}k@{} verified {:.0}k pace \
                     {}k | sent 200 ms before {} kB, held {:?} ms after, sent meanwhile {} kB, \
                     queue at most {} kB | voice worst {} ms",
                    rung.bitrate / 1000,
                    rung.fps,
                    verified / 1000.0,
                    pace / 1000,
                    before / 1000,
                    held_at,
                    after / 1000,
                    queued / 1000,
                    w.voice(at, at + 4_000).2
                );
            }
        }
    }
}

/// What a share in `[from, to)` crossed: how often the screen went from the rungs at
/// thirty to the unsteered rung or under and back, and how many times its encoder's band
/// changed and stayed changed for a second (`Path::band`, held as the engine holds it,
/// `BAND_SETTLE`) — each a restart and a keyframe on an encoder that restarts to change
/// its rate. Watched every 10 ms.
fn crossings(w: &mut World, from: u64, to: u64) -> (u32, u32) {
    w.run(from);
    let (mut crossed, mut restarts) = (0, 0);
    let mut above = at_thirty(w);
    let mut band = w.path.band(SCREEN);
    let mut wanted: Option<(Rung, u64)> = None;
    while w.ms < to {
        w.run(w.ms + 10);
        if at_thirty(w) != above {
            above = !above;
            crossed += 1;
        }
        let now = w.path.band(SCREEN);
        if now == band {
            wanted = None;
        } else {
            let (want, since) = *wanted.get_or_insert((now, w.ms));
            if want != now {
                wanted = Some((now, w.ms));
            } else if w.ms - since >= 1_000 {
                band = now;
                restarts += 1;
                wanted = None;
            }
        }
    }
    (crossed, restarts)
}

/// **A pause is not a slow source.** A capture of changes (a Windows monitor) hands over
/// nothing while the picture is still; judged by frames in a window, every pause closed
/// the rungs at thirty and every movement opened them again. Moving and still by turns
/// (3 s / 3 s, 8 / 4, 20 / 5), on links with room, the same picture from a capture of
/// changes (one frame a second while still) crosses the 3 Mb/s rung, and changes its
/// encoder's band, no more often than from a capture on a timer — what the link itself
/// causes, and nothing for the pauses.
#[test]
fn a_capture_of_changes_that_pauses_keeps_the_rungs_it_had() {
    let mut broken = Vec::new();
    let mut runs = 0;
    for bps in [10_000_000u64, 20_000_000, 50_000_000] {
        for (moving, still) in [(3_000u64, 3_000u64), (8_000, 4_000), (20_000, 5_000)] {
            runs += 1;
            let call = |still_fps: Option<f64>| {
                let mut w = World::new(bps);
                w.content = Content::Bursts;
                w.burst_ms = moving;
                w.still_ms = Some(still);
                w.still_fps = still_fps;
                w.run(2_000);
                w.share(SCREEN);
                crossings(&mut w, 30_000, 300_000)
            };
            let (changes, timer) = (call(Some(1.0)), call(None));
            if changes.0 > timer.0 || changes.1 > timer.1 {
                broken.push(format!(
                    "{bps} bit/s, {} s moving / {} s still: {} crossings and {} band changes \
                     from a capture of changes, {} and {} from a timer",
                    moving / 1000,
                    still / 1000,
                    changes.0,
                    changes.1,
                    timer.0,
                    timer.1
                ));
            }
        }
    }
    fail_if_any(broken, runs);
}

/// `cargo test --release -p client-core --lib faster::survey_pauses -- --ignored --nocapture`
#[test]
#[ignore = "a table to read: crossings of the 3 Mb/s rung by a capture of changes"]
fn survey_pauses() {
    for bps in [10_000_000u64, 20_000_000, 50_000_000] {
        for (moving, still) in [(3_000u64, 3_000u64), (8_000, 4_000), (20_000, 5_000)] {
            let call = |still_fps: Option<f64>| {
                let mut w = World::new(bps);
                w.content = Content::Bursts;
                w.burst_ms = moving;
                w.still_ms = Some(still);
                w.still_fps = still_fps;
                w.run(2_000);
                w.share(SCREEN);
                crossings(&mut w, 0, 300_000)
            };
            let (changes, timer) = (call(Some(1.0)), call(None));
            eprintln!(
                "{:>2} M, {:>2} s / {:>2} s: crossings, band changes: capture of changes {:?}, \
                 timer {:?}",
                bps / 1_000_000,
                moving / 1000,
                still / 1000,
                changes,
                timer
            );
        }
    }
}

/// **A machine whose encoder cannot take thirty frames a second is not asked to grab
/// them.** The capture is asked for thirty at the 3 Mb/s rung and above only while the
/// encoder keeps up (`Path::cadence`); otherwise for the rung's twenty, which costs a CPU
/// that is already short nothing it throws away. And nothing deadlocks: frames handed over
/// at twenty say nothing about the source either way (`source`), so a source already
/// shown to keep up is at the top again the moment the encoder is, and one never yet
/// shown is asked for thirty and shows it.
#[test]
fn an_encoder_that_cannot_keep_up_is_not_asked_for_thirty() {
    // At the top, then the encoder falls behind: twenty asked, the rungs at thirty gone.
    let mut w = shared(50_000_000, 30, |_| {});
    assert!(at_top(&w), "{:?}", w.path.rung(SCREEN));
    w.path.encoder_keeps_up(SCREEN, false);
    w.run(60_000);
    assert_eq!(w.path.rung(SCREEN), SCREEN_UNSTEERED);
    assert_eq!(w.path.cadence(SCREEN), SCREEN_UNSTEERED.fps);
    // It keeps up again: thirty asked, and at the top within a couple of seconds.
    w.path.encoder_keeps_up(SCREEN, true);
    w.run(62_000);
    assert_eq!(w.path.cadence(SCREEN), SCREEN_LADDER[0].fps);
    assert!(at_top(&w), "{:?}", w.path.rung(SCREEN));
    // Behind from the start: never asked for thirty, never shown fast ...
    let mut w = World::new(50_000_000);
    w.run(2_000);
    w.share(SCREEN);
    w.path.encoder_keeps_up(SCREEN, false);
    w.run(40_000);
    assert_eq!(w.path.cadence(SCREEN), SCREEN_UNSTEERED.fps);
    assert!(!at_thirty(&w));
    // ... and once it keeps up, asked for thirty, shown fast, and at the top.
    w.path.encoder_keeps_up(SCREEN, true);
    w.run(44_000);
    assert!(at_top(&w), "{:?}", w.path.rung(SCREEN));
}
