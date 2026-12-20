//! Thumbnails (the T layer) to whoever the Fan says is due one: one T frame made at most
//! every `thumb::THUMB_FRESH` from the newest capture, the same picture to every viewer due
//! one meanwhile, sealed per pair and queued through that pair's pacer like any frame of
//! the share (`media::group` module docs, "Wiring").
//!
//! T frames carry no capture stamp: each is a keyframe shown the moment it decodes — the
//! receiver's `playout::Dejitter` holds nothing for an unstamped frame, and resets, so the
//! full stream that replaces it on the stage starts a timeline of its own.

use std::time::Instant;

use super::fanout;
use super::link::Link;
use crate::media::encode::Leg;
use crate::media::fan::Fan;
use crate::media::group::thumb::ThumbMaker;
use crate::media::uplink::SCREEN;
use crate::media::{video, VideoSource};

/// Is any viewer due a thumbnail now? Then `Some`, with the picture a new T frame would be
/// made of if the one in hand is stale — taken now: the encoder's leg is not looked at
/// while a T frame is being made.
pub(super) fn due<S: VideoSource>(
    fan: &Fan,
    links: &[Link],
    maker: &ThumbMaker,
    hleg: &Leg<S>,
    now: Instant,
) -> Option<Option<video::Frame>> {
    links
        .iter()
        .any(|l| l.cells.capacity() > 0 && fan.thumb_due(l.fan_id, l.backlog(), now))
        .then(|| maker.stale(now).then(|| hleg.newest().cloned()).flatten())
}

/// Send a thumbnail to every viewer due one (`Fan::thumb_due`, through its own gate).
pub(super) async fn send(
    fan: &mut Fan,
    links: &mut [Link],
    maker: &mut ThumbMaker,
    mut newest: Option<video::Frame>,
    now: Instant,
) {
    for link in links.iter_mut() {
        let id = link.fan_id;
        if link.cells.capacity() == 0 || !fan.thumb_due(id, link.backlog(), now) {
            continue;
        }
        if maker.stale(now) {
            if let Some(frame) = newest.take() {
                maker.make(frame, now).await;
            }
        }
        let Some(thumb) = maker.latest() else {
            continue;
        };
        let au = thumb.au.clone();
        let pace = fan.viewer(id).map_or(0, |v| v.path.pace(now));
        let Some((seqs, bytes)) = fanout::queue(link, &au, pace) else {
            continue;
        };
        if let Some(path) = fan.path_mut(id) {
            // (No size: a T frame says nothing about what a keyframe of the full stream
            // costs.)
            path.queued(SCREEN, seqs, bytes as u32, None, Instant::now());
        }
        fan.thumb_sent(id, now);
        link.tally.thumbs += 1;
        link.tally.bytes += bytes as u64;
    }
}
