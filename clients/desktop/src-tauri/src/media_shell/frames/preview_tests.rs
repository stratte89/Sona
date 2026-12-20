//! The user's own previews: how wide they go, when they go, and what their acknowledgements
//! say about the page.

use super::*;

const MS: Duration = Duration::from_millis(1);

const HD: (usize, usize) = (1920, 1080);

#[test]
fn previews_are_sized_by_their_tile_and_go_one_at_a_time_once_acknowledged() {
    let mut f = Frames::new();
    let t0 = Instant::now();
    // Before the page has said anything: today's size, unmetered.
    assert_eq!(f.preview_width(102, HD), PREVIEW_W);
    for k in 0..5 {
        assert!(
            f.preview_reserve(t0 + k * 100 * MS, 102),
            "an old page is never waited for"
        );
    }
    // The room — the less of its width and its height at the frame's shape — within
    // 160..=1280 (480 on Android).
    let top = if cfg!(target_os = "android") {
        PREVIEW_W
    } else {
        1280
    };
    for (room, want) in [
        ((1000, 600), 1000),
        ((2560, 1440), top),
        ((100, 50), 160),
        ((480, 270), 480),
        ((2400, 600), 1066.min(top)), // wide and short: its height decides
    ] {
        f.room(102, room, Some(true)); // a preview has no use for the word
        assert_eq!(f.preview_width(102, HD), want, "{room:?}");
    }
    // A portrait share in a landscape tile: as wide as the tile's height lets it be, not
    // the tile's width (which was 1280×2276, 4.4 MB a preview).
    f.room(102, (1280, 720), None);
    assert_eq!(f.preview_width(102, (1440, 2560)), 405);
    // The first acknowledgement: from now on, one at a time.
    f.acked(t0, 102, Some((900, 600)), None);
    assert_eq!(f.preview_width(102, HD), 900.min(top));
    assert!(f.preview_reserve(t0 + 100 * MS, 102));
    assert!(
        !f.preview_reserve(t0 + 200 * MS, 102),
        "skipped, the last not acknowledged"
    );
    f.acked(t0 + 250 * MS, 102, None, None);
    assert!(f.preview_reserve(t0 + 300 * MS, 102));
    // A lost acknowledgement holds it for a second, no more.
    assert!(!f.preview_reserve(t0 + 1200 * MS, 102));
    assert!(f.preview_reserve(t0 + 1300 * MS, 102));
    // A preview that never went gives its slot back.
    f.preview_release(102);
    assert!(f.preview_reserve(t0 + 1400 * MS, 102));
    // A rebound channel owes nothing.
    f.reset(t0 + 1500 * MS);
    assert!(f.preview_reserve(t0 + 1500 * MS, 102));
    // The camera's preview is its own: still unmetered, still today's size.
    assert!(f.preview_reserve(t0, 101) && f.preview_reserve(t0, 101));
    assert_eq!(f.preview_width(101, (640, 480)), PREVIEW_W);
    // Previews never touch the peer tracks' credit.
    assert_eq!(f.in_flight, [0; TRACKS]);
    // A new call starts over: today's size, unmetered.
    f.new_call();
    assert_eq!(f.preview_width(102, HD), PREVIEW_W);
    assert!(f.preview_reserve(t0 + 1600 * MS, 102) && f.preview_reserve(t0 + 1600 * MS, 102));
}

#[test]
fn a_wedged_channel_carrying_only_previews_is_noticed() {
    // We share, the peer sends no video: previews are all that flows. A page that has
    // acknowledged them and then stops taking anything is asked to rebind, as it would be
    // over peer frames …
    let mut f = Frames::new();
    let t0 = Instant::now();
    assert!(f.preview_reserve(t0, 102));
    f.acked(t0 + 10 * MS, 102, Some((1280, 720)), None);
    let mut asked = None;
    for k in 1..60u32 {
        let at = t0 + k * 100 * MS;
        f.preview_reserve(at, 102);
        if f.take().1 && asked.is_none() {
            asked = Some(k * 100);
        }
    }
    let asked = asked.expect("never asked to rebind");
    assert!((2000..=2500).contains(&asked), "asked at {asked} ms");
    // … while previews it does acknowledge keep it from ever being called stuck.
    let mut f = Frames::new();
    for k in 0..36000u32 {
        let at = t0 + k * 100 * MS;
        if f.preview_reserve(at, 102) {
            f.acked(at + 30 * MS, 102, None, None);
        }
        assert!(!f.take().1, "asked at {} ms", k * 100);
    }
    // And a page that never acknowledges a preview (one from before they were) is never
    // called stuck for it, in an hour of them.
    let mut f = Frames::new();
    for k in 0..36000u32 {
        assert!(f.preview_reserve(t0 + k * 100 * MS, 102));
        assert!(!f.take().1);
    }
}
