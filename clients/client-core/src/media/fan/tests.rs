//! The Fan's bookkeeping, without a link model: who is on which layer as viewers ask,
//! leave and come back; keyframes; the thumbnail schedule. (How the rules steer a share
//! through a link: `uplink/tests/{fan,fangates}.rs`.)

use std::time::{Duration, Instant};

use super::*;
use crate::media::uplink::Report;

fn path(now: Instant) -> Path {
    let mut p = Path::new();
    p.peer_reports(Some(Duration::from_millis(40)));
    p.track(SCREEN, true, now);
    p
}

fn at(t0: Instant, ms: u64) -> Instant {
    t0 + Duration::from_millis(ms)
}

/// A Fan with viewers 0..n, each asking for `wanted`, opened at `t0`.
fn fan(n: u32, wanted: Layer, t0: Instant) -> Fan {
    let mut fan = Fan::new(Rules::default());
    fan.open((0..n).map(|id| (id, path(t0), wanted)).collect(), t0);
    fan
}

fn tick(fan: &mut Fan, now: Instant) {
    fan.tick(|_| 0, |_| 0.0, now);
}

#[test]
fn what_each_viewer_is_sent_follows_what_it_asks_for() {
    let t0 = Instant::now();
    let mut fan = fan(3, Layer::Thumb, t0);
    assert_eq!(fan.full_viewers(), 0, "nobody asked for the full stream");
    assert_eq!(fan.serving(0), Some((Layer::Thumb, false)));
    assert!(!fan.take_key(t0), "nothing of the full stream to key");
    fan.want(1, Layer::Full, at(t0, 600));
    assert_eq!(fan.serving(1), Some((Layer::Full, false)));
    assert!(fan.viewer(1).unwrap().opening() && fan.viewer(1).unwrap().keyless());
    assert!(fan.take_key(at(t0, 600)), "its first frame is a keyframe");
    assert!(
        !fan.route(0, true),
        "a thumbnail viewer is not sent the full stream"
    );
    assert!(fan.route(1, true));
    fan.want(2, Layer::None, at(t0, 700));
    assert_eq!(fan.serving(2), Some((Layer::None, false)));
    assert!(
        !fan.thumb_due(2, 0, at(t0, 5_000)),
        "nothing to one that asked for nothing"
    );
    assert_eq!(
        fan.audience(),
        Audience {
            full: vec![1],
            thumb: vec![0],
            limited: vec![],
        }
    );
    // Back to the thumbnail: off the full stream at once, nothing held against it.
    fan.want(1, Layer::Thumb, at(t0, 30_000));
    assert_eq!(fan.serving(1), Some((Layer::Thumb, false)));
    assert_eq!(fan.viewer(1).unwrap().demoted, 0);
    assert_eq!(fan.full_viewers(), 0);
}

#[test]
fn a_viewer_moved_off_the_full_stream_is_reduced_until_it_is_tried_again() {
    let t0 = Instant::now();
    let mut fan = fan(2, Layer::Full, t0);
    let rules = fan.rules();
    let v = fan.viewers.iter_mut().find(|v| v.id == 0).unwrap();
    v.demote(&rules, t0);
    assert_eq!(fan.serving(0), Some((Layer::Thumb, true)));
    assert_eq!(fan.audience().limited, vec![0]);
    assert_eq!(
        fan.audience().thumb,
        vec![0],
        "limited viewers see the thumbnail"
    );
    // Asking again does not jump the queue ...
    fan.want(0, Layer::Thumb, at(t0, 1_000));
    fan.want(0, Layer::Full, at(t0, 2_000));
    assert_eq!(fan.serving(0), Some((Layer::Thumb, true)));
    // ... and once it is due, it is put back (one at a time, by the clock).
    let due = fan.viewer(0).unwrap().retry_at().unwrap();
    // (Nobody else opening: viewer 1 is counted by then.)
    fan.viewers.iter_mut().find(|v| v.id == 1).unwrap().opening = None;
    tick(&mut fan, due + Duration::from_millis(10));
    assert_eq!(fan.serving(0), Some((Layer::Full, false)));
}

#[test]
fn a_leg_that_drops_and_comes_back_is_the_same_viewer() {
    let t0 = Instant::now();
    let mut fan = fan(3, Layer::Full, t0);
    let rules = fan.rules();
    fan.viewers
        .iter_mut()
        .find(|v| v.id == 0)
        .unwrap()
        .demote(&rules, t0);
    let retry = fan.viewer(0).unwrap().retry_at().unwrap();
    fan.leave(0, at(t0, 5_000));
    assert!(fan.viewer(0).is_none());
    fan.join(0, path(at(t0, 12_000)), Layer::Full, at(t0, 12_000));
    let v = fan.viewer(0).unwrap();
    assert_eq!(v.layer(), Layer::Thumb, "still moved off the full stream");
    assert_eq!(
        v.retry_at(),
        Some(retry),
        "and retried when it would have been"
    );
    assert_eq!(v.demoted, 1);
    // A viewer gone longer than that is new.
    fan.leave(1, at(t0, 20_000));
    tick(&mut fan, at(t0, 20_000) + REJOIN_MEMORY);
    fan.join(
        1,
        path(at(t0, 60_000)),
        Layer::Full,
        at(t0, 20_000) + REJOIN_MEMORY,
    );
    assert_eq!(fan.serving(1), Some((Layer::Full, false)));
    // One that left the call is not kept at all.
    fan.leave(2, at(t0, 70_000));
    fan.forget(2);
    assert!(fan.gone.is_empty());
}

#[test]
fn a_flapping_leg_does_not_lift_a_refusal() {
    let t0 = Instant::now();
    let mut fan = fan(3, Layer::Full, t0);
    let rules = fan.rules();
    for v in fan.viewers.iter_mut() {
        v.demote(&rules, t0);
    }
    fan.refused = Some((3, t0));
    assert!(fan.starved());
    fan.leave(2, at(t0, 1_000));
    tick(&mut fan, at(t0, 1_100));
    assert!(fan.starved(), "a leg dropping is not a viewer leaving");
    fan.join(2, path(at(t0, 4_000)), Layer::Full, at(t0, 4_000));
    assert_eq!(fan.serving(2), Some((Layer::Thumb, true)));
    // Gone for good: one fewer watches, and the share is offered again.
    fan.forget(2);
    tick(&mut fan, at(t0, 5_000));
    assert!(!fan.starved());
}

#[test]
fn keyframes_for_many_reasons_are_one_a_second() {
    let t0 = Instant::now();
    let mut fan = fan(3, Layer::Full, t0);
    assert!(fan.take_key(t0));
    let mut keys = 0;
    for ms in (0..3_000).step_by(10) {
        let now = at(t0, ms);
        fan.key_request(ms as u32 % 3);
        if fan.take_key(now) {
            keys += 1;
        }
    }
    assert_eq!(keys, 2, "one a second however many ask");
    fan.want(0, Layer::Thumb, at(t0, 3_000));
    let _ = fan.take_key(at(t0, 4_000));
    fan.key_request(0);
    assert!(!fan.take_key(at(t0, 6_000)), "not for a thumbnail viewer");
}

/// A report to `path` saying the voice arrives `late` ms after its best.
fn report(path: &mut Path, n: &mut u32, late: i32, now: Instant) {
    *n += 5;
    path.report(
        &Report {
            slot: SCREEN,
            seq: None,
            held_ms: 0,
            voice: *n,
            lo: Some(late),
            gap_ms: 10,
            decode_queue: 0,
        },
        now,
    );
}

#[test]
fn thumbnails_are_spread_over_their_second_and_thin_out_while_every_voice_is_late() {
    let t0 = Instant::now();
    let mut fan = fan(4, Layer::Thumb, t0);
    let mut counts = [0u32; 4];
    let mut sent = Vec::new();
    let mut every = Vec::new();
    for ms in (0..60_000u64).step_by(10) {
        let now = at(t0, ms);
        // Every pair's voice on time, then late together from 10 s to 25 s, then on time.
        let late = if (10_000..25_000).contains(&ms) {
            90
        } else {
            0
        };
        if ms % 100 == 0 {
            for (id, n) in counts.iter_mut().enumerate() {
                let p = fan.path_mut(id as u32).unwrap();
                report(p, n, late, now);
            }
        }
        tick(&mut fan, now);
        for id in 0..4 {
            if fan.thumb_due(id, 0, now) {
                fan.thumb_sent(id, now);
                sent.push((ms, id));
            }
        }
        if ms % 1_000 == 0 {
            every.push((ms, fan.thumb_every()));
        }
    }
    // Spread: no two within a quarter second of each other while all is well.
    let early: Vec<u64> = sent
        .iter()
        .filter(|(ms, _)| *ms < 10_000)
        .map(|(ms, _)| *ms)
        .collect();
    assert!(early.windows(2).all(|w| w[1] - w[0] >= 250), "{early:?}");
    assert!(
        early.len() >= 36,
        "about one a second each: {}",
        early.len()
    );
    // Thinned: doubling each second the lateness lasts, to one every eight seconds ...
    let at_s = |s: u64| every.iter().find(|(ms, _)| *ms == s * 1_000).unwrap().1;
    assert_eq!(at_s(9), Duration::from_secs(1));
    assert_eq!(at_s(14), Duration::from_secs(8));
    // ... and back once the voice has been on time ten seconds.
    assert_eq!(at_s(34), Duration::from_secs(8));
    assert!(at_s(40) < Duration::from_secs(8));
    assert_eq!(at_s(59), Duration::from_secs(1));
    let thinned = sent
        .iter()
        .filter(|(ms, _)| (15_000..25_000).contains(ms))
        .count();
    assert!(thinned <= 8, "{thinned} thumbnails while the uplink queued");
}

/// A viewer moved off the full stream and tried on it again opens on a share whose counted
/// viewer's `Path` climbs meanwhile (a cold one, alone after a refusal): the share's rung does
/// not rise until the retried viewer is counted, and then follows the `Path`s again
/// ([`Rules::hold_for_retry`]).
#[test]
fn a_viewer_tried_again_is_not_left_behind_by_a_climbing_share() {
    let t0 = Instant::now();
    let mut fan = fan(2, Layer::Full, t0);
    let rules = fan.rules();
    fan.viewers.iter_mut().find(|v| v.id == 0).unwrap().opening = None;
    fan.viewers
        .iter_mut()
        .find(|v| v.id == 1)
        .unwrap()
        .demote(&rules, t0);
    tick(&mut fan, at(t0, 1_000));
    let bottom = fan.rung_index();
    let due = fan.viewer(1).unwrap().retry_at().unwrap();
    tick(&mut fan, due);
    assert!(fan.viewer(1).unwrap().opening(), "tried again");
    // The counted viewer's link is shown to carry far more while the other opens.
    let now = due + Duration::from_millis(500);
    fan.path_mut(0).unwrap().seed(6_000_000.0, now);
    assert!(fan.path_mut(0).unwrap().rung_index(SCREEN) < bottom);
    tick(&mut fan, now);
    assert_eq!(
        fan.rung_index(),
        bottom,
        "not while the retried viewer opens"
    );
    // Counted: the share follows the `Path`s again.
    fan.viewers.iter_mut().find(|v| v.id == 1).unwrap().opening = None;
    fan.path_mut(1).unwrap().seed(6_000_000.0, now);
    tick(&mut fan, now + Duration::from_millis(10));
    assert!(fan.rung_index() < bottom, "r{}", fan.rung_index());
}

#[test]
fn a_viewer_that_asks_for_the_full_stream_after_thumbnails_opens_cold() {
    let t0 = Instant::now();
    let mut fan = fan(2, Layer::Thumb, t0);
    // Its thumbnails taught its `Path` a rate (here: as much as it likes).
    fan.thumb_sent(0, at(t0, 1_000));
    fan.path_mut(0).unwrap().seed(5_000_000.0, at(t0, 1_000));
    fan.want(0, Layer::Full, at(t0, 2_000));
    let v = fan.viewer(0).unwrap();
    assert!(
        v.path.verified() < 1_000_000.0,
        "renewed: {} b/s",
        v.path.verified()
    );
    assert!(v.path.steered(), "it still reports");
}
