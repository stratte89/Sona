//! The encoder side of our outbound video, apart from what it is steered by and where
//! its frames go.
//!
//! [`pump`] is one look at one track ([`Leg`]): the capture polled, the gate asked, the
//! frame encoded on the codec thread, the governor fed, the result handed on. Two things
//! it does not know, so that a 1:1 call and a group share can both use it:
//!
//! * **what steers it** — a [`Steer`]: in a 1:1 call the pair's [`uplink::Path`] (with
//!   the pair's send queue's backlog, see [`one::OnePath`]); in a group share, the Fan
//!   over every viewer's `Path`. One encoder, so one rung, one width, one gate, one
//!   account of what the quantiser says.
//! * **where a frame goes** — an [`Emit`]: in a 1:1 call one sealed copy onto the pair's
//!   send queue ([`one::OneQueue`]); in a group share a copy per viewer, each padded to
//!   that pair's trial, sealed with that pair's key, onto that pair's queue.
//!
//! Everything here was the encode task's own code inside `run_media_call` until the group
//! share needed a second user of it; it was moved, not changed.

use std::sync::atomic::Ordering;

use super::{
    offload, qp, stamp, uplink, video, VideoSource, BLIND_KEYFRAME_EVERY, MAX_MEDIA_MESSAGE,
    PROBE_HOLD, SCREEN_WIDTHS,
};

mod leg;
pub(crate) mod one;

pub(crate) use leg::Leg;

/// What steers the encoder: whether a frame may go now, the rung and size to encode it
/// at, and what it is told of every frame made. One `uplink::Path` in a 1:1 call; in a
/// group share, the Fan over each viewer's.
///
/// `slot` is the track's index into the controller's tracks ([`uplink::CAMERA`],
/// [`uplink::SCREEN`]).
pub(crate) trait Steer {
    /// Is the video being steered by the far end's reports at all? Unsteered, a track is
    /// sent as it always was: a fixed rung, unpaced, a keyframe every
    /// [`BLIND_KEYFRAME_EVERY`], no refinement.
    fn steered(&self) -> bool;
    /// The track was switched on or off. Off: what is still waiting to leave for it is
    /// not sent (it belongs to a share that is over); what was learned is kept.
    fn track(&mut self, slot: usize, on: bool, now: std::time::Instant);
    /// The source handed over a new frame.
    fn fresh(&mut self, slot: usize, now: std::time::Instant);
    /// May a frame be encoded now? (Asked only when one is ready to go.)
    fn may_send(&mut self, slot: usize, now: std::time::Instant) -> bool;
    /// Must the next frame be a keyframe for the far end's sake? Consumed.
    fn take_resync(&mut self, slot: usize, now: std::time::Instant) -> bool;
    /// The rung to encode at; the operating point standing for it, for an encoder that
    /// restarts to change rate ([`uplink::Path::band`]); its index on its ladder.
    fn rung(&self, slot: usize) -> uplink::Rung;
    fn band(&self, slot: usize) -> uplink::Rung;
    fn rung_index(&self, slot: usize) -> usize;
    /// Frames a second to ask of the capture.
    fn cadence(&self, slot: usize) -> f32;
    /// The capture width the link allows the screen (0 = whatever the source has), and
    /// why.
    fn width(&self) -> u32;
    fn width_why(&self) -> uplink::Why;
    /// The screen encoder's smoothed quantiser, and whether the size is chosen by it.
    fn qp(&self) -> Option<f64>;
    fn sized_by_qp(&self) -> Option<bool>;
    /// Whether the encoder keeps up with the rungs at thirty at this size.
    fn encoder_keeps_up(&mut self, slot: usize, keeps_up: bool);
    /// A screen frame was made and handed on: what its quantiser says.
    fn coded(&mut self, frame: uplink::Coded, now: std::time::Instant);
    /// How the share is being steered, for its account line.
    fn describe(&self, now: std::time::Instant) -> String;
}

/// One encoded frame, handed to an [`Emit`].
pub(crate) struct Encoded {
    /// The track's slot (see [`Steer`]).
    pub(crate) slot: usize,
    /// The access unit with its capture stamp; not yet padded.
    pub(crate) stamped: Vec<u8>,
    /// How long it stands for: what a copy on trial is padded over.
    pub(crate) stands_for: std::time::Duration,
    /// Its longer side, if it is an encoder's opening keyframe (what
    /// [`uplink::Path::queued`] weighs a change of size by).
    pub(crate) opening: Option<u32>,
    /// A keyframe: a group share sends a viewer waiting for one nothing until one comes
    /// (`media::fan::Fan::route`). A 1:1 call's [`Emit`] has no use for it.
    pub(crate) key: bool,
}

/// Where the encoder's frames go. Generic over the [`Steer`] it is used with: a copy's
/// padding, cell size and record of what was queued are its path's.
pub(crate) trait Emit<S: ?Sized> {
    /// Is there room for a frame at all? Asked before encoding: a frame that could go
    /// nowhere is not encoded (dropping before the encode keeps the far end's reference
    /// chain intact).
    fn ready(&self) -> bool;
    /// Pad, seal and queue `frame`, and record it with `steer`. The bytes handed over, or
    /// `None` if it went nowhere (and nothing more is to be made of it).
    fn emit(&mut self, steer: &mut S, frame: Encoded, now: std::time::Instant) -> Option<usize>;
}

/// The encode task looks for work every 10 ms. A frame due within half of that
/// is taken at this look rather than the next: waited for, every frame would
/// lose a look's worth of its interval, and a 20 fps rung sends 16.7.
const EARLY: std::time::Duration = std::time::Duration::from_millis(5);

/// A frame's size as the capture is asked for it and the screen's sizing reckons
/// it: its longer side. (Its width, for a landscape screen; for a portrait one,
/// read as width, 540 asked 960 looks like a source that does not fill what is
/// allowed, and is never grown.)
fn long_side(frame: &video::Frame) -> u32 {
    frame.width.max(frame.height) as u32
}

/// One look at one track, every 10 ms: follow its switch, take the capture's newest
/// frame, and — if `steer` lets one go and `out` has room — encode it on `codec`'s thread
/// and hand it to `out`. `undecided`: whether the far end reports is still being asked
/// (an unsteered track waits [`PROBE_HOLD`] for the answer before its first frame).
pub(crate) async fn pump<V: VideoSource, S: Steer, E: Emit<S>>(
    leg: &mut Leg<V>,
    steer: &mut S,
    out: &mut E,
    undecided: bool,
    codec: &offload::Offload,
) {
    let now = std::time::Instant::now();
    let on = leg.on.load(Ordering::Relaxed);
    if on != leg.was_on {
        leg.was_on = on;
        leg.on_since = on.then_some(now);
        // Off: whatever was in flight will never be shown, and whatever is
        // still waiting to leave is not sent. What was learned about the
        // link is kept, for the next share on this call. (See [`Steer::track`].)
        steer.track(leg.slot, on, now);
        // On: nothing the source captured while the track was off is sent.
        if on {
            leg.source.begin();
        }
    }
    if !on {
        leg.off();
        return;
    }
    if let Some(frame) = leg.source.frame() {
        leg.latest = Some(frame);
        leg.fresh_at = Some(now);
        leg.refined = 0;
        leg.refining = false;
        leg.tally.3 += 1;
        steer.fresh(leg.slot, now);
    } else if leg.refine_due(steer, now) {
        leg.latest = leg.last_sent.take();
        leg.refining = true;
    }
    leg.follow(steer);

    // Whether the peer reports is still being asked: wait a moment for the
    // answer rather than open blind.
    let asked = leg
        .on_since
        .is_some_and(|at| now.duration_since(at) < PROBE_HOLD);
    if !steer.steered() && undecided && asked {
        leg.pad_from = Some(now);
        return;
    }
    if !out.ready() {
        leg.pad_from = Some(now);
        return; // the send task itself is behind: drop before encoding
    }
    if !steer.may_send(leg.slot, now) {
        leg.pad_from = Some(now);
        // Counted once per frame that was actually ready to go, not once
        // per 10 ms look.
        if leg.latest.is_some() && leg.next_at.is_none_or(|t| now >= t) {
            leg.tally.2 += 1;
            leg.next_at = Some(now + leg.interval);
        }
        return;
    }
    // A steered leg keeps the rung's frame rate: a frame is taken at the look
    // it falls due in (`EARLY`), and the next is due an interval after this
    // one was *due* — not after whenever it happened to be looked at and
    // encoded, or the rate would be the rung's less the encode and a look's
    // worth of rounding, every frame (measured: 16.7 a second at a 20 fps
    // rung, 14 with a 1080p software encode). A frame later than an interval
    // is not caught up on: the next is an interval from now.
    //
    // A leg nobody steers keeps the schedule it always had — the next frame an
    // interval after this one was *encoded*, waited for to the look — and so
    // sends what it always sent. The encoder budgets each frame at the
    // bitrate over the frame rate, so frames a second are bits a second, and
    // nothing paces or gates an unsteered leg: the 16.7 frames a second of
    // that schedule are 2.4 Mb/s at the 3 Mb/s rung, the true 20 would be
    // 3.0, poured into a link nobody is measuring.
    let steered = steer.steered();
    let early = if steered {
        EARLY
    } else {
        std::time::Duration::ZERO
    };
    if leg.next_at.is_some_and(|t| now + early < t) {
        return; // the frame rate, or the governor, is holding this leg back
    }
    let due = steered.then(|| {
        leg.next_at
            .filter(|t| now.saturating_duration_since(*t) < leg.interval)
            .unwrap_or(now)
    });
    // A frame captured before the capture was told its new, smaller size is
    // not the frame to send: it would be encoded at the old size — a
    // keyframe several times the one that was budgeted for. The capture
    // follows within a frame or two; if it has not in half a second it is a
    // source that does not resize, and gets sent as it is. (The size asked
    // for bounds a screen's *longer* side — `media_shell::scaled_size` — so a
    // portrait one is measured the same way.)
    if leg.latest.as_ref().is_some_and(|frame| {
        leg.width.is_some()
            && long_side(frame) > leg.capture_width(steer)
            && leg
                .resized
                .is_some_and(|at| now.duration_since(at) < std::time::Duration::from_millis(500))
    }) {
        leg.latest = None;
        return;
    }
    let Some(frame) = leg.latest.take() else {
        return;
    };
    let fresh = leg.enc.is_none();
    if fresh {
        // Opening one can take a hardware encoder a tenth of a second.
        let (make, content, home) = (leg.make.clone(), leg.content, codec.home());
        leg.enc = codec.run(move || make(content).map(|e| home.own(e))).await;
        leg.applied = None;
        if leg.width.is_some() {
            leg.quantiser = Some(qp::SliceQp::new());
        }
    }
    let coarse = leg.enc.as_ref().is_some_and(|e| e.rate_change_restarts());
    let rate = leg.rate(steer, coarse, now);
    let Some(mut enc) = leg.enc.take() else {
        return;
    };
    let retargeted = leg.applied != Some(rate);
    if retargeted {
        leg.applied = Some(rate);
    }
    let dims = (frame.width, frame.height);
    let opening = fresh || leg.dims != Some(dims);
    leg.dims = Some(dims);
    // This frame is the first through an encoder that is starting up: new,
    // or about to restart itself for a new size or a new rate.
    let starting = opening || (retargeted && coarse);
    // The peer asked; or the controller wrote off frames the peer's decoder
    // may have needed; or nobody reports on this track and it is time. All
    // are consumed, so `|` not `||`.
    let blind = !steer.steered()
        && leg
            .last_key
            .is_none_or(|at| now.duration_since(at) >= BLIND_KEYFRAME_EVERY);
    let keyframe = leg.kf.swap(false, Ordering::Relaxed) | steer.take_resync(leg.slot, now) | blind;
    let captured = leg.epoch.elapsed().as_millis() as u32;
    // The encoder's own work — the new rate (a restart, for a hardware one), the
    // keyframe, the frame — on the codec thread, in the order it always had.
    // What the governor is given is the encode, timed there.
    let (enc, frame, encoded, took) = codec
        .run(move || {
            if retargeted {
                enc.set_rate(rate.0, rate.1);
            }
            if keyframe {
                enc.force_keyframe();
            }
            let started = std::time::Instant::now();
            let encoded = enc.encode(&frame);
            (enc, frame, encoded, started.elapsed())
        })
        .await;
    leg.enc = Some(enc);
    let encoded = match encoded {
        Ok(e) if !e.is_empty() => e,
        Ok(_) => return, // rate controller skipped the frame
        Err(_) => {
            leg.enc = None; // encoder wedged — rebuild on the next frame
            return;
        }
    };
    // (Unsteered: from now, after the encode, as it always was.)
    let due = due.unwrap_or_else(std::time::Instant::now);
    leg.govern(took, starting, steer, due);
    let stamped = stamp::attach(captured, &encoded);
    // A rung on trial has to be *sent* to be tried, and a screen that is not
    // moving sends next to nothing at any rung: see `pad`. Each frame is
    // brought up to what the rung sends in the time the frame stands for:
    // the rung's own interval — or, from a source that hands frames over
    // more slowly than the rung would send them (a capture capped at ten a
    // second under a rung of twenty; one that only produces a frame when
    // something changed), however long it took over this one. Reckoned by
    // the interval alone, such a source carries half the rung or less, and
    // a trial of it can neither pass nor fail. (Up to four intervals: a
    // frame a second is not a rung being sent, however large the frame.)
    // The padding itself is each copy's own (see [`Emit::emit`]).
    let stands_for = leg
        .pad_from
        .map_or(leg.interval, |at| now.duration_since(at))
        .clamp(leg.interval, leg.interval * 4);
    leg.pad_from = Some(now);
    // (Before padding, which never takes a frame past a quarter of this.)
    if stamped.len() > MAX_MEDIA_MESSAGE {
        // Too large for the far end to accept, at any speed: a picture
        // this dense has to be a smaller picture. The frame is gone and
        // the encoder believes it was sent, so the encoder goes too.
        leg.shrink = (leg.shrink + 1).min(SCREEN_WIDTHS.len() - 1);
        leg.enc = None;
        leg.follow(steer);
        return;
    }
    let key = stamp::is_keyframe(&encoded);
    if key {
        leg.last_key = Some(now);
    }
    let unit = Encoded {
        slot: leg.slot,
        stamped,
        stands_for,
        opening: (opening && key).then_some(long_side(&frame)),
        key,
    };
    let Some(bytes) = out.emit(steer, unit, now) else {
        return;
    };
    leg.tally.0 += 1;
    leg.tally.1 += bytes as u64;
    if let Some(reader) = leg.quantiser.as_mut() {
        let qp = reader.read(&encoded);
        steer.coded(
            uplink::Coded {
                width: long_side(&frame),
                qp,
                key,
                opening: starting,
                refine: leg.refining,
            },
            std::time::Instant::now(),
        );
        leg.last_qp = qp;
        leg.refined += u32::from(std::mem::take(&mut leg.refining));
        leg.last_sent = Some(frame);
        leg.announce(steer);
    }
}
