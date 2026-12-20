//! The two small kinds of picture on the display path: a peer's stream in a tile with no
//! room for a large one, and the user's own previews.
//!
//! **Thumbnails.** With both people sharing, the stage shows one stream large and the
//! rest as tiles beside it — and every one of those used to be sent to the webview at
//! 1280 wide and the full frame rate, because the display path's cap is a floor
//! ([`super::super::display`]). A 300-pixel tile was costing the page as much as the
//! stream being watched. So a peer track the page says is a thumbnail (a tile in the
//! strip, a stream parked off screen, the one in the corner bubble) is sent at the
//! smallest of [`THUMB_WIDTHS`] that covers its tile, at most ten frames a second. Only
//! the display path drops anything: the stream is still decoded in full and acknowledged
//! to the far end as before, so the far end's steering does not move, and the frame after
//! the viewer makes it the large one is full size.
//!
//! The page says so, in so many words (`thumb`); it is never inferred from the tile's
//! size. It was, at first, from 640 device pixels down — and a share being *watched* in a
//! narrow window, or on a small phone, is that small too: it would have been cut to ten
//! frames a second, where the tile's size alone has never cost it a frame. Without the
//! page's word — a page from before thumbnails, or one that left it out — every stream is
//! large, whatever its room.
//!
//! A thumbnail's frames are kept away from the governor of the larger sizes, in both
//! directions. Its acknowledgements are quick (the frames are small) and must not count
//! as the page showing it can take more — that would raise the next stream to be made
//! large on evidence from pictures a twentieth its size. And a thumbnail refused, or
//! written off, says nothing about whether the stream being watched can stay as it is:
//! the "one webview, so a refusal counts against every track" rule is for frames of the
//! sizes it governs. What a thumbnail does still do is count towards the stall watch —
//! a page that takes nothing at all is stuck whatever size the frames are, and with the
//! stage collapsed to the corner bubble thumbnails may be all that is flowing.
//!
//! **Previews.** The user's own camera and screen, mirrored to the page as they are
//! captured. They were a fixed 480 wide, nearest-neighbour, never acknowledged; with a
//! preview able to be the large tile, they are sized by the room the page reports, and —
//! once the page has shown it acknowledges them — one at a time.
//!
//! Pure: every method takes `now`.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// The widths a thumbnail's frames go at: the smallest that is at least the tile's, and
/// the widest of them for a tile wider still (a large corner bubble on a dense screen).
const THUMB_WIDTHS: [usize; 3] = [320, 480, 640];
/// The smallest picture sent anywhere: what a page that has taken nothing for a while gets.
pub(super) const SMALLEST_W: usize = THUMB_WIDTHS[0];
/// One thumbnail frame per this long: ten a second.
pub(super) const THUMB_EVERY: Duration = Duration::from_millis(100);
/// A frame this close to its turn takes it. Frames arrive with jitter, and a 30 fps
/// stream's third frame lands a hair either side of the 100 ms mark; without this, half
/// of them would wait for the fourth. Turns are counted from the schedule, not from when
/// a frame went, so this cannot add up to more than ten a second.
const THUMB_SLACK: Duration = Duration::from_millis(10);
/// Send records kept for matching acknowledgements: the same as a governor keeps.
const SENDS_KEPT: usize = 8;

/// The width a thumbnail of a tile with `room` goes at — `None` unless the page said the
/// tile is a thumbnail (`thumb`).
pub(super) fn thumb_width(thumb: bool, room: Option<(u32, u32)>) -> Option<usize> {
    if !thumb {
        return None;
    }
    let rw = room.map_or(0, |(rw, _)| rw as usize);
    let widest = THUMB_WIDTHS[THUMB_WIDTHS.len() - 1];
    Some(
        THUMB_WIDTHS
            .into_iter()
            .find(|&w| w >= rw)
            .unwrap_or(widest),
    )
}

/// The thumbnail side of one peer track.
#[derive(Debug)]
pub(super) struct Lane {
    /// The page's word that this stream's tile is a thumbnail, as it last said it. Off
    /// until it does, and whenever the track stops (its tile goes with it).
    pub(super) thumb: bool,
    /// When the next thumbnail frame is due; `None` = now.
    next: Option<Instant>,
    /// Frames in flight, oldest first: `true` = a thumbnail, `false` = one the governor
    /// sent. Acknowledgements come back in order, which is how each is matched.
    sends: VecDeque<bool>,
    /// The thumbnail width the last frame was routed at (`None` = large), for the log.
    shown: Option<usize>,
}

impl Lane {
    pub(super) const fn new() -> Lane {
        Lane {
            thumb: false,
            next: None,
            sends: VecDeque::new(),
            shown: None,
        }
    }

    /// Whether a thumbnail frame may go at `now`.
    pub(super) fn due(&self, now: Instant) -> bool {
        self.next.is_none_or(|t| now + THUMB_SLACK >= t)
    }

    /// Note which way the latest frame was routed. `Some` when that changed.
    pub(super) fn routed(&mut self, thumb: Option<usize>) -> Option<Option<usize>> {
        (self.shown != thumb).then(|| {
            self.shown = thumb;
            thumb
        })
    }

    /// A frame went to the page at `now`: a thumbnail or one of the governor's.
    pub(super) fn sent(&mut self, now: Instant, thumb: bool) {
        if thumb {
            self.next = Some(match self.next {
                // On schedule (or a little early): the turn after this one.
                Some(t) if t + THUMB_EVERY > now => t + THUMB_EVERY,
                // A gap — the stream paused, or was large until now: start again.
                _ => now + THUMB_EVERY,
            });
        }
        if self.sends.len() == SENDS_KEPT {
            self.sends.pop_front();
        }
        self.sends.push_back(thumb);
    }

    /// An acknowledgement arrived: whether the frame it is for was a thumbnail. One with
    /// no send behind it (a stray, from before a reset) is the governor's, which is what
    /// every acknowledgement was before there were thumbnails.
    pub(super) fn acked(&mut self) -> bool {
        self.sends.pop_front().unwrap_or(false)
    }

    /// Whether everything in flight is a thumbnail (and something is).
    pub(super) fn only_thumbs_out(&self) -> bool {
        !self.sends.is_empty() && self.sends.iter().all(|&t| t)
    }

    /// The frames in flight were written off. Whether any of them were the governor's.
    pub(super) fn lost(&mut self) -> bool {
        let governed = self.sends.iter().any(|&t| !t);
        self.sends.clear();
        governed
    }

    pub(super) fn reset(&mut self) {
        *self = Lane::new();
    }
}

/// The width a preview goes at before the page has said how much room it has: what it
/// always was. Also the widest that is still shrunk the old, cheap way (whole-factor
/// decimation); anything wider is scaled properly, off the encode task.
pub(crate) const PREVIEW_W: usize = 480;
/// The narrowest and widest a preview is ever sent at, whatever the page says. Not past
/// the old 480 on Android, for the reason a peer's stream is never raised there
/// (`display::CAN_RAISE`): a phone's tile rarely has the pixels, its WebView's delivery path
/// has not been measured, and the cost is battery and heat as much as frames — a portrait
/// camera focused on a dense phone would otherwise go at four times the old size.
const PREVIEW_MIN_W: usize = 160;
const PREVIEW_MAX_W: usize = if cfg!(target_os = "android") {
    PREVIEW_W
} else {
    1280
};
/// After this long an unacknowledged preview is written off and the next one goes: the
/// same allowance as a peer frame's (a reloading page drops whatever it had in hand).
const PREVIEW_ACK_TIMEOUT: Duration = Duration::from_secs(1);

/// A preview's turn: go, go after writing off the last one (its acknowledgement never came),
/// or skip.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Grant {
    Go,
    WrittenOff,
    Skip,
}

/// One of the user's own previews (camera, screen).
///
/// Sized by its room and nothing else: the page's `thumb` means nothing here. A preview is
/// ten frames a second whatever its tile — it is how the user checks what they are
/// sending, not the stream being sent — so there is no slower road to put it on, and its
/// width already follows the room.
#[derive(Debug)]
pub(super) struct Preview {
    /// The page has acknowledged a preview this call. Until it has, it is a page that does
    /// not (one from before previews were acknowledged), and they go as they always did:
    /// unmetered. Holding them for acknowledgements that never come would freeze the
    /// user's own picture at its first frame.
    answers: bool,
    /// When the preview not yet acknowledged went.
    out: Option<Instant>,
    /// When the last preview went, acknowledged or not.
    last: Option<Instant>,
    /// The room its tile has, in device pixels, as the page last said.
    room: Option<(u32, u32)>,
}

impl Preview {
    pub(super) const fn new() -> Preview {
        Preview {
            answers: false,
            out: None,
            last: None,
            room: None,
        }
    }

    /// How wide the next preview of a `native` (w, h) frame goes: what its tile can show
    /// of it — the room's width, or its height at the frame's shape, whichever is less (a
    /// portrait share in a landscape tile is as wide as the tile is *tall* allows), as the
    /// governor sizes a peer's stream. The smallest there is to a page taking nothing.
    pub(super) fn width(&self, (nw, nh): (usize, usize), deaf: bool) -> usize {
        if deaf {
            return PREVIEW_MIN_W;
        }
        let Some((rw, rh)) = self.room else {
            return PREVIEW_W.min(PREVIEW_MAX_W);
        };
        let need = match nh {
            0 => rw as usize,
            _ => (rw as usize).min(rh as usize * nw / nh),
        };
        need.clamp(PREVIEW_MIN_W, PREVIEW_MAX_W)
    }

    /// Claim the one slot for a preview, or refuse (skip this one: the next is offered a
    /// tenth of a second later; nothing queues). `deaf`: the page has taken nothing for a
    /// while — one a second, whether or not it ever acknowledged a preview.
    pub(super) fn reserve(&mut self, now: Instant, deaf: bool) -> Grant {
        let since = |t: Instant| now.saturating_duration_since(t);
        if deaf && self.last.is_some_and(|t| since(t) < PREVIEW_ACK_TIMEOUT) {
            return Grant::Skip;
        }
        let grant = if !self.answers {
            Grant::Go
        } else {
            match self.out {
                Some(t) if since(t) < PREVIEW_ACK_TIMEOUT => return Grant::Skip,
                Some(_) => Grant::WrittenOff,
                None => Grant::Go,
            }
        };
        if self.answers {
            self.out = Some(now);
        }
        self.last = Some(now);
        grant
    }

    /// A reserved preview that was never sent.
    pub(super) fn release(&mut self) {
        self.out = None;
    }

    /// The page painted (or dropped) a preview, and says how much room its tile has.
    pub(super) fn acked(&mut self, room: Option<(u32, u32)>) {
        self.answers = true;
        self.out = None;
        if room.is_some() {
            self.room = room;
        }
    }

    pub(super) fn set_room(&mut self, room: (u32, u32)) {
        self.room = Some(room);
    }

    /// The page bound a fresh channel: nothing sent before it is coming back.
    pub(super) fn rebound(&mut self) {
        self.out = None;
    }
}
