use super::*;

const FULLSCREEN: Option<(u32, u32)> = Some((2560, 1440));
const MS: Duration = Duration::from_millis(1);

/// A peer track as the sink and the page see it, on a clock the test owns: frames arrive
/// every `interval`, the page takes `service(width)` to paint each one (one at a time, in
/// order), and at most two are in flight — the same credit as `frames`.
struct Rig {
    g: Governor,
    t0: Instant,
    now: Duration,
    native: (usize, usize),
    room: Option<(u32, u32)>,
    /// When each frame in flight will be acknowledged.
    in_flight: VecDeque<Duration>,
    page_free: Duration,
    sent: u64,
    refused: u64,
    raised_at_ms: Vec<u64>,
    lowered_at_ms: Vec<u64>,
    retries: Vec<Duration>,
    widths: Vec<usize>,
}

impl Rig {
    fn new(native: (usize, usize), room: Option<(u32, u32)>) -> Rig {
        Rig {
            g: Governor::new(),
            t0: Instant::now(),
            now: Duration::ZERO,
            native,
            room,
            in_flight: VecDeque::new(),
            page_free: Duration::ZERO,
            sent: 0,
            refused: 0,
            raised_at_ms: vec![],
            lowered_at_ms: vec![],
            retries: vec![],
            widths: vec![],
        }
    }

    fn at(&self, d: Duration) -> Instant {
        self.t0 + d
    }

    fn note(&mut self, c: Option<Change>, at: Duration) {
        match c {
            Some(Change::Raised(_)) => self.raised_at_ms.push(at.as_millis() as u64),
            Some(Change::Lowered { retry_in, .. }) => {
                self.lowered_at_ms.push(at.as_millis() as u64);
                self.retries.push(retry_in);
            }
            None => {}
        }
    }

    /// Run for `secs` at one frame per `interval`, with the page taking `service(width)`.
    fn run(&mut self, secs: u64, interval: Duration, service: impl Fn(usize) -> Duration) {
        let end = self.now + Duration::from_secs(secs);
        while self.now < end {
            // Acknowledgements due before this frame.
            while let Some(&due) = self.in_flight.front() {
                if due > self.now {
                    break;
                }
                self.in_flight.pop_front();
                let c = self.g.acked(self.at(due), self.room);
                self.note(c, due);
            }
            let now = self.now;
            self.g.offered(self.at(now), self.native.0, self.native.1);
            if self.in_flight.len() >= 2 {
                self.refused += 1;
                let c = self.g.refused(self.at(now));
                self.note(c, now);
            } else {
                let (w, c) = self.g.width(self.at(now));
                self.note(c, now);
                self.g.sent(self.at(now), w);
                let start = self.page_free.max(now);
                self.page_free = start + service(w);
                self.in_flight.push_back(self.page_free);
                self.sent += 1;
                self.widths.push(w);
            }
            self.now += interval;
        }
    }

    fn last_width(&self) -> usize {
        *self.widths.last().unwrap()
    }
}

/// A page whose cost is proportional to the frame's area: `ms_at_1280` for a 1280×720.
fn page(ms_at_1280: f64) -> impl Fn(usize) -> Duration {
    move |w| {
        let area = (w * w) as f64 / (1280.0 * 1280.0);
        Duration::from_secs_f64(ms_at_1280 * area / 1000.0)
    }
}

const FPS20: Duration = Duration::from_millis(50);
const FPS30: Duration = Duration::from_micros(33_333);

#[test]
fn starts_at_the_cap_and_lifts_it_when_the_page_keeps_up() {
    // Measured in the rig with binary IPC: 8 ms for a 1280 frame, 17 ms for a 1920 one.
    let mut r = Rig::new((1920, 1080), FULLSCREEN);
    r.run(3, FPS20, page(8.0));
    assert_eq!(
        r.last_width(),
        BASE_W,
        "not before it has been clean for a while"
    );
    r.run(10, FPS20, page(8.0));
    assert_eq!(
        r.last_width(),
        1920,
        "a fast page with a large tile gets the full stream"
    );
    assert_eq!(r.raised_at_ms.len(), 1);
    let up = r.raised_at_ms[0];
    assert!(
        (5000..=6000).contains(&up),
        "raised after {up} ms; expected just after 5 s"
    );
    // And it stays there.
    r.run(300, FPS20, page(8.0));
    assert_eq!(r.last_width(), 1920);
    assert!(r.lowered_at_ms.is_empty());
    assert_eq!(r.refused, 0);
}

#[test]
fn a_page_that_is_busy_at_the_cap_is_not_raised() {
    // 1280 at 30 fps measured 32 ms per acknowledgement against a 33 ms interval.
    let mut r = Rig::new((1920, 1080), FULLSCREEN);
    r.run(120, FPS30, page(30.0));
    assert!(r.raised_at_ms.is_empty(), "raised at {:?}", r.raised_at_ms);
    assert!(r.widths.iter().all(|&w| w == BASE_W));
}

#[test]
fn refusals_at_the_larger_size_put_the_cap_back_promptly() {
    // Fine at 1280 (10 ms), hopeless at 1920 (22.5 ms × 2.25 → 80 ms against 50 ms frames):
    // the measured 1920-at-20-fps case, which refused 4 frames a second.
    let mut r = Rig::new((1920, 1080), FULLSCREEN);
    r.run(6, FPS20, |w| if w > BASE_W { 80 * MS } else { 10 * MS });
    assert_eq!(r.raised_at_ms.len(), 1);
    assert_eq!(r.lowered_at_ms.len(), 1);
    let noticed = r.lowered_at_ms[0] - r.raised_at_ms[0];
    assert!(noticed <= 700, "took {noticed} ms to notice");
    assert_eq!(r.last_width(), BASE_W);
}

#[test]
fn slow_acknowledgements_at_the_larger_size_put_the_cap_back() {
    // Keeps up (no refusals: 45 ms against 50 ms frames) but only just — the page would
    // be doing nothing else.
    let mut r = Rig::new((1920, 1080), FULLSCREEN);
    r.run(6, FPS20, |w| if w > BASE_W { 45 * MS } else { 8 * MS });
    r.run(2, FPS20, |w| if w > BASE_W { 45 * MS } else { 8 * MS });
    assert_eq!(r.raised_at_ms.len(), 1);
    assert_eq!(r.lowered_at_ms.len(), 1, "never lowered");
    assert_eq!(
        r.refused, 0,
        "lowered on latency, before any frame was lost"
    );
    let noticed = r.lowered_at_ms[0] - r.raised_at_ms[0];
    assert!(noticed <= 500, "took {noticed} ms to notice");
}

#[test]
fn one_pause_or_one_refusal_does_not_put_the_cap_back() {
    let mut g = Governor::new();
    let t0 = Instant::now();
    let mut t = Duration::ZERO;
    // Clean at the cap, then raised.
    for _ in 0..120 {
        g.offered(t0 + t, 1920, 1080);
        let (w, _) = g.width(t0 + t);
        g.sent(t0 + t, w);
        g.acked(t0 + t + 8 * MS, FULLSCREEN);
        t += 50 * MS;
    }
    assert_eq!(g.ceiling(), 1920);
    // One acknowledgement 200 ms late (a garbage-collection pause), the rest quick.
    for i in 0..20 {
        g.offered(t0 + t, 1920, 1080);
        let (w, _) = g.width(t0 + t);
        g.sent(t0 + t, w);
        let lat = if i == 3 { 200 * MS } else { 15 * MS };
        assert_eq!(g.acked(t0 + t + lat, FULLSCREEN), None);
        t += 50 * MS;
    }
    // One refusal (the sender's burst after a stall).
    assert_eq!(g.refused(t0 + t), None);
    t += 3000 * MS;
    // Another, well after the first.
    assert_eq!(g.refused(t0 + t), None);
    assert_eq!(g.ceiling(), 1920);
}

#[test]
fn a_page_that_cannot_carry_the_larger_size_settles_at_the_cap() {
    // An hour against a page that can never do 1920 at 20 fps.
    let mut r = Rig::new((1920, 1080), FULLSCREEN);
    r.run(3600, FPS20, |w| if w > BASE_W { 80 * MS } else { 10 * MS });
    let tries = r.raised_at_ms.len();
    // 15, 30, 60, 120, 240 s, then every 320 s (each plus a 5 s clean run): about 15.
    assert!((10..=16).contains(&tries), "{tries} attempts in an hour");
    assert_eq!(r.lowered_at_ms.len(), tries, "every attempt was given up");
    // The waits between attempts grow, then stop growing at the cap.
    let gaps: Vec<u64> = r
        .raised_at_ms
        .windows(2)
        .map(|p| (p[1] - p[0]) / 1000)
        .collect();
    assert!(gaps.windows(2).all(|p| p[1] >= p[0]), "waits {gaps:?}");
    assert!(*gaps.last().unwrap() >= 320, "waits {gaps:?}");
    // Each attempt costs well under a second at the larger size.
    for (up, down) in r.raised_at_ms.iter().zip(&r.lowered_at_ms) {
        assert!(down - up <= 700, "an attempt lasted {} ms", down - up);
    }
}

#[test]
fn never_fewer_frames_than_the_fixed_cap_beyond_noticing() {
    // The same page, the same hour, with the governor and with today's fixed 1280.
    type Cost = Box<dyn Fn(usize) -> Duration>;
    let cases: [(&str, Cost); 3] = [
        ("capable", Box::new(page(8.0))),
        (
            "hopeless at 1920",
            Box::new(|w| if w > BASE_W { 80 * MS } else { 10 * MS }),
        ),
        (
            "keeps up at 1920, only just",
            Box::new(|w| if w > BASE_W { 48 * MS } else { 15 * MS }),
        ),
    ];
    for (name, cost) in cases {
        let mut gov = Rig::new((1920, 1080), FULLSCREEN);
        gov.run(3600, FPS20, &*cost);
        let mut fixed = Rig::new((1920, 1080), Some((1280, 720)));
        fixed.run(3600, FPS20, &*cost);
        assert!(fixed.widths.iter().all(|&w| w == BASE_W));
        assert!(!gov.raised_at_ms.is_empty(), "{name}: never tried");
        let lost = fixed.sent.saturating_sub(gov.sent); // A few frames per failed attempt, at most.
        assert!(
            lost <= 4 * gov.lowered_at_ms.len() as u64,
            "{name}: {lost} frames fewer than the fixed cap over {} attempts",
            gov.lowered_at_ms.len()
        );
    }
}

#[test]
fn a_tile_never_gets_more_than_it_shows() {
    let fast = page(5.0);
    // A tile in the call layout, 900 device pixels wide: stays at the cap however fast.
    let mut r = Rig::new((1920, 1080), Some((900, 700)));
    r.run(60, FPS20, &fast);
    assert!(r.widths.iter().all(|&w| w == BASE_W));
    assert!(r.raised_at_ms.is_empty());
    // 1500×844: one step up from what it needs, not the stream's full width.
    let mut r = Rig::new((1920, 1080), Some((1500, 844)));
    r.run(60, FPS20, &fast);
    assert_eq!(r.last_width(), 1600);
    // A wide but short tile is limited by its height: 2400×700 shows 1244×700.
    let mut r = Rig::new((1920, 1080), Some((2400, 700)));
    r.run(60, FPS20, &fast);
    assert_eq!(r.last_width(), BASE_W);
    // The page did not say (an older page): taken as large.
    let mut r = Rig::new((1920, 1080), None);
    r.run(60, FPS20, &fast);
    assert_eq!(r.last_width(), 1920);
}

#[test]
fn a_tile_going_fullscreen_steps_up_and_coming_back_steps_down() {
    let fast = page(5.0);
    let mut r = Rig::new((1920, 1080), Some((1000, 600)));
    r.run(30, FPS20, &fast);
    assert_eq!(r.last_width(), BASE_W);
    // Fullscreen: it has been clean all along, so the next frame is full size.
    r.room = FULLSCREEN;
    r.run(1, FPS20, &fast);
    assert_eq!(r.last_width(), 1920);
    // Back into the call layout: the very next frames are the cap again.
    r.room = Some((1000, 600));
    r.run(1, FPS20, &fast);
    assert_eq!(r.last_width(), BASE_W);
    assert!(
        r.lowered_at_ms.is_empty(),
        "not a failure, just a smaller tile"
    );
}

#[test]
fn a_stream_no_wider_than_the_cap_is_left_alone() {
    // The camera (640×480 from the sender), or a share the sender has narrowed.
    for native in [(640, 480), (1280, 720), (960, 540)] {
        let mut r = Rig::new(native, FULLSCREEN);
        r.run(60, FPS30, page(5.0));
        assert!(r.widths.iter().all(|&w| w == native.0), "{native:?}");
        assert!(r.raised_at_ms.is_empty());
    }
    // A raised stream never goes past its own width or MAX_W.
    let mut r = Rig::new((1440, 810), FULLSCREEN);
    r.run(30, FPS20, page(5.0));
    assert_eq!(r.last_width(), 1440);
    let mut r = Rig::new((2560, 1440), FULLSCREEN);
    r.run(30, FPS20, page(5.0));
    assert_eq!(r.last_width(), MAX_W);
}

#[test]
fn reset_forgets_the_raise_and_the_backoff() {
    let mut r = Rig::new((1920, 1080), FULLSCREEN);
    // Fail twice: the next wait is 60 s.
    r.run(40, FPS20, |w| if w > BASE_W { 80 * MS } else { 10 * MS });
    assert_eq!(r.lowered_at_ms.len(), 2);
    // A rebind of the channel or the track going off.
    r.g.reset();
    r.in_flight.clear();
    r.page_free = r.now;
    let from = r.now;
    r.run(10, FPS20, page(8.0));
    assert_eq!(
        r.last_width(),
        1920,
        "raised on the first clean run, no wait"
    );
    let up = *r.raised_at_ms.last().unwrap() - from.as_millis() as u64;
    assert!(up <= 6000, "{up} ms");
    // And a raise in progress goes with a reset.
    r.g.reset();
    let t = r.at(r.now);
    r.g.offered(t, 1920, 1080);
    assert_eq!(r.g.width(t).0, BASE_W);
}

#[test]
fn a_raise_that_held_for_a_minute_does_not_grow_the_wait() {
    let hopeless = |w: usize| if w > BASE_W { 80 * MS } else { 10 * MS };
    let mut r = Rig::new((1920, 1080), FULLSCREEN);
    // One failure: the wait after the next one would be 30 s.
    r.run(10, FPS20, hopeless);
    assert_eq!(r.retries, vec![BACKOFF_MIN]);
    // The page gets faster (something else on the machine stopped); the next raise
    // holds for two minutes, and then something gets in the way again.
    r.run(150, FPS20, page(8.0));
    assert_eq!(r.raised_at_ms.len(), 2);
    assert_eq!(r.lowered_at_ms.len(), 1);
    r.run(5, FPS20, hopeless);
    assert_eq!(r.retries, vec![BACKOFF_MIN, BACKOFF_MIN]);
    // Whereas two quick failures in a row double it.
    let mut r = Rig::new((1920, 1080), FULLSCREEN);
    r.run(40, FPS20, hopeless);
    assert_eq!(r.retries, vec![BACKOFF_MIN, BACKOFF_MIN * 2]);
}

#[test]
fn lost_acknowledgements_put_the_cap_back() {
    let mut r = Rig::new((1920, 1080), FULLSCREEN);
    r.run(10, FPS20, page(8.0));
    assert_eq!(r.last_width(), 1920);
    let t = r.at(r.now);
    assert!(matches!(r.g.lost(t), Some(Change::Lowered { .. })));
    r.g.offered(t, 1920, 1080);
    assert_eq!(r.g.width(t).0, BASE_W);
}

#[test]
fn an_acknowledgement_with_no_send_behind_it_changes_nothing() {
    // A stray ack (a page reloaded mid-frame, or a frame sent before a reset).
    let mut g = Governor::new();
    let t0 = Instant::now();
    assert_eq!(g.acked(t0, FULLSCREEN), None);
    g.offered(t0, 1920, 1080);
    assert_eq!(g.width(t0).0, BASE_W);
}
