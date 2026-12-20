//! Viewers opening on a share that already runs for others — a switch to the stage, a leg
//! back, every viewer put back after the share was refused — with keyframes the size of one
//! frame, as a hardware encoder makes them (the desktop's NVENC backend runs a one-frame
//! VBV). Seen on real app instances (2026-12-13): after a refusal was lifted, two of four
//! viewers had their opening copies thrown away on healthy links, were moved to the
//! thumbnail and waited 4–8 minutes; a slow viewer's retry, a stage switch and legs back
//! the same way. This harness never showed it: the software encoder's keyframes are
//! several frames' worth, and a cold `Path` learns its link while one crosses.
//!
//! ```text
//! cargo test --release -p client-core --test group_share -- --ignored --nocapture opening_
//! OPENING_KEYS=soft   (the software encoder's own keyframes, to compare)
//! ```

use std::sync::Arc;

use client_core::groupshare::api::Layer;
use client_core::media::{video, EncoderFactory};

use super::baseline::delay_ms;
use super::baseline::home;
use super::engine::GroupMedia;
use super::gates::stage;
use super::look::{first_full, notes, share_lines};
use super::mesh::{run_mesh, Action, MemberSpec, MeshOutcome, MeshSpec};
use super::riglock;
use super::shaper::PipeSpec;
use super::smoke::transports;
use super::trouble::{heard, ROUTER_MS};

/// A keyframe is kept to this many frames' worth of the rate it is made at.
const KEY_FRAMES: f64 = 1.5;

/// Does an Annex-B access unit carry an IDR slice?
fn idr(au: &[u8]) -> bool {
    au.windows(4)
        .any(|w| w[0] == 0 && w[1] == 0 && w[2] == 1 && w[3] & 0x1f == 5)
}

/// The software encoder keeping its keyframes to about [`KEY_FRAMES`] frames' worth, as a
/// hardware encoder with a one-frame VBV does: a keyframe it knows of (forced, the first,
/// a new size) is made at [`KEY_RATE`] of the rate; one still over that is made again at
/// half of that, and so on (each try is counted by the rate control as sent, and paid
/// back by the frames after it — hence the first guess).
struct OneFrameKeys {
    inner: video::Encoder,
    rate: (u32, f32),
    key_next: bool,
    dims: Option<(usize, usize)>,
}

/// The share of the rate a keyframe is made at: the software encoder's rate control gives
/// a keyframe about four frames' worth.
const KEY_RATE: u32 = 4;

impl OneFrameKeys {
    fn new(inner: video::Encoder) -> OneFrameKeys {
        OneFrameKeys {
            inner,
            rate: (video::SCREEN_BITRATE, video::SCREEN_MAX_FPS),
            key_next: false,
            dims: None,
        }
    }
}

impl video::H264Encode for OneFrameKeys {
    fn encode(&mut self, frame: &video::Frame) -> Result<Vec<u8>, String> {
        let dims = Some((frame.width, frame.height));
        let key = std::mem::take(&mut self.key_next) || self.dims != dims;
        self.dims = dims;
        let mut rate = self.rate.0;
        if key {
            rate /= KEY_RATE;
            self.inner.set_rate(rate, self.rate.1);
        }
        let mut au = self.inner.encode(frame)?;
        let fits = self.rate.0 as f64 / self.rate.1.max(1.0) as f64 / 8.0 * KEY_FRAMES;
        while idr(&au) && au.len() as f64 > fits && rate > 40_000 {
            rate /= 2;
            self.inner.set_rate(rate, self.rate.1);
            self.inner.force_keyframe();
            au = self.inner.encode(frame)?;
        }
        if rate != self.rate.0 {
            self.inner.set_rate(self.rate.0, self.rate.1);
        }
        Ok(au)
    }
    fn force_keyframe(&mut self) {
        self.key_next = true;
        self.inner.force_keyframe();
    }
    fn set_rate(&mut self, bitrate: u32, fps: f32) {
        self.rate = (bitrate, fps);
        self.inner.set_rate(bitrate, fps);
    }
}

/// Encoders whose keyframes are one frame's worth ([`OneFrameKeys`]), or with
/// `OPENING_KEYS=soft` the software encoder's own.
pub fn one_frame_keys() -> Option<EncoderFactory> {
    if std::env::var("OPENING_KEYS").as_deref() == Ok("soft") {
        return None;
    }
    Some(Arc::new(|content| {
        let inner = video::Encoder::realtime(content).ok()?;
        Some(Box::new(OneFrameKeys::new(inner)) as Box<dyn video::H264Encode>)
    }))
}

fn engine() -> Arc<GroupMedia> {
    match one_frame_keys() {
        Some(f) => GroupMedia::with_encoders(f),
        None => GroupMedia::new(),
    }
}

/// When member `viewer` was told it was moved off `owner`'s full stream (`Serving` with
/// `reduced`) in `w`.
fn moves(out: &MeshOutcome, viewer: usize, w: (u32, u32)) -> Vec<u32> {
    notes(out, viewer, w)
        .into_iter()
        .filter(|(_, n)| n.starts_with("Serving") && n.contains("reduced: true"))
        .map(|(at, _)| at)
        .collect()
}

/// When `viewer` was last told it is served `owner`'s full stream, at or after `from`, if
/// nothing moved it off after that.
fn back_on_full(out: &MeshOutcome, viewer: usize, from: u32) -> Option<u32> {
    let served: Vec<(u32, String)> = notes(out, viewer, (from, u32::MAX))
        .into_iter()
        .filter(|(_, n)| n.starts_with("Serving"))
        .collect();
    let (at, last) = served.last()?;
    last.contains("layer: Full").then_some(*at)
}

/// The sharer's lines saying a copy was thrown away while its viewer opened.
fn opening_throwaways(out: &MeshOutcome, sharer: usize) -> Vec<String> {
    out.members[sharer]
        .stats
        .iter()
        .filter(|(_, l)| l.contains("thrown away") && l.contains("opening"))
        .map(|(at, l)| format!("[{at:>6}] {l}"))
        .collect()
}

/// A share running at its fair rung for the viewers that watch it, on healthy links with room
/// for one copy more (20 Mb/s uplinks: the harness's screen fills every rung it is given, so
/// four copies on 10 Mb/s sit at a fair edge — see the note at [`RUNNING_UP`]), while others
/// open on it: m3 and m4 put it on stage from the thumbnail (at 25 and 32 s), m3 lets it go
/// (40 s) and takes it again once its want has gone back to the thumbnail (75 s), m4's network
/// dies for 10 s (88 s) and its legs are made again (99 s: a leg back). Nobody is moved off the
/// full stream, every opening shows its first full frame within [`OPEN_WITHIN`], and at most
/// [`THROWN_PER_OPENING`] opening copies are thrown away per opening.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "release gate: -- --ignored --nocapture opening_"]
async fn opening_gate_viewers_opening_on_a_running_share_are_not_moved() {
    let mut bad = Vec::new();
    for via in transports() {
        let _rig = riglock::take(&format!("opening running {via:?}")).await;
        let engine = engine();
        let n = 5;
        let members = (0..n)
            .map(|i| MemberSpec::new(engine.clone(), home(i, RUNNING_UP)))
            .collect();
        for v in 1..n {
            stage(&engine, v, if v <= 2 { 0 } else { usize::MAX }, n);
        }
        let show = |v: usize, layer: Layer| {
            let e = engine.clone();
            Action::Call(Arc::new(move |_| e.show(v, 0, layer)))
        };
        let spec = MeshSpec::new(via, members, 120)
            .at(2_000, Action::Share(0, true))
            .at(25_000, show(3, Layer::Full))
            .at(32_000, show(4, Layer::Full))
            .at(40_000, show(3, Layer::Thumb))
            .at(75_000, show(3, Layer::Full))
            .at(88_000, Action::Outage(4, true))
            .at(98_000, Action::Up(4, Some(RUNNING_UP)))
            .at(98_000, Action::Down(4, Some(20_000_000)))
            .at(LEG_BACK as u64, Action::Relink(4));
        let out = run_mesh(spec).await;
        for line in share_lines(&out, 0, (20_000, 120_000))
            .iter()
            .filter(|l| l.contains("fan r"))
            .step_by(5)
        {
            eprintln!("{line}");
        }
        for line in opening_throwaways(&out, 0) {
            eprintln!("{via:?}: {line}");
        }
        for (v, at) in [(3usize, 25_000u32), (4, 32_000), (3, 75_000), (4, LEG_BACK)] {
            let first = first_full(&out, v, 0, at).map(|f| f - at);
            eprintln!("{via:?}: m{v} opening at {at}: first full frame +{first:?} ms");
            if first.is_none_or(|f| f > OPEN_WITHIN) {
                bad.push(format!(
                    "{via:?}: m{v} at {at}: first full frame +{first:?} ms"
                ));
            }
        }
        for v in 1..n {
            let moved = moves(&out, v, (0, 120_000));
            if !moved.is_empty() {
                eprintln!("{via:?}: m{v} moved to the thumbnail at {moved:?}");
                bad.push(format!("{via:?}: m{v} moved at {moved:?}"));
            }
        }
        let thrown = opening_throwaways(&out, 0).len();
        eprintln!("{via:?}: opening copies thrown away {thrown}");
        if thrown > THROWN_PER_OPENING * 4 {
            bad.push(format!(
                "{via:?}: {thrown} opening copies thrown away in 4 openings"
            ));
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

/// The sharer's uplink falls from 10 to 0.7 Mb/s at [`FALL_AT`] under four viewers (behind
/// a 500 ms router buffer), the share is refused to all of them, the uplink is restored at
/// [`RESTORE_AT`], and the refusal's retry puts them back one at a time — onto a share that
/// climbs back to its rung for the first ones while the last are still to open. Every one
/// of the four is back on the full stream within [`BACK_WITHIN`] of the retry, none is moved
/// off it again on its healthy link, and at most [`THROWN_PER_OPENING`] opening copies are
/// thrown away per opening on the running share.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "release gate: -- --ignored --nocapture opening_"]
async fn opening_gate_every_viewer_is_back_after_a_refusal_is_lifted() {
    let mut bad = Vec::new();
    for via in transports() {
        let _rig = riglock::take(&format!("opening refusal {via:?}")).await;
        let engine = engine();
        let members = (0..5)
            .map(|i| {
                let mut link = home(i, 10_000_000);
                if i == 0 {
                    link.up = link.up.queue(ROUTER_MS);
                }
                MemberSpec::new(engine.clone(), link)
            })
            .collect();
        let up =
            |bps: u64| Action::UpSpec(0, PipeSpec::rate(bps).delay(delay_ms(0)).queue(ROUTER_MS));
        let spec = MeshSpec::new(via, members, SECS)
            .at(2_000, Action::Share(0, true))
            .at(FALL_AT as u64, up(700_000))
            .at(RESTORE_AT as u64, up(10_000_000));
        let out = run_mesh(spec).await;
        let said = |what: &str| -> Vec<u32> {
            out.members[0]
                .stats
                .iter()
                .filter(|(_, l)| l.contains(what))
                .map(|(at, _)| *at)
                .collect()
        };
        let refused = said("cannot carry the share");
        let offered = said("full stream is offered again");
        eprintln!("{via:?}: refused at {refused:?}, offered again at {offered:?}");
        for line in share_lines(&out, 0, (FALL_AT, SECS as u32 * 1000))
            .iter()
            .filter(|l| l.contains("fan r") || l.contains("thrown away"))
        {
            eprintln!("{line}");
        }
        // The retry: the first viewer served the full stream again after the restore (the
        // sharer's "offered again" line comes a moment later).
        let Some(retry) = (1..5)
            .filter_map(|v| {
                notes(&out, v, (RESTORE_AT, u32::MAX))
                    .into_iter()
                    .find(|(_, n)| n.starts_with("Serving") && n.contains("layer: Full"))
                    .map(|(at, _)| at)
            })
            .min()
        else {
            bad.push(format!("{via:?}: never offered again after the restore"));
            continue;
        };
        for v in 1..5 {
            let back = back_on_full(&out, v, retry);
            let moved = moves(&out, v, (retry, u32::MAX));
            let voice = heard(&out, 0, v, (retry, SECS as u32 * 1000 - 500), 0);
            eprintln!(
                "{via:?}: m{v} back on the full stream +{:?} ms after the retry, moved after it at {moved:?}; m0's voice at m{v} {:.1} %",
                back.map(|b| b - retry),
                voice.pct()
            );
            if back.is_none_or(|b| b - retry > BACK_WITHIN) || !moved.is_empty() {
                bad.push(format!(
                    "{via:?}: m{v} back +{:?} ms, moved at {moved:?}",
                    back.map(|b| b - retry)
                ));
            }
        }
        // (On the restored link: what was thrown away while the uplink carried 0.7 Mb/s is
        // the refusal's business.)
        let thrown: Vec<String> = out.members[0]
            .stats
            .iter()
            .filter(|(at, l)| *at >= retry && l.contains("thrown away") && l.contains("opening"))
            .map(|(at, l)| format!("[{at:>6}] {l}"))
            .collect();
        for line in &thrown {
            eprintln!("{via:?}: {line}");
        }
        eprintln!(
            "{via:?}: opening copies thrown away after the retry {}",
            thrown.len()
        );
        if thrown.len() > THROWN_PER_OPENING * 3 {
            bad.push(format!(
                "{via:?}: {} opening copies thrown away after the retry, in 3 openings",
                thrown.len()
            ));
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

/// An opening's first full frame, from the page's ask, at most (a hysteresis of 0.5 s, a
/// trip, a keyframe owed up to a second, a cold opening).
const OPEN_WITHIN: u32 = 3_000;
/// Opening copies thrown away, per opening, at most: an opener behind a small keyframe whose
/// link pushed nothing back is opened again from the next keyframe (`Rules::own_pace`, at most
/// three times an opening), each a keyframe for every full viewer. Measured 2026-12-13 (four
/// openings / three): 3–7 / 1–4 a run.
const THROWN_PER_OPENING: usize = 2;
/// When m4's legs are made again in the first gate.
const LEG_BACK: u32 = 99_000;
/// The first gate's uplinks. On 10 Mb/s (four copies of this busy screen at the fair rung,
/// r3) every pair's voice stood 40–50 ms late on WebSocket and a refused joint trial held
/// every `Path`, the opener's too: an opening judged by the rules for a joiner at a fair edge,
/// which moved m3 once there, 24 s after it opened (2026-12-13; before the own-pace rule: m3
/// and m4 three times each, within 4 s of each opening).
const RUNNING_UP: u64 = 20_000_000;
/// The refusal's fall, the restore and the call's length; and how long after the retry
/// every viewer must be back on the full stream (they come back one at a time, each counted
/// no sooner than 3 s after it opened).
const FALL_AT: u32 = 30_000;
const RESTORE_AT: u32 = 60_000;
const SECS: u64 = 175;
const BACK_WITHIN: u32 = 60_000;

/// The tool itself: a keyframe forced into the harness's busy screen at 3 Mb/s and 20
/// frames a second is about one frame's worth from [`OneFrameKeys`], several from the
/// software encoder by itself.
#[test]
fn one_frame_keys_are_about_one_frame() {
    use video::H264Encode;
    let sizes = |one_frame: bool| -> (usize, usize) {
        let inner = video::Encoder::realtime(video::Content::Screen).unwrap();
        let mut enc: Box<dyn H264Encode> = if one_frame {
            Box::new(OneFrameKeys::new(inner))
        } else {
            Box::new(inner)
        };
        enc.set_rate(3_000_000, 20.0);
        let (mut rng, mut key, mut deltas) = (1u32, 0, Vec::new());
        for n in 0..30u32 {
            if n == 20 {
                enc.force_keyframe();
            }
            let frame = super::video::paint(1280, 720, n, n * 50, &mut rng, 960);
            let au = enc.encode(&frame).unwrap();
            match n {
                20 => key = au.len(),
                6.. => deltas.push(au.len()),
                _ => {}
            }
        }
        deltas.sort_unstable();
        (key, deltas[deltas.len() / 2])
    };
    let (soft, soft_delta) = sizes(false);
    let (hard, hard_delta) = sizes(true);
    eprintln!(
        "keyframe at 3 Mb/s@20 (a frame's worth 18.8 kB): software {soft} B (deltas {soft_delta}), one-frame {hard} B (deltas {hard_delta})"
    );
    assert!(hard <= 40_000, "{hard} B");
    assert!(soft >= 2 * hard, "software {soft} B, one-frame {hard} B");
}
