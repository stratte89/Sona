//! A share printed by what it sends — bitrate, frame rate, width — and never by rung index,
//! so that the same calls can be compared line for line across two trees whose ladders are
//! numbered differently. (Written when two rungs were added above the 3 Mb/s one: every
//! index below them moved by two, and nothing about the calls below them was meant to.)

use super::*;

/// `cargo test --release -p client-core --lib compare::trace_by_bitrate -- --ignored --nocapture`
/// on both trees, then diff the `CMP` lines. Each line is one call: when the first frame
/// was shown, the voice over the opening ten seconds and after, and every change of what
/// the screen is sent at, `deciseconds:kbit/s@fps/width`, with `H` for a hold.
#[test]
#[ignore = "a trace to compare across trees: diff the CMP lines"]
fn trace_by_bitrate() {
    for bps in [
        250_000u64, 400_000, 800_000, 1_200_000, 2_000_000, 3_000_000, 3_600_000, 4_000_000,
        5_000_000, 20_000_000,
    ] {
        for (content, name) in [
            (Content::Busy, "busy"),
            (Content::Still, "still"),
            (Content::Bursts, "bursts"),
        ] {
            for whole in [false, true] {
                let mut w = World::new(bps);
                w.content = content;
                w.whole_frames = whole;
                w.delay = vec![(0, 40)];
                w.run(2_000);
                w.share(SCREEN);
                let mut seen = Vec::new();
                let mut last = (0, 0, 0, false);
                while w.ms < 120_000 {
                    w.run(w.ms + 100);
                    let rung = w.path.rung(SCREEN);
                    let now = (
                        rung.bitrate / 1000,
                        rung.fps as u32,
                        w.path.width(),
                        w.path.holding(),
                    );
                    if now != last {
                        seen.push(format!(
                            "{}:{}@{}/{}{}",
                            w.ms / 100,
                            now.0,
                            now.1,
                            now.2,
                            if now.3 { "H" } else { "" }
                        ));
                        last = now;
                    }
                }
                eprintln!(
                    "CMP {bps} {name} whole={whole} first={:?} voice 2-12 s {:?} late {:.2} s | \
                     12-120 s {:?} late {:.2} s | {}",
                    w.first_shown(),
                    w.voice(2_000, 12_000),
                    w.seconds_late(2_000, 12_000, 100),
                    w.voice(12_000, 120_000),
                    w.seconds_late(12_000, 120_000, 100),
                    seen.join(" ")
                );
            }
        }
    }
}
