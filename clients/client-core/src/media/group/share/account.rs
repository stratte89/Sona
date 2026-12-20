//! The share's account of itself, once a second while it runs — enough to judge a share
//! from the log, at the level a 1:1 call logs its uplink line: the encoder's line (the
//! 1:1 call's, with the Fan's `diag` as its steering: per viewer its layer, whether it is
//! counted, verified rate, rung, pace, voice lateness, `quiet`, holds and trials), and a
//! line per pair of what its pacer and transport did (waiting, oldest frame, the share of
//! time the transport refused, copies and thumbnails queued, copies thrown away), with how
//! far apart one frame's copies reached their pacers.
//!
//! Both go into the call's `VideoStats` (the shell logs what is there; the tests read
//! their own) — the encoder's in the screen's slot, the pairs' in the camera's, which a
//! group call never uses.

use std::sync::atomic::Ordering;
use std::time::Instant;

use super::fanout::FanSteer;
use super::Share;
use crate::media::{peer_slot, Track, VideoSource};

impl<S: VideoSource> Share<S> {
    pub(super) fn account(&mut self, now: Instant) {
        let secs = now.duration_since(self.accounted).as_secs_f32();
        self.accounted = now;
        let Some(fan) = self.fan.as_mut() else {
            return;
        };
        let waiting: usize = self.links.iter().map(|l| l.backlog()).sum();
        let busy = self
            .links
            .iter()
            .map(|l| l.pacing.blocked.load(Ordering::Relaxed))
            .max()
            .unwrap_or(0);
        let pacing = self
            .links
            .iter()
            .map(|l| (l.fan_id, l.pacing.clone()))
            .collect();
        let steer = FanSteer {
            fan,
            pacing,
            sent_to: Vec::new(),
        };
        let line = self.hleg.account(&steer, (waiting, busy), secs);
        self.stats.latest(peer_slot(Track::Screen), line);
        let spread = std::mem::take(&mut self.spread);
        let (made, bytes) = self.thumbs.as_ref().map_or((0, 0), |t| (t.made, t.bytes));
        let mut pairs = format!(
            "group share pairs (at {} ms): thumbnails made {made} ({} kB in all); one frame's copies \
             reached their pacers {} µs apart on average, {} µs at worst ({} frames)",
            now.saturating_duration_since(self.opened).as_millis(),
            bytes / 1000,
            spread.mean().as_micros(),
            spread.worst.as_micros(),
            spread.frames,
        );
        for link in &mut self.links {
            let oldest = link.oldest().map_or("-".to_string(), |at| {
                now.saturating_duration_since(at).as_millis().to_string()
            });
            let t = std::mem::take(&mut link.tally);
            let holds = std::mem::take(&mut link.holds);
            pairs += &format!(
                " | {}#{}: waiting {} kB (oldest {} ms), transport busy {} %, pace {} kbit/s{}; \
                 last {secs:.1} s: {} copies + {} thumbnails, {} kbit, {} thrown away ({} queue full), \
                 holds began at {holds:?}",
                link.fan_id,
                short(&link.peer_key),
                link.backlog() / 1000,
                oldest,
                link.pacing.blocked.load(Ordering::Relaxed) / 10,
                link.pacing.pace.load(Ordering::Relaxed) / 1000,
                if link.pacing.hold.load(Ordering::Relaxed) {
                    ", HOLD"
                } else {
                    ""
                },
                t.copies,
                t.thumbs,
                t.bytes * 8 / 1000,
                t.abandoned,
                t.full,
            );
        }
        self.stats.latest(peer_slot(Track::Camera), pairs);
    }
}

/// A member device key, short enough for a log line (its first eight characters).
fn short(key: &str) -> &str {
    key.get(..8).unwrap_or(key)
}
