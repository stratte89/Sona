//! A 1:1 call's [`Steer`] and [`Emit`]: one pair, one [`uplink::Path`], one send queue.
//! What these do is exactly what the encode task did with them before [`super::pump`]
//! was taken out of it.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use super::super::{
    pad, uplink, Outbound, Pacing, TrackSeal, CELL_QUANTUM, MAX_CELL_PLAINTEXT, MAX_MEDIA_MESSAGE,
};
use super::{Emit, Encoded, Steer};

/// The pair's `Path`, and what its send task has waiting to leave: what a 1:1 call is
/// steered by. Borrowed for the encode task's look at its tracks.
pub(crate) struct OnePath<'a> {
    pub(crate) path: &'a mut uplink::Path,
    pub(crate) pacing: &'a Pacing,
}

impl Steer for OnePath<'_> {
    fn steered(&self) -> bool {
        self.path.steered()
    }

    fn track(&mut self, slot: usize, on: bool, now: std::time::Instant) {
        // Off: whatever was in flight will never be shown, and whatever is still waiting
        // to leave is not sent (see [`Pacing::shares`]).
        if !on {
            self.pacing.shares[slot].fetch_add(1, Ordering::Relaxed);
        }
        self.path.track(slot, on, now);
    }

    fn fresh(&mut self, slot: usize, now: std::time::Instant) {
        self.path.fresh(slot, now);
    }

    fn may_send(&mut self, slot: usize, now: std::time::Instant) -> bool {
        self.path
            .may_send(slot, self.pacing.backlog.load(Ordering::Relaxed), now)
    }

    fn take_resync(&mut self, slot: usize, _now: std::time::Instant) -> bool {
        self.path.take_resync(slot)
    }

    fn rung(&self, slot: usize) -> uplink::Rung {
        self.path.rung(slot)
    }

    fn band(&self, slot: usize) -> uplink::Rung {
        self.path.band(slot)
    }

    fn rung_index(&self, slot: usize) -> usize {
        self.path.rung_index(slot)
    }

    fn cadence(&self, slot: usize) -> f32 {
        self.path.cadence(slot)
    }

    fn width(&self) -> u32 {
        self.path.width()
    }

    fn width_why(&self) -> uplink::Why {
        self.path.width_why()
    }

    fn qp(&self) -> Option<f64> {
        self.path.qp()
    }

    fn sized_by_qp(&self) -> Option<bool> {
        self.path.sized_by_qp()
    }

    fn encoder_keeps_up(&mut self, slot: usize, keeps_up: bool) {
        self.path.encoder_keeps_up(slot, keeps_up);
    }

    fn coded(&mut self, frame: uplink::Coded, now: std::time::Instant) {
        self.path.coded(frame, now);
    }

    fn describe(&self, now: std::time::Instant) -> String {
        let path = &self.path;
        if !path.steered() {
            "unsteered (adaptive video is off, or the peer does not report on video)".to_string()
        } else {
            format!(
                "steered — link shown to carry {:.0} kbit/s{}, paced at {} kbit/s, \
                 voice {} late (path's own {} ms){}",
                path.verified() / 1000.0,
                path.limit(now)
                    .map_or(String::new(), |l| format!(" (ceiling {:.0})", l / 1000.0)),
                path.pace(now) / 1000,
                path.late(now).map_or("unreported".to_string(), |d| format!(
                    "{} ms",
                    d.as_millis()
                )),
                path.quiet().as_millis(),
                if path.holding() { ", holding" } else { "" },
            )
        }
    }
}

/// One track's frames onto the pair's send queue: sealed with the track's key, in cells
/// sized to the pace.
pub(crate) struct OneQueue {
    pub(crate) seal: TrackSeal,
    pub(crate) tx: tokio::sync::mpsc::Sender<Outbound>,
    /// The track's keyframe flag: raised when a sealed frame could not be queued.
    pub(crate) kf: Arc<AtomicBool>,
}

impl Emit<OnePath<'_>> for OneQueue {
    fn ready(&self) -> bool {
        self.tx.capacity() != 0
    }

    fn emit(
        &mut self,
        link: &mut OnePath<'_>,
        frame: Encoded,
        now: std::time::Instant,
    ) -> Option<usize> {
        let (path, pacing) = (&mut *link.path, link.pacing);
        let mut stamped = frame.stamped;
        // A rung on trial is sent at the rung's rate (see [`super::pump`]).
        let trying = path.padding(frame.slot);
        if trying > 0 {
            let padded = trying as f32 / 8.0 * frame.stands_for.as_secs_f32();
            pad::pad(&mut stamped, (padded as usize).min(MAX_MEDIA_MESSAGE / 4));
        }
        // On a steered track, cells the link takes about one voice interval to
        // carry, so nothing waits long behind one; otherwise full-size, as ever.
        let cell = match path.pace(now) {
            0 => MAX_CELL_PLAINTEXT,
            pace => ((pace as usize / 8 / 50 / CELL_QUANTUM).max(1) * CELL_QUANTUM)
                .min(MAX_CELL_PLAINTEXT),
        };
        let first = self.seal.next_seq();
        let Ok(cells) = self.seal.seal_cells_sized(&stamped, cell) else {
            return None;
        };
        let bytes: usize = cells.iter().map(Vec::len).sum();
        let last = self.seal.next_seq().saturating_sub(1);
        pacing.backlog.fetch_add(bytes, Ordering::Relaxed);
        let out = Outbound {
            slot: frame.slot,
            first,
            cells,
            generation: pacing.abandon.load(Ordering::Relaxed),
            share: pacing.shares[frame.slot].load(Ordering::Relaxed),
        };
        if self.tx.try_send(out).is_err() {
            // Sealed and not sent: the peer will see a gap in the sequence and
            // a frame that refers to one it never got.
            pacing.backlog.fetch_sub(bytes, Ordering::Relaxed);
            self.kf.store(true, Ordering::Relaxed);
            return None;
        }
        path.queued(
            frame.slot,
            (first, last),
            bytes as u32,
            frame.opening,
            std::time::Instant::now(),
        );
        Some(bytes)
    }
}
