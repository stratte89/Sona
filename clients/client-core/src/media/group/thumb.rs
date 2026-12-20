//! The thumbnail layer, T: what every member watching a
//! share as a thumbnail is sent of it.
//!
//! * **Small**: 480 px on its longer side, aspect kept, even dimensions ([`thumb_width`]).
//!   (Not 480 *wide*: for a portrait screen that would be a picture twice the size of a
//!   landscape one's for the same tile, so it is the longer side — the way the capture is
//!   asked for the full stream's size.)
//! * **About one a second, every one a keyframe** that decodes alone: a slow viewer simply
//!   gets fewer, with no resynchronisation to do; a new viewer has a picture from its first.
//!   So one T frame is made at most every [`THUMB_FRESH`] and the one in hand goes to every
//!   viewer due one meanwhile — sent at different moments (the Fan spreads them over the
//!   second, `media::fan::Fan::thumb_due`), sealed per pair, the same picture.
//! * **Software always** (OpenH264, [`SoftThumb`]), never a platform's hardware encoder: at
//!   this size it costs about a hundredth of the full stream's encode, and a second
//!   hardware session is what some drivers refuse. Opened, driven and destroyed on a codec
//!   thread of its own, like every codec in a call (`media::offload`: an encode holds the
//!   thread it runs on for milliseconds; [`offload::Owned`] sees it destroyed where it lived).
//! * **About [`THUMB_BITRATE`]**: [`THUMB_TARGET`] a frame, never over [`THUMB_CAP`] (120
//!   kbit/s at one a second) — held by the quantiser, frame by frame (`soft`), since the
//!   encoder's rate control does not hold a keyframe-only stream to anything — and a
//!   picture too busy to fit even at the coarsest is made a third smaller.
//!
//! The scaler is handed in (the engine gives it `media::scale::scale_i420`), and so is the
//! encoder ([`ThumbEncode`]), so that what is made when is tested without either.
//!
//! Who is sent a T frame, when, and how often while the sharer's uplink queues — that is
//! the Fan's (`media::fan`, its `thumbs` part): it knows each viewer's layer, gate and link.

use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::media::offload::{Offload, Owned};
use crate::media::video;

/// The longer side of a T frame, px.
pub const THUMB_SIDE: usize = 480;
/// What its encoder aims at, bits per second at one frame a second (each frame a keyframe:
/// the rate control spends it on one picture).
pub const THUMB_BITRATE: u32 = 80_000;
pub const THUMB_FPS: f32 = 1.0;
/// A T frame in hand is sent to whoever is due one for this long; after that, the next
/// viewer due one gets a new picture.
pub const THUMB_FRESH: Duration = Duration::from_millis(900);
/// A picture is never made smaller than twice this wide to fit [`THUMB_CAP`].
const THUMB_SHRUNK: usize = 120;
/// An encoder that would not open is not asked again for this long.
const RETRY_OPEN: Duration = Duration::from_secs(5);

/// What a T frame is encoded with.
pub trait ThumbEncode: Send + 'static {
    /// Encode `frame` as a keyframe that decodes on its own (an IDR with its parameter
    /// sets). Empty is "nothing this time", not an error.
    fn encode_key(&mut self, frame: &video::Frame) -> Result<Vec<u8>, String>;
}

/// Makes the T encoder, on the codec thread. `None`: there is none to be had.
pub type ThumbFactory = Arc<dyn Fn() -> Option<Box<dyn ThumbEncode>> + Send + Sync>;
/// Scales a frame down to at most this many pixels wide, aspect kept, even dimensions —
/// the frame itself if it is no wider (`media::scale::scale_i420`'s contract).
pub type Scaler = Arc<dyn Fn(video::Frame, usize) -> video::Frame + Send + Sync>;

/// The width to ask the scaler for so that a `w`×`h` picture's longer side is at most
/// [`THUMB_SIDE`] (even; never under 16, the least a frame may be).
pub fn thumb_width(w: usize, h: usize) -> usize {
    if w >= h {
        THUMB_SIDE
    } else {
        ((THUMB_SIDE * w / h.max(1)) & !1).max(16)
    }
}

/// One T frame: an Annex-B access unit that decodes alone.
#[derive(Clone, Debug)]
pub struct Thumb {
    pub made: Instant,
    pub au: Arc<Vec<u8>>,
    pub width: usize,
    pub height: usize,
}

/// The thumbnail layer's encoder for one share. See the module docs.
pub struct ThumbMaker {
    codec: Offload,
    open: ThumbFactory,
    scale: Scaler,
    enc: Option<Owned<Box<dyn ThumbEncode>>>,
    open_failed: Option<Instant>,
    latest: Option<Thumb>,
    /// T frames made, and bytes in all (for the engine's account of itself).
    pub made: u64,
    pub bytes: u64,
}

impl ThumbMaker {
    pub fn new(open: ThumbFactory, scale: Scaler) -> ThumbMaker {
        ThumbMaker {
            codec: Offload::spawn("sona-thumb"),
            open,
            scale,
            enc: None,
            open_failed: None,
            latest: None,
            made: 0,
            bytes: 0,
        }
    }

    /// With [`SoftThumb`], as the engine runs it.
    pub fn software(scale: Scaler) -> ThumbMaker {
        ThumbMaker::new(
            Arc::new(|| {
                SoftThumb::open()
                    .ok()
                    .map(|e| Box::new(e) as Box<dyn ThumbEncode>)
            }),
            scale,
        )
    }

    /// Does the next viewer due a T frame need a new one — none in hand, or the one in
    /// hand older than [`THUMB_FRESH`]? Then hand [`ThumbMaker::make`] the newest capture
    /// first. (A screen that has not changed since — the capture handed over nothing new —
    /// is better served the one in hand again: it is a keyframe like any other.)
    pub fn stale(&self, now: Instant) -> bool {
        self.latest
            .as_ref()
            .is_none_or(|t| now.saturating_duration_since(t.made) >= THUMB_FRESH)
    }

    /// The T frame in hand.
    pub fn latest(&self) -> Option<&Thumb> {
        self.latest.as_ref()
    }

    /// Make a T frame of `frame`, the newest capture: scaled and encoded on the codec
    /// thread (the task waits without holding a runtime worker). The T frame in hand after,
    /// new or — if the encoder failed or would not open — the old one.
    pub async fn make(&mut self, frame: video::Frame, now: Instant) -> Option<&Thumb> {
        if self.enc.is_none() {
            let retry = self
                .open_failed
                .is_none_or(|at| now.saturating_duration_since(at) >= RETRY_OPEN);
            if retry {
                let (open, home) = (self.open.clone(), self.codec.home());
                self.enc = self.codec.run(move || open().map(|e| home.own(e))).await;
                self.open_failed = self.enc.is_none().then_some(now);
            }
        }
        let Some(mut enc) = self.enc.take() else {
            return self.latest.as_ref();
        };
        let scale = self.scale.clone();
        let (enc, out) = self
            .codec
            .run(move || {
                let width = thumb_width(frame.width, frame.height);
                let mut small = scale(frame, width);
                let mut au = enc.encode_key(&small);
                // A picture so busy that even the coarsest quantiser cannot fit it: smaller.
                // (Noise at 480 px is noise at 320.)
                if au.as_ref().is_ok_and(|au| au.len() > THUMB_CAP)
                    && small.width > 2 * THUMB_SHRUNK
                {
                    let narrower = (small.width * 2 / 3) & !1;
                    small = scale(small, narrower);
                    au = enc.encode_key(&small);
                }
                (enc, au.map(|au| (au, small.width, small.height)))
            })
            .await;
        match out {
            Ok((au, width, height)) if !au.is_empty() => {
                self.enc = Some(enc);
                self.made += 1;
                self.bytes += au.len() as u64;
                self.latest = Some(Thumb {
                    made: now,
                    au: Arc::new(au),
                    width,
                    height,
                });
            }
            Ok(_) => self.enc = Some(enc),
            // Wedged: written off (destroyed on its thread), a new one next time.
            Err(_) => drop(enc),
        }
        self.latest.as_ref()
    }

    /// The share stopped: its last picture is not the next share's. (The encoder is kept.)
    pub fn stop(&mut self) {
        self.latest = None;
    }
}

mod soft;
pub use soft::{SoftThumb, THUMB_CAP, THUMB_TARGET};

#[cfg(test)]
mod tests;
