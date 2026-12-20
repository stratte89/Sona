//! Video held up where the voice does not go (see `unseen`): a stall of the video alone,
//! in front of the link, with the voice and the reports still passing — as when a relay's
//! QUIC sending is short of window for want of acknowledgements and its datagrams go
//! first.

use super::super::unseen::UNSEEN;
use super::*;

/// A share on a link of `bps`, 40 ms each way, whose video stops in front of the link
/// for the length of `stall` while the voice goes on: `(frames captured once a frame in
/// the stall was overdue, frames a second before it and from a second after it, p90 age
/// of the frames shown from a second after it, voice p95 through it)`.
fn through_a_video_stall(bps: u64, stall: (u64, u64)) -> (usize, f64, f64, u64, i64) {
    let mut w = World::new(bps);
    w.delay = vec![(0, 40)];
    w.video_stall = Some(stall);
    w.run(2_000);
    w.share(SCREEN);
    w.run(stall.1 + 15_000);
    let overdue = stall.0 + w.path.trip().as_millis() as u64 + UNSEEN.as_millis() as u64 + 150;
    let into = w
        .frames
        .iter()
        .filter(|f| (overdue..stall.1).contains(&f.captured))
        .count();
    let (before, _) = w.video(stall.0 - 10_000, stall.0);
    let (after, age) = w.video(stall.1 + 1_000, stall.1 + 15_000);
    let (_, voice, _) = w.voice(stall.0, stall.1);
    eprintln!(
        "{bps} bps: {into} frames sent into the stall once overdue; {before:.1} fps before, \
         {after:.1} after, p90 age after {age} ms; voice through it p95 {voice} ms"
    );
    (into, before, after, age, voice)
}

/// A stall of the video alone costs the frames that were already in it, and no more:
/// nothing new is sent into it once a frame in it is overdue, and the picture is live
/// again a second after it clears. (Without `unseen`, 20 frames at 1.2 Mbit/s and 36 at 5
/// went into this one after a frame in it was overdue. In this model the voice queues
/// behind them once the stall clears and the controller holds for that, so the picture
/// after it is not much older either way; behind a relay the voice is sent ahead of them,
/// and nothing would — see `unseen` for what that cost in the engine.)
#[test]
fn a_stall_the_voice_does_not_see_is_not_sent_into() {
    for bps in [1_200_000, 5_000_000] {
        let (into, before, after, age, voice) = through_a_video_stall(bps, (30_000, 32_000));
        assert_eq!(into, 0, "{bps}: frames sent into the stall");
        assert!(age <= 500, "{bps}: frames p90 {age} ms old after the stall");
        assert!(
            after >= before * 0.8,
            "{bps}: {after:.1} frames a second after the stall, {before:.1} before"
        );
        // It was the video's to bear: the voice went on as it was.
        assert!(voice <= 60, "{bps}: voice through the stall p95 {voice} ms");
    }
}
