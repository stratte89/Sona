//! The full stream's encoder, steered by a Fan and emitting a copy per viewer: the group
//! share's [`Steer`] and [`Emit`] for `media::encode::pump` — the 1:1 call's encoder
//! (governor, refinement, sizing by the quantiser, the capture ask) with the Fan in place of
//! the one pair's `Path` and a fan-out in place of the one queue.
//!
//! A frame encoded is copied for every viewer the Fan routes it to, padded to the joint
//! trial's padding (`Fan::padding`), sealed with that pair's screen-track key, cut into
//! cells sized to that pair's pace, and `try_send` onto that pair's bounded queue. A full
//! queue never blocks the encoder: everything that pair had waiting is thrown away and it
//! waits for a keyframe (`Fan::abandoned`). The copies are made one after another in this
//! task; how far apart they reach their pacers is measured ([`Spread`]) — the amended Fan's
//! joint trials assume they cross the uplink together.

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::link::Link;
use crate::media::encode::{Emit, Encoded, Steer};
use crate::media::fan::{Fan, Layer};
use crate::media::send::{Outbound, Pacing};
use crate::media::uplink::{self, Coded, Rung, Why, SCREEN};
use crate::media::{pad, CELL_QUANTUM, MAX_CELL_PLAINTEXT, MAX_MEDIA_MESSAGE};

/// The Fan, as the encoder's [`Steer`]; and whom the frame in hand was sent to.
pub(super) struct FanSteer<'a> {
    pub(super) fan: &'a mut Fan,
    /// Each link's pacer, by Fan id: what waits there gates the encoder.
    pub(super) pacing: Vec<(u32, Arc<Pacing>)>,
    pub(super) sent_to: Vec<u32>,
}

impl Steer for FanSteer<'_> {
    fn steered(&self) -> bool {
        self.fan.steered()
    }

    fn track(&mut self, slot: usize, on: bool, _now: Instant) {
        // Off: what is still waiting to leave, on every pair, belongs to a share that is
        // over (see `Pacing::shares`). On: the Fan was opened for it already.
        if !on {
            for (_, pacing) in &self.pacing {
                pacing.shares[slot].fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    fn fresh(&mut self, _slot: usize, now: Instant) {
        self.fan.fresh(now);
    }

    fn may_send(&mut self, _slot: usize, now: Instant) -> bool {
        let backlog: Vec<(u32, usize)> = self
            .pacing
            .iter()
            .map(|(id, p)| (*id, p.backlog.load(Ordering::Relaxed)))
            .collect();
        self.fan.may_encode(
            |id| {
                backlog
                    .iter()
                    .find(|(i, _)| *i == id)
                    .map_or(0, |(_, b)| *b)
            },
            now,
        )
    }

    fn take_resync(&mut self, _slot: usize, now: Instant) -> bool {
        self.fan.take_key(now)
    }

    fn rung(&self, _slot: usize) -> Rung {
        self.fan.rung()
    }

    fn band(&self, _slot: usize) -> Rung {
        self.fan.band()
    }

    fn rung_index(&self, _slot: usize) -> usize {
        self.fan.rung_index()
    }

    fn cadence(&self, _slot: usize) -> f32 {
        self.fan.cadence()
    }

    fn width(&self) -> u32 {
        self.fan.width()
    }

    fn width_why(&self) -> Why {
        self.fan.width_why()
    }

    fn qp(&self) -> Option<f64> {
        self.fan.qp()
    }

    fn sized_by_qp(&self) -> Option<bool> {
        self.fan.sized_by_qp()
    }

    fn encoder_keeps_up(&mut self, _slot: usize, keeps_up: bool) {
        self.fan.encoder_keeps_up(keeps_up);
    }

    fn coded(&mut self, frame: Coded, now: Instant) {
        self.fan.coded(frame, &self.sent_to, now);
    }

    fn describe(&self, now: Instant) -> String {
        self.fan.describe(now)
    }
}

/// How far apart the copies of one frame reached their pacers: the first to the last.
#[derive(Default, Clone, Copy)]
pub(super) struct Spread {
    pub(super) frames: u32,
    pub(super) worst: Duration,
    pub(super) sum: Duration,
}

impl Spread {
    pub(super) fn note(&mut self, d: Duration) {
        self.frames += 1;
        self.worst = self.worst.max(d);
        self.sum += d;
    }

    pub(super) fn mean(&self) -> Duration {
        self.sum / self.frames.max(1)
    }
}

/// The fan-out: a copy of each frame to every viewer routed, onto its own queue.
pub(super) struct FanEmit<'a> {
    pub(super) links: &'a mut [Link],
    /// Some viewer is on the full stream and has room in its queue: worth encoding.
    pub(super) ready: bool,
    pub(super) spread: &'a mut Spread,
}

impl FanEmit<'_> {
    /// Is a frame worth encoding: does any viewer on the full stream have room for it?
    pub(super) fn ready(fan: &Fan, links: &[Link]) -> bool {
        links.iter().any(|l| {
            fan.viewer(l.fan_id)
                .is_some_and(|v| v.layer() == Layer::Full)
                && l.cells.capacity() > 0
        })
    }
}

/// A frame's cells, sized to `pace`: about one voice interval's worth of the link each,
/// so a voice frame waits behind no more than that (the 1:1 queue's rule); full-size when
/// unpaced.
pub(super) fn cell_size(pace: u32) -> usize {
    match pace {
        0 => MAX_CELL_PLAINTEXT,
        pace => {
            ((pace as usize / 8 / 50 / CELL_QUANTUM).max(1) * CELL_QUANTUM).min(MAX_CELL_PLAINTEXT)
        }
    }
}

/// Seal `au` for `link` in cells sized to its pace, and queue it. The cells' sequences and
/// bytes, or `None` if the queue had no room (nothing queued; the seal's sequence moved on,
/// and the far end will see the gap).
pub(super) fn queue(link: &mut Link, au: &[u8], pace: u32) -> Option<((u64, u64), usize)> {
    let first = link.seal.next_seq();
    let cells = link.seal.seal_cells_sized(au, cell_size(pace)).ok()?;
    let bytes: usize = cells.iter().map(Vec::len).sum();
    let last = link.seal.next_seq().saturating_sub(1);
    let pacing = &link.pacing;
    pacing.backlog.fetch_add(bytes, Ordering::Relaxed);
    let out = Outbound {
        slot: SCREEN,
        first,
        cells,
        generation: pacing.abandon.load(Ordering::Relaxed),
        share: pacing.shares[SCREEN].load(Ordering::Relaxed),
    };
    if link.cells.try_send(out).is_err() {
        pacing.backlog.fetch_sub(bytes, Ordering::Relaxed);
        return None;
    }
    link.waiting.push_back((last, Instant::now()));
    Some(((first, last), bytes))
}

impl<'s> Emit<FanSteer<'s>> for FanEmit<'_> {
    fn ready(&self) -> bool {
        self.ready
    }

    fn emit(&mut self, steer: &mut FanSteer<'s>, frame: Encoded, now: Instant) -> Option<usize> {
        steer.sent_to.clear();
        let began = Instant::now();
        let mut total = 0usize;
        for link in self.links.iter_mut() {
            let id = link.fan_id;
            if !steer.fan.route(id, frame.key) {
                continue;
            }
            if link.cells.capacity() == 0 {
                // Its queue is full: it fell behind. Never wait for it — it starts again
                // from a keyframe once what it had waiting is gone.
                link.tally.full += 1;
                link.abandon();
                steer.fan.abandoned(id, now);
                continue;
            }
            let mut copy = frame.stamped.clone();
            // A rung on trial is sent at the rung's rate; jointly, every counted copy at
            // the trial's (see `Fan::padding`).
            let trying = steer.fan.padding(id);
            if trying > 0 {
                let padded = trying as f32 / 8.0 * frame.stands_for.as_secs_f32();
                pad::pad(&mut copy, (padded as usize).min(MAX_MEDIA_MESSAGE / 4));
            }
            let pace = steer.fan.path_mut(id).map_or(0, |p| p.pace(now));
            let Some((seqs, bytes)) = queue(link, &copy, pace) else {
                link.tally.full += 1;
                link.abandon();
                steer.fan.abandoned(id, now);
                continue;
            };
            if let Some(path) = steer.fan.path_mut(id) {
                path.queued(
                    uplink::SCREEN,
                    seqs,
                    bytes as u32,
                    frame.opening,
                    Instant::now(),
                );
            }
            link.tally.copies += 1;
            link.tally.bytes += bytes as u64;
            steer.sent_to.push(id);
            total += bytes;
        }
        if steer.sent_to.is_empty() {
            return None;
        }
        if steer.sent_to.len() > 1 {
            self.spread.note(began.elapsed());
        }
        // (What one copy costs, for the encoder's account line.)
        Some(total / steer.sent_to.len())
    }
}
