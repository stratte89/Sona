//! What [`Path`] promises, checked against a model of everything around it (see
//! `world`): named cases here, the same promises on every link in `sweeps`, after
//! every kind of passing trouble in `events`, and what a share costs a call in which
//! nothing is wrong in `costs`.

use super::*;

mod world;
use world::*;

/// Where a track is on the ladder every gate in here was written against — the screen's
/// nine rungs, 0 the 3 Mb/s, 20 fps one — whatever has been added above it: anything at
/// or above [`SCREEN_UNSTEERED`] is 0. The bounds were set on that ladder, and are held
/// to it unmoved; the rungs at thirty frames a second have gates of their own (`faster`).
pub(super) fn old_rung(path: &Path, slot: usize) -> usize {
    path.rung_index(slot)
        .saturating_sub(path.tracks[slot].blind)
}

#[test]
fn a_fast_link_reaches_full_quality_in_moments_and_costs_the_voice_nothing() {
    let w = shared(20_000_000, 20, |_| {});
    let now = w.now();
    assert!(
        w.first_shown().is_some_and(|at| at < 2_000 + 900),
        "{:?}",
        w.first_shown()
    );
    assert_eq!(
        old_rung(&w.path, SCREEN),
        0,
        "verified {}",
        w.path.verified()
    );
    assert_eq!(w.path.width(), 1920);
    // Full size within three seconds of starting.
    let mut early = shared(20_000_000, 5, |_| {});
    assert_eq!(
        early.path.width(),
        1920,
        "verified {}",
        early.path.verified()
    );
    early.run(5_001);
    let (fps, p90) = w.video(6_000, 20_000);
    assert!(fps > 18.0 && p90 < 150, "fps {fps:.1}, p90 age {p90} ms");
    let (_, p95, worst) = w.voice(2_000, 20_000);
    assert!(
        p95 <= 15 && worst <= 60,
        "voice late p95 {p95}, worst {worst}"
    );
    assert!(
        w.path.limit(now).is_none(),
        "a healthy link was judged to have a ceiling"
    );
}

#[test]
fn a_slow_uplink_keeps_the_voice_on_time_and_the_picture_live() {
    // Everything the link has, voice included: 112 kbit/s of each is spoken for.
    for (bps, floor_fps, age) in [
        (2_000_000, 12.0, 400),
        (800_000, 5.0, 700),
        (500_000, 4.0, 900),
        (300_000, 2.0, 1500),
    ] {
        let w = shared(bps, 60, |_| {});
        let (_, p95, _) = w.voice(8_000, 60_000);
        let (_, _, opening) = w.voice(2_000, 8_000);
        let (fps, p90) = w.video(10_000, 60_000);
        assert!(p95 <= 120, "{bps}: voice late p95 {p95} ms in steady state");
        assert!(
            opening <= 600,
            "{bps}: voice {opening} ms late while the share opened"
        );
        assert!(fps >= floor_fps, "{bps}: only {fps:.1} frames a second");
        assert!(p90 <= age, "{bps}: p90 frame age {p90} ms");
        // The link is being used, not hidden from: most of what video may have.
        let video = bps as f64 - 112_000.0;
        assert!(
            w.path.verified() > video * 0.55 && w.path.verified() < video * 1.25,
            "{bps}: verified {:.0} of {video:.0} available",
            w.path.verified()
        );
    }
}

#[test]
fn a_link_that_barely_carries_the_voice_still_carries_the_voice() {
    // 180 kbit/s: 68 for video. Nothing fits; the gate is all there is.
    let w = shared(180_000, 60, |_| {});
    let (_, p95, _) = w.voice(12_000, 60_000);
    assert!(p95 <= 200, "voice late p95 {p95} ms");
    assert!(
        w.path.steered(),
        "gave up steering on the link that needs it most"
    );
    assert!(
        w.path.shed_audio(),
        "the share's sound should have been given up"
    );
    let (fps, _) = w.video(12_000, 60_000);
    assert!(fps > 0.2, "the picture stopped altogether: {fps:.2} fps");
}

#[test]
fn frames_acknowledged_whole_are_steered_as_well_as_cells() {
    for bps in [800_000, 300_000] {
        let w = shared(bps, 60, |w| w.whole_frames = true);
        let (_, p95, _) = w.voice(10_000, 60_000);
        let (fps, p90) = w.video(10_000, 60_000);
        assert!(p95 <= 150, "{bps}: voice late p95 {p95} ms");
        assert!(
            fps >= 2.0 && p90 <= 1800,
            "{bps}: {fps:.1} fps, p90 age {p90} ms"
        );
        assert!(w.path.steered());
    }
}

#[test]
fn a_link_that_collapses_is_followed_down_and_back_up() {
    // From the 3 Mb/s rung, as this was written: a source of twenty frames a second, which
    // the rungs at thirty are never open to. What is in flight when a link collapses is
    // what was being sent, and a share at the top of the ladder sends twice that: the
    // same collapse from there is `faster::a_collapse_under_the_rungs_at_thirty_costs_
    // what_they_send`, held to a bound of its own.
    let w = shared(20_000_000, 90, |w| {
        w.capacity = vec![(0, 20_000_000), (20_000, 500_000), (50_000, 20_000_000)];
        w.source_fps = Some(20.0);
    });
    // The collapse itself: what was already on the wire has to drain.
    let (_, _, worst) = w.voice(20_000, 24_000);
    assert!(worst <= 1500, "voice {worst} ms late as the link collapsed");
    let (_, p95, _) = w.voice(24_000, 50_000);
    assert!(p95 <= 150, "voice late p95 {p95} ms on the collapsed link");
    let (fps, p90) = w.video(26_000, 50_000);
    assert!(
        fps >= 3.0 && p90 <= 1200,
        "collapsed: {fps:.1} fps, p90 age {p90} ms"
    );
    // And back: full quality again within forty seconds of the link returning. (Not at
    // once: the last attempt at more failed moments before it returned, and a link is
    // not asked again the second after it has said no.)
    let mut back = shared(20_000_000, 90, |w| {
        w.capacity = vec![(0, 20_000_000), (20_000, 500_000), (50_000, 20_000_000)];
    });
    assert_eq!(
        old_rung(&back.path, SCREEN),
        0,
        "verified {}",
        back.path.verified()
    );
    assert_eq!(back.path.width(), 1920);
    back.run(90_001);
}

#[test]
fn an_outage_piles_nothing_up_and_is_recovered_from() {
    for gap in [5_000, 20_000] {
        let w = shared(2_000_000, 80, |w| {
            w.capacity = vec![(0, 2_000_000), (20_000, 0), (20_000 + gap, 2_000_000)];
        });
        let back_at = 20_000 + gap;
        // Nothing was fed into the dead link: once it is back the voice is on time
        // within a couple of seconds, not after working off a backlog of video.
        let (_, p95, _) = w.voice(back_at + 3_000, 80_000);
        assert!(
            p95 <= 120,
            "{gap}: voice late p95 {p95} ms after the outage"
        );
        let (fps, p90) = w.video(back_at + 5_000, 80_000);
        assert!(
            fps >= 8.0 && p90 <= 500,
            "{gap}: {fps:.1} fps, p90 age {p90} ms afterwards"
        );
        assert!(w.path.steered(), "{gap}: an outage ended steering");
    }
}

#[test]
fn reports_stopping_holds_the_video_and_never_ends_steering() {
    let w = shared(5_000_000, 60, |w| w.report_gap = Some((15_000, 35_000)));
    assert!(w.path.steered());
    // Held to a trickle while nothing was known...
    let sent: usize = w
        .frames
        .iter()
        .filter(|f| (17_000..35_000).contains(&f.captured))
        .count();
    assert!(sent <= 12, "{sent} frames sent blind");
    // ... and back to full quality once it was.
    assert_eq!(
        old_rung(&w.path, SCREEN),
        0,
        "verified {}",
        w.path.verified()
    );
    let (fps, _) = w.video(45_000, 60_000);
    assert!(fps > 15.0, "{fps:.1} fps after reports returned");
}

#[test]
fn a_long_path_is_not_mistaken_for_a_slow_one() {
    let w = shared(20_000_000, 30, |w| w.delay = vec![(0, 300)]);
    assert_eq!(
        old_rung(&w.path, SCREEN),
        0,
        "verified {}",
        w.path.verified()
    );
    let (fps, p90) = w.video(12_000, 30_000);
    assert!(fps > 15.0 && p90 < 500, "{fps:.1} fps, p90 age {p90} ms");
    // A slow link at the end of a long path is still steered by the same evidence.
    let slow = shared(800_000, 60, |w| w.delay = vec![(0, 300)]);
    let (_, p95, _) = slow.voice(10_000, 60_000);
    assert!(p95 <= 150, "voice late p95 {p95} ms");
    let (fps, _) = slow.video(10_000, 60_000);
    assert!(fps >= 4.0, "{fps:.1} fps");
}

#[test]
fn a_path_that_gets_longer_mid_call_is_learned_not_fought() {
    let w = shared(5_000_000, 60, |w| w.delay = vec![(0, 30), (20_000, 230)]);
    // The voice is 200 ms "late" from then on, and nothing this side does can change
    // that. It must not cost more than a moment of video.
    let (fps, _) = w.video(26_000, 60_000);
    assert!(fps > 14.0, "{fps:.1} fps after the route changed");
    assert!(
        old_rung(&w.path, SCREEN) <= 1,
        "rung {}",
        old_rung(&w.path, SCREEN)
    );
}

#[test]
fn a_path_that_jitters_by_itself_is_not_punished_for_it() {
    let w = shared(5_000_000, 90, |w| w.jitter = 150);
    let (fps, _) = w.video(30_000, 90_000);
    assert!(fps > 10.0, "{fps:.1} fps on a jittery but ample link");
    assert!(
        w.path.verified() > 1_200_000.0,
        "verified collapsed to {:.0} on a 5 Mbit/s link",
        w.path.verified()
    );
}

#[test]
fn a_still_screen_gets_its_resolution_without_having_to_move() {
    let w = shared(20_000_000, 12, |w| w.content = Content::Still);
    assert_eq!(w.path.width(), 1920, "verified {}", w.path.verified());
    // ... and on a small link, stays at the size whose keyframe that link can afford.
    let small = shared(400_000, 40, |w| w.content = Content::Still);
    assert!(small.path.width() <= 1280, "width {}", small.path.width());
    let (_, p95, _) = small.voice(8_000, 40_000);
    assert!(p95 <= 120, "voice late p95 {p95} ms");
}

#[test]
fn content_that_comes_and_goes_does_not_cost_a_keyframe_each_time() {
    let w = shared(1_500_000, 120, |w| w.content = Content::Bursts);
    // Settled: no more resolution changes, so no more full-size keyframes.
    let keys = w.keyframes(40_000, 120_000);
    assert!(
        keys <= 2,
        "{keys} keyframes in 80 s of scrolling and stopping"
    );
    let (_, p95, _) = w.voice(10_000, 120_000);
    assert!(p95 <= 120, "voice late p95 {p95} ms");
}

#[test]
fn camera_and_screen_share_one_link_instead_of_fighting_over_it() {
    let mut w = World::new(1_500_000);
    w.run(2_000);
    w.share(SCREEN);
    w.share(CAMERA);
    w.run(60_000);
    let (_, p95, _) = w.voice(10_000, 60_000);
    assert!(p95 <= 120, "voice late p95 {p95} ms");
    // What the two actually sent between them, over a stretch long enough to take in
    // a rung being tried and given back: most of the link, and not more than it.
    let both = w.sent(30_000, 60_000);
    assert!(
        (500_000.0..=1_388_000.0).contains(&both),
        "the two tracks sent {both:.0} bit/s of ~1388000 available"
    );
    let (fps, _) = w.video(20_000, 60_000);
    assert!(fps > 12.0, "{fps:.1} frames a second across both tracks");
}

#[test]
fn a_peer_that_never_reports_gets_exactly_what_it_always_got() {
    let w = shared(800_000, 20, |w| w.reports = false);
    assert!(!w.path.steered());
    assert_eq!(w.path.rung(SCREEN), SCREEN_UNSTEERED);
    assert_eq!(w.path.pace(w.now()), 0);
    assert!(w.path.may_send(SCREEN, 1 << 20, w.now()));
}

#[test]
fn a_peer_that_says_it_reports_and_never_does_is_not_waited_on_forever() {
    let mut w = World::new(20_000_000);
    w.run(2_000);
    w.share(SCREEN);
    w.reports = false; // answered the probe; nothing after
    w.run(12_000);
    assert!(
        !w.path.steered(),
        "still waiting on reports that are not coming"
    );
    let (fps, _) = w.video(10_000, 12_000);
    assert!(fps > 10.0, "{fps:.1} fps once given up on");
}

#[test]
fn a_share_restarted_in_the_same_call_starts_from_what_was_learned() {
    let mut w = shared(800_000, 30, |_| {});
    let learned = w.path.verified();
    let now = w.now();
    w.on[SCREEN] = false;
    w.path.track(SCREEN, false, now);
    w.run(40_000);
    w.share(SCREEN);
    let restarted = w.ms;
    w.run(restarted + 15_000);
    assert!(
        w.path.verified() > learned * 0.6,
        "{} after {learned}",
        w.path.verified()
    );
    let (_, _, worst) = w.voice(restarted, restarted + 15_000);
    assert!(
        worst <= 400,
        "voice {worst} ms late when the share restarted"
    );
}

#[test]
fn the_pacer_spaces_bytes_and_banks_only_a_burst() {
    let t0 = Instant::now();
    let mut pacer = Pacer::new(t0);
    // 800 kbit/s is 100 bytes a millisecond. The first few kilobytes go at once...
    assert_eq!(pacer.book(1000, 800_000, t0), t0);
    assert_eq!(pacer.book(1000, 800_000, t0), t0);
    assert_eq!(pacer.book(1000, 800_000, t0), t0);
    // ... and from then on each waits for the one before.
    assert_eq!(
        pacer.book(1000, 800_000, t0),
        t0 + Duration::from_millis(10)
    );
    assert_eq!(
        pacer.book(1000, 800_000, t0),
        t0 + Duration::from_millis(20)
    );
    // A long idle stretch buys the same burst again, not a minute's worth.
    let later = t0 + Duration::from_secs(60);
    assert_eq!(pacer.book(3000, 800_000, later), later);
    assert_eq!(
        pacer.book(1000, 800_000, later),
        later + Duration::from_millis(10)
    );
    // Unpaced means unpaced.
    assert_eq!(pacer.book(1 << 20, 0, later), later);
}

/// Cells larger than the pacer's burst — every cell the engine sends on a link faster
/// than about 1.2 Mbit/s, sized to a fiftieth of a second of the pace — leave at the pace,
/// not at about half of it. (They left at half: each booking advanced the bucket by its
/// own cost twice, less the burst, whenever a cell was larger than the burst. The model's
/// cells are 1100 bytes, under it, so no sweep ever saw it; the engine's are up to 16 KiB,
/// and a 6 Mb/s rung paced at 8.3 Mbit/s left at 4.7 — 23 frames a second of 30, and the
/// rest held back at the gate for a backlog that was the pacer's own.)
#[test]
fn the_pacer_releases_large_cells_at_its_pace() {
    let t0 = Instant::now();
    for (pace, cell) in [
        (8_280_000u32, 16_384usize),
        (4_140_000, 10_240),
        (1_600_000, 4_096),
    ] {
        let mut pacer = Pacer::new(t0);
        let mut last = t0;
        for _ in 0..100 {
            // Released as soon as allowed, as the send task does.
            last = pacer.book(cell, pace, last);
        }
        let took = last.duration_since(t0).as_secs_f64();
        let ideal = 99.0 * cell as f64 * 8.0 / pace as f64;
        assert!(
            took <= ideal * 1.01 && took >= ideal * 0.95,
            "{cell}-byte cells at {pace} bit/s: 100 released over {took:.3} s, {ideal:.3} s at the pace"
        );
    }
}

#[test]
fn steering_can_be_switched_off_and_on_again_within_a_call() {
    let mut w = shared(800_000, 30, |_| {});
    let learned = w.path.verified();
    assert!(w.path.steered() && old_rung(&w.path, SCREEN) > 0);
    // Off: the video goes out the way it does to a peer that never reported.
    w.path.unsteer();
    let now = w.now();
    assert!(!w.path.steered());
    assert_eq!(w.path.pace(now), 0);
    assert_eq!(w.path.rung(SCREEN), SCREEN_UNSTEERED);
    assert!(!w.path.holding());
    assert!(w.path.may_send(SCREEN, 1 << 20, now));
    // On: steered again as soon as the far end is heard from, from what was learned.
    w.reports = false;
    w.run(32_000);
    w.reports = true;
    w.path
        .peer_reports(Some(std::time::Duration::from_millis(40)));
    w.run(50_000);
    assert!(w.path.steered());
    assert!(
        w.path.verified() > learned * 0.5 && w.path.verified() < learned * 1.5,
        "{} after {learned}",
        w.path.verified()
    );
    // (Once what two seconds of unsteered video left in the link has drained — eight
    // seconds of it, on this one, held through from the first report that said so.)
    let (_, p95, _) = w.voice(43_000, 50_000);
    assert!(p95 <= 150, "voice late p95 {p95} ms once steered again");
}

/// The engine's send task tells the controller of each cell as it leaves — from another
/// task, a moment after the fact, and so sometimes after the track the cell belongs to
/// has been switched off. Nobody will ever acknowledge that cell. Counted as still on
/// the path, it had the next hold wait for it for the rest of the call: stop sharing
/// with the camera on, and the camera froze at the next hiccup.
#[test]
fn a_track_switched_off_does_not_leave_the_other_waiting_on_it() {
    let mut w = World::new(2_000_000);
    w.capacity = vec![(0, 2_000_000), (45_000, 0), (45_150, 2_000_000)];
    w.run(2_000);
    w.share(SCREEN);
    w.share(CAMERA);
    w.run(30_000);
    let now = w.now();
    let straggler = w.seq[CAMERA];
    w.on[CAMERA] = false;
    w.path.track(CAMERA, false, now);
    w.path.released(CAMERA, straggler, now);
    // ... and then a stall, to make sure of a hold.
    w.run(120_000);
    assert!(!w.path.holding(), "still holding, a minute after the stall");
    let (fps, _) = w.video(50_000, 120_000);
    assert!(
        fps > 10.0,
        "the screen was left at {fps:.1} frames a second"
    );
}

/// A share sends more than its picture: its own sound goes out beside it, as much again
/// as the voice, and is not steered. With a screen that is hardly moving the video is
/// next to nothing — so when the link becomes too small for voice, sound and picture
/// together, holding the picture cures nothing, and the voice stays late for as long as
/// the sound is in its way. (Found with the real app: 800 → 300 kbit/s under a still
/// share, and the voice half a second late for a quarter of a minute.)
#[test]
fn the_shares_own_sound_gives_way_when_the_picture_is_not_what_is_in_the_voices_way() {
    for whole in [false, true] {
        let w = shared(800_000, 120, |w| {
            w.content = Content::Still;
            w.sound = true;
            w.whole_frames = whole;
            // Voice 112, sound 112: what is left of 230 is not enough for anything.
            w.capacity = vec![(0, 800_000), (30_000, 230_000)];
        });
        assert!(
            w.sound_shed_ms > 5_000,
            "whole {whole}: the share's sound was never given up ({} ms)",
            w.sound_shed_ms
        );
        let (_, p95, _) = w.voice(40_000, 120_000);
        assert!(
            p95 <= 200,
            "whole {whole}: voice late p95 {p95} ms on the small link"
        );
        let (_, _, worst) = w.voice(30_000, 40_000);
        assert!(
            worst <= 1500,
            "whole {whole}: voice {worst} ms late as the link shrank"
        );
    }
}

// ── The two findings of the 2026-12-01 review that held this back, as its reviewer
//    wrote them. `events` checks the same two promises on every link. ──

#[test]
fn a_link_that_hiccups_now_and_then_is_not_talked_down_to_nothing() {
    let w = shared(20_000_000, 300, |w| {
        let mut cap = vec![(0, 20_000_000)];
        let mut t = 20_000;
        while t < 300_000 {
            cap.push((t, 0));
            cap.push((t + 150, 20_000_000));
            t += 10_000;
        }
        w.capacity = cap;
    });
    assert!(
        old_rung(&w.path, SCREEN) <= 2,
        "rung {} verified {}",
        old_rung(&w.path, SCREEN),
        w.path.verified()
    );
}

#[test]
fn a_short_dip_does_not_pin_the_share_low_for_good() {
    let w = shared(20_000_000, 150, |w| {
        w.capacity = vec![(0, 20_000_000), (20_000, 100_000), (23_000, 20_000_000)];
    });
    assert_eq!(
        old_rung(&w.path, SCREEN),
        0,
        "verified {}",
        w.path.verified()
    );
}

mod compare;
mod costs;
mod events;
mod fan;
mod fan3;
mod fan3gates;
mod fangates;
mod faster;
mod mesh;
mod room;
mod sizing;
mod sweeps;
mod unseen;
mod wayback;
