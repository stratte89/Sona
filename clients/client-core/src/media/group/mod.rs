//! The group media engine's parts: what a group call adds to the per-pair machinery of
//! `media`, for screen shares among its members.
//!
//! Nothing here runs in a 1:1 call, and nothing here runs in a group call with the
//! feature off (`crate::groupshare::enabled`): the only callers are the group media engine
//! (`crate::groupshare::run`) and the tests.
//!
//! * [`control`] — the two control messages a group leg adds (`want`, `serving`), their
//!   wire numbering, and the one gate any control cell to a group peer leaves through:
//!   never to a peer that has not shown `gshare1`.
//! * [`want`] — the viewer's focus turned into `want`s (with the hysteresis the privacy
//!   note promises), and the sharer's record of what each viewer asked and is served.
//! * [`thumb`] — the thumbnail layer's encoder: 480 px, every frame a keyframe, software
//!   always, on a codec thread of its own. Who is sent one and when is the Fan's
//!   (`media::fan`).

//!
//! **Wiring, for the engine** (`run_group_media`; the Fan's own per-tick list is at
//! `media::fan::Fan`):
//! * Per leg: a [`control::LegCaps`] (`offered` from `PeerCaps::group_share` whenever it may
//!   have changed, `proved` on any control cell that opens); every control cell it sends goes
//!   through [`control::seal_for`]. `want`/`serving`, like `track_on`, are applied in control
//!   sequence order ([`want::Newest`]); all sequence state is reset on a new leg.
//! * Viewer side, per sharer whose screen track is on: a [`want::Focus`] polled every tick
//!   with `ShareFocus::get(owner)`; what it returns is sent as `want`; `restarted()` on every
//!   new leg to that sharer; dropped when the share stops. `serving` in → [`want::Told`] →
//!   `GroupMediaEvent::Serving` on change.
//! * Sharer side, per viewer: [`want::Asked`] (kept across a share's start and stop; its
//!   `layer()` is what `Fan::open`/`Fan::join` are told, `apply` → `Fan::want`) and
//!   [`want::Served`] (fed `Fan::serving` every tick; what it returns goes out as `serving`).
//! * One [`thumb::ThumbMaker`] per share (`ThumbMaker::software(media::scale::scale_i420)`):
//!   for each viewer `Fan::thumb_due`, make a new T frame if [`thumb::ThumbMaker::stale`]
//!   (from the newest captured frame), seal the one in hand for that pair, `Path::queued`,
//!   `Fan::thumb_sent`.

//!
//! **The engine** (`groupshare::run::run_group_media` → [`engine::run`]) is built of:
//! * [`engine`] — the session loop: legs in, the 20 ms tick (voice once, sealed per leg;
//!   our share's sound; the mix), every leg's socket and decode events.
//! * `leg` — one pair leg on the session's side: voice ([`voice`]), and once its peer has
//!   shown `gshare1`, the 1:1 socket loop's control duties for that pair plus `want` and
//!   `serving`; its decode task ([`peer`]).
//! * `share` — our share's encode task: the Fan, the full stream's encoder (`media::encode`
//!   through a Fan-backed `Steer` and a fan-out `Emit`), thumbnails, its account line.

pub mod control;
pub(crate) mod engine;
mod leg;
mod peer;
mod share;
pub mod thumb;
mod voice;
pub mod want;
