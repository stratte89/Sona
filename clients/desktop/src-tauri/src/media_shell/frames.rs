//! Flow control for the frames on their way to the webview, and the size each one goes at.
//!
//! The webview acknowledges each frame once it has painted it ([`crate::call::cmd`]'s
//! `call_frame_ack`), which is the only signal available that it has actually consumed
//! one — Tauri's channel is fire-and-forget and its pending-payload map is unbounded.
//!
//! The same acknowledgements drive each peer track's [`Governor`]: how quickly they come
//! back, whether frames are being refused, and the room the page says the tile has decide
//! how wide the next frame is sent. A tile with little room is a thumbnail and takes the
//! road in [`small`] instead; the user's own previews are metered there too.
//!
//! Every decision is made by [`Frames`], which is given the time rather than reading it —
//! that is what the tests drive. The functions at the bottom are the one real instance,
//! fed the clock.

use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use super::display::{Change, Governor, BASE_W};
use super::stall::StallWatch;

pub(super) mod small;

pub(crate) use small::PREVIEW_W;
use small::{thumb_width, Grant, Lane, Preview, SMALLEST_W};

/// Frames allowed in flight *per track*. Two: one being painted, one already on its way,
/// which keeps the pipe busy without letting a backlog form. At 1080p this caps what the
/// delivery path can be holding at ~6 MB per track.
///
/// Per track, not per call, because camera and screen can both be live and a shared
/// budget would make each starve the other — two tracks against two credits is one each,
/// and a frame that loses the race is simply dropped.
const MAX_IN_FLIGHT: u32 = 2;
/// After this long an unacknowledged frame is written off. Acks can genuinely go missing —
/// a webview reload drops whatever it had in hand — and without this the counter would
/// never come back down and video would stop for the rest of the call.
const ACK_TIMEOUT: Duration = Duration::from_secs(1);

/// Credit slots, indexed by channel id: 1 and 2 the 1:1 peer's camera and screen, 3..=16 a
/// group call's members' streams (`call::group_streams`). Every other id shares slot 0 —
/// the user's own previews are metered on their own road ([`Frames::preview_reserve`]),
/// and an id the page made up has nothing to hold.
const TRACKS: usize = 17;
/// The peer streams that have a governor and a thumbnail lane: ids 1..=16. In a 1:1 call
/// only 1 and 2 ever carry frames; in a group call only 3..=16 do.
const PEERS: usize = 16;

/// Which road a peer frame just offered takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Route {
    /// The governor's: the stream is shown large.
    Governed,
    /// A thumbnail, at this width.
    Thumb(usize),
    /// A thumbnail whose next turn has not come: drop the frame.
    Skip,
}

/// Something worth a line in the log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Note {
    Governor(u8, Change),
    /// Track `.0` is now shown as a thumbnail at this width, or (`None`) large again.
    Thumb(u8, Option<usize>),
    /// The page has stopped taking anything (`true`), or taken something again.
    Deaf(bool),
}

/// The whole of the display path's bookkeeping, for every track.
#[derive(Debug)]
pub(super) struct Frames {
    in_flight: [u32; TRACKS],
    /// When the oldest unacknowledged send went, per track — or the last one came back.
    since: [Option<Instant>; TRACKS],
    /// One display governor per peer stream (ids 1..=16, see [`PEERS`]). Nothing else is
    /// governed — the self-view (101/102) never comes through here.
    governors: [Governor; PEERS],
    /// The thumbnail side of the same streams.
    lanes: [Lane; PEERS],
    /// The user's own previews: camera (101) and screen (102).
    previews: [Preview; 2],
    /// Whether the page has stopped taking frames altogether (see [`super::stall`]). One
    /// for the channel, not per track: a gap in the channel holds back both.
    stall: StallWatch,
    notes: Vec<Note>,
    rebind: bool,
}

fn slot(track: u8) -> usize {
    match track {
        1..=16 => track as usize,
        _ => 0,
    }
}

fn governed(track: u8) -> Option<usize> {
    match track {
        1..=16 => Some(track as usize - 1),
        _ => None,
    }
}

/// The group members' stream ids, `call::group_streams`'s 3..=16.
const GROUP_IDS: std::ops::RangeInclusive<u8> = 3..=16;

const IDLE_GOVERNOR: Governor = Governor::new();
const IDLE_LANE: Lane = Lane::new();

fn preview(track: u8) -> Option<usize> {
    match track {
        101 => Some(0),
        102 => Some(1),
        _ => None,
    }
}

impl Frames {
    pub(super) const fn new() -> Frames {
        Frames {
            in_flight: [0; TRACKS],
            since: [None; TRACKS],
            governors: [IDLE_GOVERNOR; PEERS],
            lanes: [IDLE_LANE; PEERS],
            previews: [Preview::new(), Preview::new()],
            stall: StallWatch::new(),
            notes: Vec::new(),
            rebind: false,
        }
    }

    /// Run `f` on `track`'s governor (if it has one), noting what it changed.
    fn govern<T>(
        &mut self,
        track: u8,
        f: impl FnOnce(&mut Governor) -> (T, Option<Change>),
    ) -> Option<T> {
        let i = governed(track)?;
        let (out, change) = f(&mut self.governors[i]);
        if let Some(change) = change {
            self.notes.push(Note::Governor(track, change));
        }
        Some(out)
    }

    /// A frame of `w`×`h` arrived for `track` — before it is known whether it goes.
    pub(super) fn offered(&mut self, now: Instant, track: u8, w: usize, h: usize) {
        self.govern(track, |g| (g.offered(now, w, h), None));
    }

    /// Which road the frame of `track` just offered takes.
    pub(super) fn route(&mut self, now: Instant, track: u8) -> Route {
        let Some(i) = governed(track) else {
            return Route::Governed;
        };
        // A page that has taken nothing for a while gets the smallest picture there is, at
        // the pace the credit allows it (one a second; see `reserve`), and nothing about it
        // is a governor's business. Healthy pages never come here.
        if self.stall.deaf() {
            return Route::Thumb(SMALLEST_W);
        }
        let thumb = thumb_width(self.lanes[i].thumb, self.governors[i].room());
        if let Some(shown) = self.lanes[i].routed(thumb) {
            self.notes.push(Note::Thumb(track, shown));
        }
        match thumb {
            None => Route::Governed,
            Some(w) if self.lanes[i].due(now) => Route::Thumb(w),
            Some(_) => Route::Skip,
        }
    }

    /// Claim a slot for one frame of `track` (`thumb`: a thumbnail's), or refuse. `false`
    /// = drop the frame.
    pub(super) fn reserve(&mut self, now: Instant, track: u8, thumb: bool) -> bool {
        let i = slot(track);
        // A page that is taking nothing is given one frame per track at a time, not two:
        // with the one-second write-off, a frame a second, until it takes one.
        let most = if self.stall.deaf() { 1 } else { MAX_IN_FLIGHT };
        if self.in_flight[i] >= most {
            let waited = self.since[i].map_or(Duration::MAX, |t| now.saturating_duration_since(t));
            if waited < ACK_TIMEOUT {
                // The webview is one thing: a frame it is too busy to take, on any
                // stream, counts against every stream's larger sizes. A frame of the sizes
                // they govern, that is, held up by others of those sizes — a thumbnail
                // (or the thumbnails still ahead of a stream just made large) is not
                // evidence about them. (A governor with no stream on it has nothing to
                // lower: a 1:1 call's two are exactly what they were.)
                let lane = governed(track).map(|l| &self.lanes[l]);
                if !thumb && !lane.is_some_and(Lane::only_thumbs_out) {
                    for t in 1..=PEERS as u8 {
                        self.govern(t, |g| ((), g.refused(now)));
                    }
                }
                return false;
            }
            // Stuck: the acks are not coming. Forget them and start again rather than
            // leave the tile frozen.
            self.in_flight[i] = 0;
            // Lost acknowledgements lower a raised size only when frames of the sizes it
            // governs went unanswered — not when everything written off was a thumbnail (a
            // stream made large while its thumbnails were stuck), the same exemption a
            // refusal has. A lane with no thumbnails in it is exactly what it always was.
            let only_thumbs = governed(track).is_some_and(|l| self.lanes[l].only_thumbs_out());
            let governed_lost = governed(track).is_none_or(|l| self.lanes[l].lost());
            if !only_thumbs && (!thumb || governed_lost) {
                self.govern(track, |g| ((), g.lost(now)));
            }
            self.written_off(now);
        }
        if self.in_flight[i] == 0 {
            self.since[i] = Some(now);
        }
        self.in_flight[i] += 1;
        true
    }

    /// Frames in flight were written off for want of acknowledgements. If they have stopped
    /// coming altogether, the channel itself may be what is stuck: the page gets a fresh
    /// one. And a page that has gone quiet is sent no more than a trickle meanwhile.
    fn written_off(&mut self, now: Instant) {
        let was_deaf = self.stall.deaf();
        if self.stall.written_off(now) {
            self.rebind = true;
        }
        if self.stall.deaf() && !was_deaf {
            self.notes.push(Note::Deaf(true));
        }
    }

    /// The page acknowledged something: it is taking frames.
    fn heard(&mut self) {
        if self.stall.deaf() {
            self.notes.push(Note::Deaf(false));
        }
        self.stall.acked();
    }

    /// How wide to send the frame of `track` just reserved for (`native` wide as it came).
    pub(super) fn width(&mut self, now: Instant, track: u8, native: usize) -> usize {
        self.govern(track, |g| g.width(now))
            .unwrap_or(native.min(BASE_W))
    }

    /// The reserved frame is being handed over at `width` (`thumb`: as a thumbnail).
    pub(super) fn sent(&mut self, now: Instant, track: u8, width: usize, thumb: bool) {
        if !thumb {
            self.govern(track, |g| (g.sent(now, width), None));
        }
        if let Some(l) = governed(track) {
            self.lanes[l].sent(now, thumb);
        }
    }

    /// A send that never happened: give the slot back.
    pub(super) fn release(&mut self, now: Instant, track: u8) {
        let i = slot(track);
        self.in_flight[i] = self.in_flight[i].saturating_sub(1);
        self.since[i] = Some(now);
    }

    /// The webview painted a frame of `track` (or discarded it) and is ready for another.
    /// `room` is the room the tile has, in device pixels, if the page said; `thumb`
    /// whether that tile is a thumbnail — absent is no.
    pub(super) fn acked(
        &mut self,
        now: Instant,
        track: u8,
        room: Option<(u32, u32)>,
        thumb: Option<bool>,
    ) {
        if let Some(p) = preview(track) {
            // The same channel, so the same evidence that the page is taking frames — and
            // a page that acknowledges previews is one whose previews can be written off
            // (see `preview_reserve`).
            self.previews[p].acked(room);
            self.heard();
            return;
        }
        if let Some(l) = governed(track) {
            self.lanes[l].thumb = thumb.unwrap_or(false);
        }
        self.release(now, track);
        self.heard();
        let thumb = governed(track).is_some_and(|l| self.lanes[l].acked());
        if thumb {
            // Quick, and about a picture a fraction of the size: nothing for the governor
            // to learn from it but where the tile is.
            if let Some(room) = room {
                self.govern(track, |g| (g.set_room(room), None));
            }
        } else {
            self.govern(track, |g| ((), g.acked(now, room)));
        }
    }

    /// The page says how much room `track`'s tile has now, and whether it is a thumbnail
    /// (absent is no; a preview has no use for it).
    pub(super) fn room(&mut self, track: u8, room: (u32, u32), thumb: Option<bool>) {
        if let Some(p) = preview(track) {
            self.previews[p].set_room(room);
            return;
        }
        if let Some(l) = governed(track) {
            self.lanes[l].thumb = thumb.unwrap_or(false);
        }
        self.govern(track, |g| (g.set_room(room), None));
    }

    /// The track stopped: whatever its governor learnt is about a picture that is gone.
    pub(super) fn off(&mut self, track: u8) {
        self.govern(track, |g| (g.reset(), None));
        if let Some(l) = governed(track) {
            self.lanes[l].reset();
        }
    }

    /// Forget everything outstanding — the webview just (re)bound its channel, so nothing
    /// sent before this point is ever going to be acknowledged.
    pub(super) fn reset(&mut self, now: Instant) {
        self.in_flight = [0; TRACKS];
        self.since = [Some(now); TRACKS];
        self.governors.iter_mut().for_each(Governor::reset);
        self.lanes.iter_mut().for_each(Lane::reset);
        self.previews.iter_mut().for_each(Preview::rebound);
        self.stall.rebound();
    }

    /// Claim the one slot for a preview of `track` (101/102), or refuse: `false` = skip it.
    ///
    /// A preview written off for want of its acknowledgement counts towards the stall watch
    /// like a peer frame: with only previews flowing (we share, the peer sends no video) a
    /// wedged channel would otherwise never be noticed. Only a page that has acknowledged a
    /// preview can have one written off, so a page that never does is never called stuck
    /// for it.
    pub(super) fn preview_reserve(&mut self, now: Instant, track: u8) -> bool {
        let Some(p) = preview(track) else {
            return true;
        };
        match self.previews[p].reserve(now, self.stall.deaf()) {
            Grant::Go => true,
            Grant::Skip => false,
            Grant::WrittenOff => {
                self.written_off(now);
                true
            }
        }
    }

    /// A reserved preview that was never sent.
    pub(super) fn preview_release(&mut self, track: u8) {
        if let Some(p) = preview(track) {
            self.previews[p].release();
        }
    }

    /// How wide the next preview of `track` goes, the frame being `native` (w, h).
    pub(super) fn preview_width(&self, track: u8, native: (usize, usize)) -> usize {
        preview(track).map_or(PREVIEW_W, |p| {
            self.previews[p].width(native, self.stall.deaf())
        })
    }

    /// A new call (not a resumed one): the previews start as they always did, at the old
    /// size and unmetered until this call's page shows it acknowledges them.
    pub(super) fn new_call(&mut self) {
        self.previews = [Preview::new(), Preview::new()];
    }

    /// A group call whose members' streams come through here is starting: the previews as
    /// for any new call, and nothing left over on the members' ids from the last one.
    pub(super) fn new_group_call(&mut self) {
        self.new_call();
        for id in GROUP_IDS {
            let (i, g) = (slot(id), id as usize - 1);
            self.in_flight[i] = 0;
            self.since[i] = None;
            self.governors[g].reset();
            self.lanes[g].reset();
        }
    }

    /// What happened worth a log line since last asked, and whether the page should be
    /// asked for a fresh channel.
    fn take(&mut self) -> (Vec<Note>, bool) {
        (
            std::mem::take(&mut self.notes),
            std::mem::take(&mut self.rebind),
        )
    }
}

// ── The real instance ───────────────────────────────────────────────────────────────

static FRAMES: Mutex<Frames> = Mutex::new(Frames::new());

/// Run `f` on the one instance at the current time, then say what it noted. A poisoned
/// lock is taken anyway: losing the bookkeeping to a panic elsewhere must not stop video.
fn with<T>(f: impl FnOnce(&mut Frames, Instant) -> T) -> T {
    let (out, (notes, rebind)) = {
        let mut frames = FRAMES.lock().unwrap_or_else(PoisonError::into_inner);
        let out = f(&mut frames, Instant::now());
        (out, frames.take())
    };
    notes.into_iter().for_each(log);
    if rebind {
        ask_rebind();
    }
    out
}

fn log(note: Note) {
    let what = |track: u8| match track {
        1 => "camera".to_string(),
        2 => "screen".to_string(),
        id => format!("stream {id}"),
    };
    match note {
        Note::Governor(track, Change::Raised(w)) => crate::diag!(
            "[video] peer {}: shown at {w} px wide (the page has been keeping up, and its \
             tile has the room)",
            what(track)
        ),
        Note::Governor(track, Change::Lowered { from, retry_in }) => crate::diag!(
            "[video] peer {}: back to {BASE_W} px from {from} (the page fell behind at the \
             larger size); not tried again for {} s",
            what(track),
            retry_in.as_secs()
        ),
        Note::Thumb(track, Some(w)) => crate::diag!(
            "[video] peer {}: in a small tile — sent at {w} px wide, ten frames a second",
            what(track)
        ),
        Note::Thumb(track, None) => crate::diag!(
            "[video] peer {}: shown large again — every frame, at the governed width",
            what(track)
        ),
        Note::Deaf(true) => crate::diag!(
            "[video] the page has taken no frame for two write-offs running: one small frame \
             a second per stream until it takes one (it is not there, or its channel is stuck)"
        ),
        Note::Deaf(false) => crate::diag!("[video] the page is taking frames again"),
    }
}

/// Tell the page to bind a fresh media channel — the same thing it does after a reload,
/// which lands in `call_media_channel` and [`reset`].
fn ask_rebind() {
    crate::diag!(
        "[video] the page has stopped taking frames while they keep coming: asking it to \
         rebind its media channel"
    );
    crate::state::eng().emit("call", serde_json::json!({ "kind": "media_rebind" }));
}

/// A frame of `w`×`h` arrived for `track` — before it is known whether it goes.
pub(super) fn offered(track: u8, w: usize, h: usize) {
    with(|f, now| f.offered(now, track, w, h))
}

/// Which road the frame of `track` just offered takes.
pub(super) fn route(track: u8) -> Route {
    with(|f, now| f.route(now, track))
}

/// Claim a slot for one frame of `track`, or refuse. `false` = drop the frame.
pub fn reserve(track: u8) -> bool {
    with(|f, now| f.reserve(now, track, false))
}

/// The same for a thumbnail's frame.
pub(super) fn reserve_thumb(track: u8) -> bool {
    with(|f, now| f.reserve(now, track, true))
}

/// How wide to send the frame of `track` just reserved for (`native` wide as it came).
pub(super) fn width(track: u8, native: usize) -> usize {
    with(|f, now| f.width(now, track, native))
}

/// The reserved frame is being handed over at `width`.
pub(super) fn sent(track: u8, width: usize) {
    with(|f, now| f.sent(now, track, width, false))
}

/// The reserved thumbnail is being handed over.
pub(super) fn sent_thumb(track: u8, width: usize) {
    with(|f, now| f.sent(now, track, width, true))
}

/// A send that never happened: give the slot back.
pub fn release(track: u8) {
    with(|f, now| f.release(now, track))
}

/// The webview painted a frame of `track` (or discarded it) and is ready for another.
/// `room` is the room the tile has, in device pixels, if the page said; `thumb` whether
/// the page shows it as a thumbnail.
pub fn acked(track: u8, room: Option<(u32, u32)>, thumb: Option<bool>) {
    with(|f, now| f.acked(now, track, room, thumb))
}

/// The page says how much room `track`'s tile has now, in device pixels, and whether it
/// is a thumbnail.
pub fn room(track: u8, room: (u32, u32), thumb: Option<bool>) {
    with(|f, _| f.room(track, room, thumb))
}

/// The track stopped: whatever its governor learnt is about a picture that is gone.
pub(super) fn off(track: u8) {
    with(|f, _| f.off(track))
}

/// Forget everything outstanding — the webview just (re)bound its channel, so nothing sent
/// before this point is ever going to be acknowledged.
pub fn reset() {
    with(|f, now| f.reset(now))
}

/// Claim the one slot for a preview of `track`, or refuse: `false` = skip this one.
pub(super) fn preview_reserve(track: u8) -> bool {
    with(|f, now| f.preview_reserve(now, track))
}

/// A reserved preview that was never sent.
pub(super) fn preview_release(track: u8) {
    with(|f, _| f.preview_release(track))
}

/// How wide the next preview of `track` goes, the frame being `native` (w, h).
pub(super) fn preview_width(track: u8, native: (usize, usize)) -> usize {
    with(|f, _| f.preview_width(track, native))
}

/// A new call is starting (not a resumed one).
pub fn new_call() {
    with(|f, _| f.new_call())
}

/// A group call whose members' streams come to the page is starting.
pub fn new_group_call() {
    with(|f, _| f.new_group_call())
}

#[cfg(test)]
mod preview_tests;
#[cfg(test)]
mod tests;
