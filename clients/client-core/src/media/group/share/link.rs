//! One capable pair leg as our share's encoder sees it: its send queue and pacer, what its
//! far end reports, its screen track's seal, its `Path` between shares — and what the
//! session loop reads back of it (what it is served, whether the share's sound goes to it).

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use tokio::sync::mpsc;

use crate::groupshare::api::Layer;
use crate::media::send::{Outbound, Pacing, Released};
use crate::media::uplink::Path;
use crate::media::{Feedback, TrackSeal};

/// Session loop → encode task.
pub(in crate::media::group) enum LinkMsg {
    /// A leg became able to carry the share (its peer is capable and in the room, the relay
    /// takes video).
    Add(Box<Link>),
    /// That leg ended (or stopped being able to).
    Remove { leg: u64 },
    /// What the viewer on `fan_id` asks for now (`want`, applied in sequence order).
    Asked { fan_id: u32, layer: Layer },
    /// The viewer on `fan_id` lost its place in the full stream (`keyframe_req`).
    KeyReq { fan_id: u32 },
}

/// What the session loop reads of a link, written by the encode task.
#[derive(Default)]
pub(in crate::media::group) struct LinkShared {
    /// The share's own sound goes to this viewer (`Fan::sound`, and our switch).
    pub(in crate::media::group) sound: AtomicBool,
    /// What it is served of our share (`Fan::serving`): `serving` tells it. `None` while
    /// nothing is shared.
    pub(in crate::media::group) serving: Mutex<Option<(Layer, bool)>>,
}

impl LinkShared {
    pub(in crate::media::group) fn serving(&self) -> Option<(Layer, bool)> {
        *self.serving.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub(super) fn set(&self, serving: Option<(Layer, bool)>, sound: bool) {
        *self.serving.lock().unwrap_or_else(|p| p.into_inner()) = serving;
        self.sound.store(sound, Ordering::Relaxed);
    }
}

/// See the module docs.
pub(in crate::media::group) struct Link {
    pub(in crate::media::group) leg: u64,
    /// The member's id in the Fan: stable for the member's device for the whole call, so
    /// a leg that drops and comes back is the same viewer.
    pub(in crate::media::group) fan_id: u32,
    pub(in crate::media::group) peer_key: String,
    pub(in crate::media::group) pacing: Arc<Pacing>,
    pub(in crate::media::group) cells: mpsc::Sender<Outbound>,
    pub(in crate::media::group) released: mpsc::UnboundedReceiver<Released>,
    pub(in crate::media::group) feedback: Arc<Mutex<Feedback>>,
    /// The pair's screen track: the full stream and thumbnails both, one at a time.
    pub(in crate::media::group) seal: TrackSeal,
    pub(in crate::media::group) shared: Arc<LinkShared>,
    /// What its viewer asked for, as last applied.
    pub(in crate::media::group) asked: Layer,
    /// Its `Path` while no share runs (a share's Fan holds it meanwhile).
    pub(super) path: Option<Path>,
    /// Each frame handed to its pacer and not yet out: its last cell, and when.
    pub(super) waiting: VecDeque<(u64, Instant)>,
    /// Its account since the last line: copies of the full stream, thumbnails, bytes,
    /// copies thrown away (abandoned), copies not queued (the queue was full).
    pub(super) tally: Tally,
    /// Its `Path` held at the last look; when its holds began since the last account
    /// line, ms since the share began (the pairs' holds on one uplink queue should begin
    /// within 500 ms of each other; the log shows whether they do).
    pub(super) held: bool,
    pub(super) holds: Vec<u32>,
}

#[derive(Default, Clone, Copy)]
pub(super) struct Tally {
    pub(super) copies: u32,
    pub(super) thumbs: u32,
    pub(super) bytes: u64,
    pub(super) abandoned: u32,
    pub(super) full: u32,
}

impl Link {
    #[allow(clippy::too_many_arguments)] // one of each, as the session loop has them
    pub(in crate::media::group) fn new(
        leg: u64,
        fan_id: u32,
        peer_key: String,
        pacing: Arc<Pacing>,
        cells: mpsc::Sender<Outbound>,
        released: mpsc::UnboundedReceiver<Released>,
        feedback: Arc<Mutex<Feedback>>,
        seal: TrackSeal,
        shared: Arc<LinkShared>,
        asked: Layer,
    ) -> Link {
        Link {
            leg,
            fan_id,
            peer_key,
            pacing,
            cells,
            released,
            feedback,
            seal,
            shared,
            asked,
            path: Some(Path::new()),
            waiting: VecDeque::new(),
            tally: Tally::default(),
            held: false,
            holds: Vec::new(),
        }
    }

    /// Bytes waiting in its pacer.
    pub(super) fn backlog(&self) -> usize {
        self.pacing.backlog.load(Ordering::Relaxed)
    }

    /// The share of the last half second its pacer waited on the transport (0 with
    /// nothing waiting: a figure from the last busy stretch says nothing now).
    pub(super) fn blocked(&self) -> f32 {
        match self.backlog() {
            0 => 0.0,
            _ => self.pacing.blocked.load(Ordering::Relaxed) as f32 / 1000.0,
        }
    }

    /// When the oldest frame still waiting in its pacer was queued.
    pub(super) fn oldest(&mut self) -> Option<Instant> {
        if self.backlog() == 0 {
            // (Frames dropped by the pacer unsent — abandoned, or of a share that is over —
            // are never released: nothing waits once the backlog is empty.)
            self.waiting.clear();
        }
        self.waiting.front().map(|(_, at)| *at)
    }

    /// Throw away everything waiting for it (its pacer drops what it holds as it reaches
    /// it): the copy fell too far behind, or its queue was full.
    pub(super) fn abandon(&mut self) {
        self.pacing.abandon.fetch_add(1, Ordering::Relaxed);
        self.waiting.clear();
        self.tally.abandoned += 1;
    }

    /// It was thrown away and its pacer has not got that far yet: it is still writing
    /// what came before (a transport that holds little unsent makes a write wait on the
    /// link), and what was thrown away is still in its backlog. Throwing it away again
    /// would be the same event, once a tick until the pacer is through it.
    pub(super) fn abandon_pending(&self) -> bool {
        self.backlog() > 0
            && self.pacing.taken.load(Ordering::Relaxed)
                != self.pacing.abandon.load(Ordering::Relaxed)
    }

    /// What its far end has said since the last look, and what its pacer let go, into
    /// `path`. `adaptive`: our video is steered at all (see `MediaToggles`); `steering`:
    /// it was at the last look. Returns whether the far end has yet to say whether it
    /// reports (an unsteered share waits a moment for that before its first frame).
    pub(super) fn drain(
        &mut self,
        path: &mut Path,
        adaptive: bool,
        steering: bool,
        now: Instant,
    ) -> bool {
        let undecided = match self.feedback.lock() {
            Ok(mut fb) => {
                if !adaptive {
                    fb.peer_reports = false;
                    fb.unanswered = false;
                    fb.rtt = None;
                    fb.reports.clear();
                    if steering {
                        path.unsteer();
                    }
                }
                if fb.peer_reports {
                    path.peer_reports(fb.rtt.take());
                }
                if std::mem::take(&mut fb.voice_restarted) {
                    path.voice_restarted(now);
                }
                for (report, at) in fb.reports.drain(..) {
                    path.report(&report, at);
                }
                !fb.unanswered && !fb.peer_reports && adaptive
            }
            Err(_) => false,
        };
        while let Ok((slot, seq, at)) = self.released.try_recv() {
            path.released(slot, seq, at);
            while self.waiting.front().is_some_and(|(last, _)| *last <= seq) {
                self.waiting.pop_front();
            }
        }
        undecided
    }
}
