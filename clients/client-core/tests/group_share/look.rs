//! Reading a group share out of a call's outcome: what each viewer was shown of a sharer's
//! screen (full stream or thumbnail, frames a second, age), the sharer's Fan line by line,
//! the voice beside it — the numbers the smoke test and the gates are judged by.

// Parts of it serve only some of the tests.
#![allow(dead_code)]

use client_core::media::Track;

use super::mesh::{MemberEvent, MeshOutcome};
use super::video::Shown;
use super::voice::percentile;

/// A frame wider than this was the full stream; at most this, a thumbnail (T frames are
/// 480 on their longer side, smaller for a picture too busy to fit).
pub const THUMB_MAX: u32 = 480;

/// What member `viewer` was shown of member `owner`'s screen in `[from, to)`.
pub fn shown(out: &MeshOutcome, viewer: usize, owner: usize, w: (u32, u32)) -> Vec<Shown> {
    out.members[viewer]
        .frames
        .between(&format!("m{owner}"), Track::Screen, w.0, w.1)
}

/// The full stream's frames among `frames`.
pub fn full(frames: &[Shown]) -> Vec<Shown> {
    frames
        .iter()
        .filter(|s| s.width.max(s.height) > THUMB_MAX)
        .copied()
        .collect()
}

pub fn thumbs(frames: &[Shown]) -> Vec<Shown> {
    frames
        .iter()
        .filter(|s| s.width.max(s.height) <= THUMB_MAX)
        .copied()
        .collect()
}

/// Frames a second over a window of `ms`.
pub fn fps(frames: &[Shown], ms: u32) -> f64 {
    frames.len() as f64 * 1000.0 / ms.max(1) as f64
}

/// Age p90 of `frames`, ms (`u32::MAX` for none).
pub fn age_p90(frames: &[Shown]) -> u32 {
    let mut ages: Vec<u32> = frames.iter().filter_map(|s| s.age).collect();
    ages.sort_unstable();
    percentile(&ages, 0.9)
}

/// When the first full-stream frame of `owner`'s share reached `viewer` at or after `from`.
pub fn first_full(out: &MeshOutcome, viewer: usize, owner: usize, from: u32) -> Option<u32> {
    full(&shown(out, viewer, owner, (from, u32::MAX)))
        .first()
        .map(|s| s.at)
}

/// The sharer's share line, second by second: `(ms, the Fan's rung)`, from its encoder's
/// account (`fan r<rung> ...`).
pub fn fan_rungs(out: &MeshOutcome, sharer: usize) -> Vec<(u32, usize)> {
    out.members[sharer]
        .stats
        .iter()
        .filter_map(|(at, line)| {
            let i = line.find("fan r")?;
            let digits: String = line[i + 5..]
                .chars()
                .take_while(|c| c.is_ascii_digit())
                .collect();
            Some((*at, digits.parse().ok()?))
        })
        .collect()
}

/// The sharer's share lines (the encoder's account) in a window, for printing.
pub fn share_lines(out: &MeshOutcome, sharer: usize, w: (u32, u32)) -> Vec<String> {
    out.members[sharer]
        .stats
        .iter()
        .filter(|(at, l)| (w.0..w.1).contains(at) && !l.starts_with("group leg"))
        .map(|(at, l)| format!("[{at:>6}] {l}"))
        .collect()
}

/// Settled rung changes a minute over a window: the worst rung of each 5 s, and how often
/// that moved (how "≤ 2 rung changes/min" is read).
pub fn settled_changes_per_min(rungs: &[(u32, usize)], w: (u32, u32)) -> f64 {
    let mut worst = Vec::new();
    let mut t = w.0;
    while t + 5000 <= w.1 {
        let r = rungs
            .iter()
            .filter(|(at, _)| (t..t + 5000).contains(at))
            .map(|(_, r)| *r)
            .max();
        if let Some(r) = r {
            worst.push(r);
        }
        t += 5000;
    }
    let changes = worst.windows(2).filter(|p| p[0] != p[1]).count();
    changes as f64 * 60_000.0 / (w.1 - w.0).max(1) as f64
}

/// The events member `m` noted (the engine's `Serving`, `Viewers`, `Capable`…), in a window.
pub fn notes(out: &MeshOutcome, m: usize, w: (u32, u32)) -> Vec<(u32, String)> {
    out.members[m]
        .events
        .iter()
        .filter(|(at, _)| (w.0..w.1).contains(at))
        .filter_map(|(at, e)| match e {
            MemberEvent::Note(n) => Some((*at, n.clone())),
            _ => None,
        })
        .collect()
}

/// A viewer's account of one sharer over a window, one line.
pub fn viewer_line(out: &MeshOutcome, viewer: usize, owner: usize, w: (u32, u32)) -> String {
    let frames = shown(out, viewer, owner, w);
    let (h, t) = (full(&frames), thumbs(&frames));
    let ms = w.1 - w.0;
    let width = h.iter().map(|s| s.width).max().unwrap_or(0);
    format!(
        "m{viewer} of m{owner}: H {:.1} fps (≤{} px, age p90 {} ms), T {:.2} fps (age p90 {} ms)",
        fps(&h, ms),
        width,
        age_p90(&h),
        fps(&t, ms),
        age_p90(&t),
    )
}
