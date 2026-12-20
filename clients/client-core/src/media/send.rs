//! The reliable-send task: everything of one pair's call that must arrive intact (video
//! cells, control cells) goes out from here and nowhere else.
//!
//! This is the one structural rule that keeps a screen share from wrecking the call. A
//! reliable send waits — for congestion control, for a retransmit, for a free QUIC
//! stream — and while the session loop was the thing doing that waiting, it was
//! simultaneously failing to capture voice, send voice, and decode the peer's voice,
//! because a `select!` arm parked in an `await` blocks every other arm. Voice, screen
//! audio and video all went choppy together the moment anyone shared a screen, and no
//! amount of making the *encoder* faster could fix it: the stall was on the wire, not in
//! the codec. Here, that wait costs only video.
//!
//! Control cells are polled ahead of video (`biased`): a keyframe request the peer is
//! waiting on must not sit behind a queued frame, and it is 1 KB against tens.
//!
//! One per pair: it paces that pair's own queue by [`Pacing`], which the encoder side
//! (deciding, with the pair's [`uplink::Path`]) writes and this task reads.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::Arc;

use super::uplink;
use crate::callmedia::CellSender;

/// One encoded frame on its way to the wire.
pub(crate) struct Outbound {
    /// Which video track ([`super::peer_slot`]).
    pub(crate) slot: usize,
    /// Sequence of its first cell; the rest follow consecutively.
    pub(crate) first: u64,
    pub(crate) cells: Vec<Vec<u8>>,
    /// [`Pacing::abandon`] as it stood when this was queued.
    pub(crate) generation: u32,
    /// [`Pacing::shares`] for its track, likewise.
    pub(crate) share: u32,
}

/// What the encode task (which decides) and the send task (which paces) share.
#[derive(Default)]
pub(crate) struct Pacing {
    /// Bits per second video may leave at; 0 = no pacing.
    pub(crate) pace: AtomicU32,
    /// No new frame may be started (a queue is draining).
    pub(crate) hold: AtomicBool,
    /// Bytes of video handed to the send task and not yet on the wire.
    pub(crate) backlog: AtomicUsize,
    /// Share of the last half second the send task spent waiting for the transport to
    /// take a cell, in thousandths.
    pub(crate) blocked: AtomicU32,
    /// The relay keeps reliable groups in order, so a frame may be split across them.
    pub(crate) split: AtomicBool,
    /// Bumped to throw away everything queued so far (see
    /// [`uplink::Path::should_abandon`]): a frame carries the value it was queued under
    /// and is dropped, wherever it has got to, once this has moved on.
    pub(crate) abandon: AtomicU32,
    /// Per video track, bumped when the track is switched off: what is still queued
    /// for it belongs to a share that is over. Sent anyway, it would arrive behind the
    /// track-off, find a decoder that has been reset, and draw a keyframe request —
    /// which the next share on this call would then pay for with a second keyframe.
    pub(crate) shares: [AtomicU32; 2],
    /// How much video the transport may hold that it has not yet put on the wire, as
    /// time at the pace, ms ([`UNSENT_MIN`]..=[`UNSENT_MAX`] bytes); 0: as much as it
    /// takes. Set for a group call's pairs: when the sharer's uplink falls, what each of
    /// its pacers had already handed to a WebSocket leg — a kernel buffer that takes
    /// megabytes — was in front of that pair's voice until it had left, seconds at the
    /// rate the link was left with. Bounded, it waits here instead, where a hold can keep
    /// it and an abandon throw it away. See `CellSender::bound_unsent`.
    pub(crate) unsent_ms: AtomicU32,
    /// [`Pacing::abandon`] as it stood for the frame the send task took last. Behind
    /// `abandon` while what was thrown away is still queued (or still being written).
    pub(crate) taken: AtomicU32,
}

/// What a bounded transport may hold unsent ([`Pacing::unsent_ms`]): never less than this
/// (a few packets; under it a slow pace would stall on every cell), and never more than two
/// of the largest cells — what it holds when the link falls is in front of the voice at the
/// rate the link is left with, and at a high pace forty milliseconds of it is a lot.
pub(crate) const UNSENT_MIN: u32 = 4 * 1024;
pub(crate) const UNSENT_MAX: u32 = 2 * super::MAX_WIRE_CELL as u32;

/// [`Pacing::unsent_ms`] at `pace` bits a second, in bytes; `None` for no bound (not set,
/// or nothing paced).
fn unsent_bound(pacing: &Pacing) -> Option<u32> {
    let ms = pacing.unsent_ms.load(Ordering::Relaxed);
    let pace = pacing.pace.load(Ordering::Relaxed);
    if ms == 0 || pace == 0 {
        return None;
    }
    let bytes = u64::from(pace) * u64::from(ms) / 8_000;
    Some(bytes.clamp(u64::from(UNSENT_MIN), u64::from(UNSENT_MAX)) as u32)
}

/// Each cell as it goes onto the wire: `(track, sequence, when)`. The controller times
/// frames from when they actually left, not from when they were queued.
pub(crate) type Released = (usize, u64, std::time::Instant);

/// The task itself: control groups from `ctrl_rx` ahead of everything, frames from
/// `cells_rx` cell by cell at the pace [`Pacing`] allows, each cell's departure to
/// `out_tx`. Ends on `stop`, when the transport refuses a cell, or when both queues'
/// senders are gone.
pub(crate) async fn run(
    cells: CellSender,
    mut stop: tokio::sync::watch::Receiver<bool>,
    pacing: Arc<Pacing>,
    mut ctrl_rx: tokio::sync::mpsc::UnboundedReceiver<Vec<Vec<u8>>>,
    mut cells_rx: tokio::sync::mpsc::Receiver<Outbound>,
    out_tx: tokio::sync::mpsc::UnboundedSender<Released>,
) {
    let mut pacer = uplink::Pacer::new(std::time::Instant::now());
    // Time spent inside transport sends since `since`.
    let mut blocked = (std::time::Instant::now(), std::time::Duration::ZERO);
    // The transport has been told a bound: from then on it is told each time, also that
    // there is none (nothing paced).
    let mut bounded = false;
    'send: loop {
        tokio::select! {
            biased;
            _ = stop.changed() => break,
            Some(group) = ctrl_rx.recv() => {
                if cells.send_cells(group).await.is_err() {
                    break;
                }
            }
            Some(out) = cells_rx.recv() => {
                pacing.taken.store(out.generation, Ordering::Relaxed);
                // What the transport refused a while ago says nothing about
                // what it will take now: a figure left over from the last busy
                // stretch is not carried into this one.
                if blocked.0.elapsed() >= std::time::Duration::from_secs(1) {
                    blocked = (std::time::Instant::now(), std::time::Duration::ZERO);
                    pacing.blocked.store(0, Ordering::Relaxed);
                }
                // A hold applies between frames, never inside one: a frame
                // that has begun is finished, or the part that did leave could
                // never be shown — or, on a transport that delivers frames
                // whole, even acknowledged.
                while pacing.hold.load(Ordering::Relaxed) {
                    tokio::select! {
                        biased;
                        _ = stop.changed() => break 'send,
                        Some(group) = ctrl_rx.recv() => {
                            if cells.send_cells(group).await.is_err() {
                                break 'send;
                            }
                        }
                        _ = tokio::time::sleep(std::time::Duration::from_millis(5)) => {}
                    }
                }
                let mut group = cells.group(pacing.split.load(Ordering::Relaxed));
                let mut left: usize = out.cells.iter().map(Vec::len).sum();
                for (i, cell) in out.cells.into_iter().enumerate() {
                    // Abandoned since it was queued, or its track switched off:
                    // the rest of it is not sent. What already left is a frame
                    // the far end will never complete, and it knows that from
                    // the gap in the sequence.
                    if pacing.abandon.load(Ordering::Relaxed) != out.generation
                        || pacing.shares[out.slot].load(Ordering::Relaxed) != out.share
                    {
                        pacing.backlog.fetch_sub(left, Ordering::Relaxed);
                        break;
                    }
                    // One cell, at the moment the pace allows it. Written all
                    // at once a frame would sit in a buffer between here and
                    // the far end as one block, and every voice frame due while
                    // it drained would be behind the whole of it. This way what
                    // waits, waits here — and control cells, which are polled
                    // in the gaps, never wait behind a frame they are not part
                    // of.
                    let len = cell.len();
                    let due = pacer.book(
                        len,
                        pacing.pace.load(Ordering::Relaxed),
                        std::time::Instant::now(),
                    );
                    while std::time::Instant::now() < due {
                        tokio::select! {
                            biased;
                            _ = stop.changed() => break 'send,
                            Some(group) = ctrl_rx.recv() => {
                                if cells.send_cells(group).await.is_err() {
                                    break 'send;
                                }
                            }
                            _ = tokio::time::sleep_until(due.into()) => {}
                        }
                    }
                    let bound = unsent_bound(&pacing);
                    if bound.is_some() || bounded {
                        bounded = true;
                        cells.bound_unsent(bound);
                    }
                    let began = std::time::Instant::now();
                    if group.cell(cell).await.is_err() {
                        break 'send; // connection gone; the session loop sees it too
                    }
                    let done = std::time::Instant::now();
                    blocked.1 += done.duration_since(began);
                    let window = done.duration_since(blocked.0);
                    if window >= std::time::Duration::from_millis(500) {
                        let share = blocked.1.as_secs_f32() / window.as_secs_f32();
                        pacing
                            .blocked
                            .store((share.min(1.0) * 1000.0) as u32, Ordering::Relaxed);
                        blocked = (done, std::time::Duration::ZERO);
                    }
                    pacing.backlog.fetch_sub(len, Ordering::Relaxed);
                    left -= len;
                    let _ = out_tx.send((out.slot, out.first + i as u64, done));
                }
                group.finish();
            }
            else => break,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bound(ms: u32, pace: u32) -> Option<u32> {
        let pacing = Pacing::default();
        pacing.unsent_ms.store(ms, Ordering::Relaxed);
        pacing.pace.store(pace, Ordering::Relaxed);
        unsent_bound(&pacing)
    }

    /// A 1:1 pair never sets the bound, and an unpaced pair has none: their transports
    /// are left as they always were.
    #[test]
    fn only_a_set_bound_on_a_paced_pair_bounds_anything() {
        assert_eq!(bound(0, 2_400_000), None);
        assert_eq!(bound(40, 0), None);
    }

    /// Time at the pace, within its floor and ceiling.
    #[test]
    fn the_bound_is_time_at_the_pace() {
        assert_eq!(bound(40, 2_400_000), Some(12_000));
        assert_eq!(bound(40, 56_000), Some(UNSENT_MIN));
        assert_eq!(bound(40, 50_000_000), Some(UNSENT_MAX));
    }
}
