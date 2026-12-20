//! Both ends of a call sharing at once: the way back carries the far end's own share.
//!
//! The reports that steer a share come back over the far end's uplink. Until both ends
//! could share, that carried the far end's voice and the reports; now it may carry the far
//! end's own share as well, steered by its own controller to fill that uplink, and a
//! report waits its turn behind whatever of that share is queued there — a frame being
//! paced out, a keyframe, a rung on trial. A report held up says nothing about *when*
//! (`report::REPORT_LATE`), and one that is long enough in coming is a silence. And the
//! uplink being steered now carries this end's reports on the far end's share, and the
//! transport's acknowledgements of it.
//!
//! On the real engine (`tests/share_uplink/both_ways.rs`) a share in such a call ends
//! where a share alone does on a link smaller by what that traffic takes, and no lower.
//! This holds the controller to the same on every link here.

use super::*;

/// A report on the wire, sealed, with the transport's framing.
const REPORT_BYTES: usize = 200;
/// What acknowledging a share costs the receiver's uplink: a share of what it receives.
/// (Measured on the engine over QUIC, reports and acknowledgements together: 35 kbit/s for
/// a share of 550 kbit/s at 15 frames a second, 63 for 4.5 Mbit/s at 30.)
const ACKED: f64 = 0.01;

/// An acknowledgement on the wire.
const ACK_BYTES: f64 = 50.0;

/// What is on the far end's uplink.
#[derive(Clone, Copy)]
enum Item {
    Voice,
    Share,
    Report(Report),
}

/// The far end's uplink, and its own share on it.
pub(super) struct WayBack {
    /// Bits a second.
    bps: f64,
    /// What its share sends, bits a second, and its frames a second.
    share: f64,
    fps: f64,
    /// Every this many ms its share opens a keyframe (six frames' worth) and then tries
    /// a rung up for two seconds (a fifth more).
    every: u64,
    /// Bytes of its frames waiting in its pacer, and when its next frame is due.
    paced: f64,
    next_frame: u64,
    /// Its uplink: bytes in order, and what each is; how much is waiting; and the bucket.
    wire: VecDeque<(f64, Item)>,
    queued: f64,
    bucket: f64,
    /// Acknowledgements this end owes for what of the share has crossed, bytes.
    acks: f64,
    /// This end's uplink carries its reports on the far end's share, and the transport's
    /// acknowledgements of it. Off: the reports' delay on the way back, and nothing else.
    owes: bool,
}

impl WayBack {
    /// A far end on `bps` of uplink, sharing at `fps` what a steered share takes of it: the
    /// controller's share ([`USE`]) of what the voice leaves.
    pub(super) fn new(bps: u64, fps: f64, every: u64) -> WayBack {
        WayBack {
            bps: bps as f64,
            share: (bps as f64 - VOICE_RATE) * USE,
            fps,
            every,
            paced: 0.0,
            next_frame: 0,
            wire: VecDeque::new(),
            queued: 0.0,
            bucket: 0.0,
            acks: 0.0,
            owes: true,
        }
    }

    fn push(&mut self, bytes: f64, item: Item) {
        self.queued += bytes;
        self.wire.push_back((bytes, item));
    }

    /// A report for this end, sent by the far end.
    pub(super) fn report(&mut self, report: Report) {
        self.push(REPORT_BYTES as f64, Item::Report(report));
    }

    /// One millisecond: the far end's voice and share onto its uplink, what is through
    /// it onto `back`, `delay` later. Returns what this end's uplink owes the far end's
    /// share for it: a report on each of its frames, and the acknowledgements.
    pub(super) fn step(
        &mut self,
        ms: u64,
        delay: u64,
        back: &mut VecDeque<(u64, Report)>,
    ) -> Vec<usize> {
        let mut owed = Vec::new();
        if ms.is_multiple_of(20) {
            self.push(VOICE_BYTES as f64, Item::Voice);
        }
        let phase = ms % self.every;
        let rate = if phase < 2_000 {
            self.share * 1.2
        } else {
            self.share
        };
        if ms >= self.next_frame {
            let interval = (1000.0 / self.fps) as u64;
            let frame = rate / self.fps / 8.0;
            let key = phase < interval;
            self.paced += if key { frame * 6.0 } else { frame };
            self.next_frame = ms + interval;
            // This end reports on each of its frames.
            if self.owes {
                owed.push(REPORT_BYTES);
            }
        }
        // Its pacer, a little over its rate — and nothing while what is already waiting
        // would make its own voice late: its controller holds (`GATE`).
        if self.queued * 8.0 < self.bps * GATE.as_secs_f64() {
            let out = self.paced.min(rate * REACH / 8000.0);
            self.paced -= out;
            if out > 0.0 {
                self.push(out, Item::Share);
            }
        }
        // Its uplink: whole items through a bucket with no more burst than the link's own.
        self.bucket = (self.bucket + self.bps / 8000.0).min(3000.0_f64.max(self.bps / 8000.0));
        while let Some((bytes, _)) = self.wire.front() {
            // (A paced stretch larger than the bucket goes through in parts.)
            let part = bytes.min(self.bucket);
            if part <= 0.0 {
                break;
            }
            let (bytes, item) = self.wire.pop_front().expect("checked");
            self.bucket -= part;
            self.queued -= part;
            if let Item::Share = item {
                // Acknowledged as it arrives, a packet at a time.
                self.acks += part * ACKED;
            }
            if part < bytes {
                self.wire.push_front((bytes - part, item));
                break;
            }
            if let Item::Report(report) = item {
                back.push_back((ms + delay, report));
            }
        }
        if self.acks >= ACK_BYTES {
            if self.owes {
                owed.push(self.acks as usize);
            }
            self.acks = 0.0;
        }
        owed
    }
}

impl WayBack {
    /// What the far end's share puts on this end's uplink, bits a second.
    fn owed(&self) -> f64 {
        self.fps * (REPORT_BYTES * 8) as f64 + self.share * ACKED
    }
}

/// How a five-minute call ended: the screen's rung (on the old ladder, 0 the best),
/// verified kbit/s, frames a second and the voice's p95 over the last two minutes, and
/// holds.
#[derive(Debug, Clone, Copy)]
struct Ended {
    rung: usize,
    verified: u64,
    fps: f64,
    voice: i64,
    holds: u32,
}

impl std::fmt::Display for Ended {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "r{} {:>5}k {:>4.1} fps voice {:>3} held {:>2}",
            self.rung, self.verified, self.fps, self.voice, self.holds
        )
    }
}

/// The far end, for [`call`].
#[derive(Clone, Copy)]
enum Far {
    /// Only watching: the way back carries its voice and the reports.
    Watching,
    /// Sharing through an uplink of so many bits a second — and this end's uplink
    /// carrying nothing for that share: the reports' delay on the way back, alone.
    Delaying(u64),
    /// Sharing through an uplink of so many bits a second, as it does.
    Sharing(u64),
}

/// A share on `bps`, five minutes.
fn call(bps: u64, far: Far, seed: u32, whole: bool) -> Ended {
    let w = shared(bps, 300, |w| {
        w.rng = seed;
        w.delay = vec![(0, 20)];
        w.whole_frames = whole;
        w.way_back = match far {
            Far::Watching => None,
            Far::Delaying(back) => Some(WayBack {
                owes: false,
                ..WayBack::new(back, 15.0, 10_000)
            }),
            Far::Sharing(back) => Some(WayBack::new(back, 15.0, 10_000)),
        };
    });
    let (_, voice, _) = w.voice(180_000, 300_000);
    let (fps, _) = w.video(180_000, 300_000);
    Ended {
        rung: old_rung(&w.path, SCREEN),
        verified: (w.path.verified() / 1000.0) as u64,
        fps,
        voice,
        holds: w.holds,
    }
}

/// The same share four ways: the far end watching; the far end sharing through `back`,
/// with only the reports' delay of it, and then as it does; and — the physics of that —
/// the far end watching on a link smaller by what its share puts on this one.
fn four(bps: u64, back: u64, seed: u32, whole: bool) -> [Ended; 4] {
    let owed = WayBack::new(back, 15.0, 10_000).owed() as u64;
    [
        call(bps, Far::Watching, seed, whole),
        call(bps, Far::Delaying(back), seed, whole),
        call(bps, Far::Sharing(back), seed, whole),
        call(bps - owed, Far::Watching, seed, whole),
    ]
}

#[test]
#[ignore = "a survey to read: cargo test --release --lib media::uplink::tests::wayback -- --ignored --nocapture"]
fn survey() {
    for bps in [500_000u64, 800_000, 1_500_000, 3_000_000, 10_000_000] {
        for back in [800_000u64, 1_500_000, 6_000_000] {
            for whole in [false, true] {
                for seed in SEEDS {
                    let [watching, delaying, sharing, physics] = four(bps, back, seed, whole);
                    eprintln!(
                        "{bps:>8} back {back:>7} {}: watching {watching} | delayed {delaying} | \
                         sharing {sharing} | physics {physics}",
                        if whole { "whole" } else { "cells" }
                    );
                }
            }
        }
    }
}

/// **A report that comes back behind the far end's own share steers as well as one that
/// does not; and a share in a call where both ends share ends where its link leaves it.**
///
/// The way back full of the far end's share — a keyframe of it every ten seconds, and a
/// rung on trial after each — holds every report up by as much as the far end's queue
/// will (`GATE` of its link). Measured over five minutes, against the same call with the
/// far end only watching: the same rung, the same frames a second, the same voice, on every
/// link and in every case (90 of 90 in the survey). What the far end's share does cost is
/// room on this end's uplink — its reports on that share, and the acknowledgements — and
/// that is held to the same call on a link that much smaller: within a rung or two, by
/// the rung at the end of the call (which on a link short of a rung is a matter of when
/// the call ends: 86 of 90 the same, the rest one or two), and the frames a second the
/// last two minutes had (7.5 against 9.8 at the worst, on 500 kbit/s beside a 6 Mbit/s
/// share).
#[test]
fn a_report_behind_the_far_ends_share_steers_as_well_and_the_share_ends_where_its_link_leaves_it() {
    let thorough = !cfg!(debug_assertions);
    let links: &[u64] = if thorough {
        &[500_000, 800_000, 1_500_000, 3_000_000, 10_000_000]
    } else {
        &[800_000, 3_000_000]
    };
    let backs: &[u64] = if thorough {
        &[800_000, 1_500_000, 6_000_000]
    } else {
        &[6_000_000]
    };
    let seeds: &[u32] = if thorough { &SEEDS } else { &SEEDS[..1] };
    let mut broken = Vec::new();
    for &bps in links {
        for &back in backs {
            for whole in [false, true] {
                for &seed in seeds {
                    let [watching, delaying, sharing, physics] = four(bps, back, seed, whole);
                    let tag = format!("{bps} bps, back {back}, whole {whole}, seed {seed:x}");
                    if delaying.rung > watching.rung
                        || delaying.fps < watching.fps - 0.5
                        || delaying.voice > watching.voice + 20
                    {
                        broken.push(format!(
                            "{tag}: reports delayed behind the far end's share: {delaying} \
                             against {watching}"
                        ));
                    }
                    if sharing.rung > physics.rung + 2
                        || sharing.fps < physics.fps * 0.7
                        || sharing.voice > 200
                    {
                        broken.push(format!(
                            "{tag}: the far end sharing: {sharing} against its link's \
                             physics {physics}"
                        ));
                    }
                }
            }
        }
    }
    assert!(broken.is_empty(), "{}", broken.join("\n"));
}
