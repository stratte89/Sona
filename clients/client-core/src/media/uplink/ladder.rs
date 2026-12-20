//! The steps of quality a video track moves between.

/// One step of quality.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rung {
    /// What the encoder aims for, bits per second.
    pub bitrate: u32,
    /// Capture width the source should decimate to; 0 = leave the source alone.
    pub width: u32,
    /// Frames per second the leg may send.
    pub fps: f32,
}

/// What a screen is sent at when nothing steers it — a peer that does not report, a
/// feedback path that never answered, "Adaptive video" switched off — and the most any
/// share had before there were rungs above it. Named, and found on the ladder by value
/// (`Path::rung_index`), so that a rung added above it cannot move what an unsteered
/// share pours into a link nobody is measuring.
pub const SCREEN_UNSTEERED: Rung = Rung {
    bitrate: 3_000_000,
    width: 1920,
    fps: 20.0,
};

/// Screen share, best first.
///
/// Steps of roughly 0.7x: finer ones would only flap. A rung's width is the *least*
/// resolution worth carrying at its bitrate — what the share falls back to when the link
/// stays that small — and the way back up is guarded separately ([`super::Path::width`]).
///
/// The two at the top are for motion. Fast motion at 1920 wide drowns at 3 Mb/s (the
/// quantiser pinned at 42–48); 6 Mb/s is +1.4 to +2.3 dB on the same footage, and 30
/// frames a second at 4.5 Mb/s gives each frame the bits 20 at 3 Mb/s does. They are only
/// for a source that hands over frames that fast (see `source`), only after a share's
/// first seconds, and only by being climbed to: an unsteered share is at
/// [`SCREEN_UNSTEERED`].
pub const SCREEN_LADDER: [Rung; 11] = [
    Rung {
        bitrate: 6_000_000,
        width: 1920,
        fps: 30.0,
    },
    Rung {
        bitrate: 4_500_000,
        width: 1920,
        fps: 30.0,
    },
    SCREEN_UNSTEERED,
    Rung {
        bitrate: 2_200_000,
        width: 1920,
        fps: 20.0,
    },
    Rung {
        bitrate: 1_600_000,
        width: 1920,
        fps: 20.0,
    },
    Rung {
        bitrate: 1_150_000,
        width: 1440,
        fps: 20.0,
    },
    Rung {
        bitrate: 800_000,
        width: 1440,
        fps: 15.0,
    },
    Rung {
        bitrate: 550_000,
        width: 1280,
        fps: 15.0,
    },
    Rung {
        bitrate: 380_000,
        width: 1280,
        fps: 10.0,
    },
    Rung {
        bitrate: 260_000,
        width: 960,
        fps: 10.0,
    },
    Rung {
        bitrate: 170_000,
        width: 960,
        fps: 6.0,
    },
];

/// The widths a screen is sent at, widest first: the ladder's, each once.
pub(super) const SIZES: [u32; 4] = [1920, 1440, 1280, 960];

/// Camera, best first. The source is VGA-ish and stays that way; only rate moves.
pub const CAMERA_LADDER: [Rung; 5] = [
    Rung {
        bitrate: 600_000,
        width: 0,
        fps: 30.0,
    },
    Rung {
        bitrate: 420_000,
        width: 0,
        fps: 24.0,
    },
    Rung {
        bitrate: 290_000,
        width: 0,
        fps: 15.0,
    },
    Rung {
        bitrate: 190_000,
        width: 0,
        fps: 10.0,
    },
    Rung {
        bitrate: 120_000,
        width: 0,
        fps: 7.0,
    },
];

/// Roughly what a keyframe of a screen costs at each width, bytes — a page of text at
/// the quantiser the encoder opens with. Used until this share has produced one of its
/// own to scale from.
pub(super) fn typical_key_bytes(width: u32) -> f64 {
    46_000.0 * (width.max(320) as f64 / 960.0).powf(1.6)
}

/// The best rung of a ladder whose bitrate fits a budget; the last one if none does.
pub(super) fn best_rung(ladder: &[Rung], budget: f64) -> usize {
    ladder
        .iter()
        .position(|r| r.bitrate as f64 <= budget)
        .unwrap_or(ladder.len() - 1)
}

/// Where a track nobody steers sits on its ladder: the camera's best, the screen's
/// [`SCREEN_UNSTEERED`] — found by value.
pub(super) fn unsteered(ladder: &[Rung]) -> usize {
    ladder
        .iter()
        .position(|r| *r == SCREEN_UNSTEERED)
        .unwrap_or(0)
}

#[cfg(test)]
#[test]
fn the_sizes_are_the_ladders_widths() {
    let mut widths: Vec<u32> = SCREEN_LADDER.iter().map(|r| r.width).collect();
    widths.dedup();
    assert_eq!(widths, SIZES);
}

#[cfg(test)]
#[test]
fn the_ladder_is_the_old_one_with_two_rungs_on_top() {
    // The nine rungs every share had before keep their bitrate, width and frame rate;
    // the unsteered one is the best of them; what is above it is faster, never smaller.
    let old: [(u32, u32, f32); 9] = [
        (3_000_000, 1920, 20.0),
        (2_200_000, 1920, 20.0),
        (1_600_000, 1920, 20.0),
        (1_150_000, 1440, 20.0),
        (800_000, 1440, 15.0),
        (550_000, 1280, 15.0),
        (380_000, 1280, 10.0),
        (260_000, 960, 10.0),
        (170_000, 960, 6.0),
    ];
    let top = unsteered(&SCREEN_LADDER);
    assert_eq!(SCREEN_LADDER[top], SCREEN_UNSTEERED);
    assert_eq!(top, SCREEN_LADDER.len() - old.len());
    for (rung, (bitrate, width, fps)) in SCREEN_LADDER[top..].iter().zip(old) {
        assert_eq!((rung.bitrate, rung.width, rung.fps), (bitrate, width, fps));
    }
    for pair in SCREEN_LADDER[..=top].windows(2) {
        assert!(pair[0].bitrate > pair[1].bitrate && pair[0].fps >= pair[1].fps);
        assert_eq!(pair[0].width, SCREEN_UNSTEERED.width);
    }
    // The camera's ladder has no such rung: nobody steering it means its best, as ever.
    assert_eq!(unsteered(&CAMERA_LADDER), 0);
}
