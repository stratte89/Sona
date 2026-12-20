use super::small::THUMB_EVERY;
use super::*;

const MS: Duration = Duration::from_millis(1);
const FPS20: Duration = Duration::from_millis(50);
const FPS30: Duration = Duration::from_micros(33_333);
const FULLSCREEN: Option<(u32, u32)> = Some((2560, 1440));

/// The display path as `main` had it before thumbnails: the same governors and stall
/// watch, the credit exactly as `frames` kept it then, every peer frame governed. What a
/// large tile must still get, decision for decision.
struct Before {
    in_flight: [u32; TRACKS],
    since: [Option<Instant>; TRACKS],
    govs: [Governor; 2],
    stall: StallWatch,
    rebinds: u32,
}

impl Before {
    fn new() -> Before {
        Before {
            in_flight: [0; TRACKS],
            since: [None; TRACKS],
            govs: [Governor::new(), Governor::new()],
            stall: StallWatch::new(),
            rebinds: 0,
        }
    }
}

/// One way of deciding which peer frames go to the page, and how wide.
trait Display {
    /// A frame of `w`×`h` decoded for `track` at `now`: the width it went at, if it went.
    fn frame(&mut self, now: Instant, track: u8, w: usize, h: usize) -> Option<usize>;
    /// `thumb`: what the page says about the tile in the acknowledgement (a page from
    /// before thumbnails says nothing, which is the same as no).
    fn ack(&mut self, now: Instant, track: u8, room: Option<(u32, u32)>, thumb: bool);
    /// The page has been asked to rebind its channel since the last call.
    fn rebind(&mut self) -> bool;
    /// `call_tile_room`: the page says where the tile is, apart from any acknowledgement.
    /// There was no such thing before thumbnails; the room came with acknowledgements only.
    fn tile(&mut self, _track: u8, _room: (u32, u32), _thumb: bool) {}
}

/// What the scaler hands over when asked for `max` wide.
fn scaled(native: usize, max: usize) -> usize {
    if max >= native {
        native
    } else {
        max & !1
    }
}

impl Display for Before {
    fn frame(&mut self, now: Instant, track: u8, w: usize, h: usize) -> Option<usize> {
        let (i, g) = (track as usize, track as usize - 1);
        self.govs[g].offered(now, w, h);
        if self.in_flight[i] >= MAX_IN_FLIGHT {
            let waited = self.since[i].map_or(Duration::MAX, |t| now - t);
            if waited < ACK_TIMEOUT {
                for gov in &mut self.govs {
                    gov.refused(now);
                }
                return None;
            }
            self.in_flight[i] = 0;
            self.govs[g].lost(now);
            if self.stall.written_off(now) {
                self.rebinds += 1;
            }
        }
        if self.in_flight[i] == 0 {
            self.since[i] = Some(now);
        }
        self.in_flight[i] += 1;
        let width = scaled(w, self.govs[g].width(now).0);
        self.govs[g].sent(now, width);
        Some(width)
    }
    fn ack(&mut self, now: Instant, track: u8, room: Option<(u32, u32)>, _thumb: bool) {
        let i = track as usize;
        self.in_flight[i] = self.in_flight[i].saturating_sub(1);
        self.since[i] = Some(now);
        self.stall.acked();
        self.govs[i - 1].acked(now, room);
    }
    fn rebind(&mut self) -> bool {
        std::mem::take(&mut self.rebinds) > 0
    }
}

/// The real thing, called in the order `ShellSink::video` calls it.
impl Display for Frames {
    fn frame(&mut self, now: Instant, track: u8, w: usize, h: usize) -> Option<usize> {
        self.offered(now, track, w, h);
        match self.route(now, track) {
            Route::Skip => None,
            Route::Thumb(max) => {
                if !self.reserve(now, track, true) {
                    return None;
                }
                let width = scaled(w, max);
                self.sent(now, track, width, true);
                Some(width)
            }
            Route::Governed => {
                if !self.reserve(now, track, false) {
                    return None;
                }
                let width = scaled(w, self.width(now, track, w));
                self.sent(now, track, width, false);
                Some(width)
            }
        }
    }
    fn ack(&mut self, now: Instant, track: u8, room: Option<(u32, u32)>, thumb: bool) {
        self.acked(now, track, room, Some(thumb));
    }
    fn rebind(&mut self) -> bool {
        self.take().1
    }
    fn tile(&mut self, track: u8, room: (u32, u32), thumb: bool) {
        self.room(track, room, Some(thumb));
    }
}

/// One peer stream as the page has it.
struct Stream {
    track: u8,
    native: (usize, usize),
    interval: Duration,
    next: Duration,
    room: Option<(u32, u32)>,
    /// The page shows it as a thumbnail.
    thumb: bool,
    /// Added to every acknowledgement of this stream's frames without taking the page's
    /// time: a tile the page gets round to late.
    lag: Duration,
}

/// A page with one main thread: frames are painted one at a time in the order they were
/// sent, each taking `cost(width)`, and acknowledged when done.
struct Page<D: Display> {
    d: D,
    t0: Instant,
    now: Duration,
    streams: Vec<Stream>,
    cost: Box<dyn Fn(usize) -> Duration>,
    free_at: Duration,
    /// (due, order sent, track)
    acks: Vec<(Duration, u64, u8)>,
    seq: u64,
    /// The page stops acknowledging anything from this point.
    deaf_from: Option<Duration>,
    /// (µs, track, width) of every frame sent.
    sent: Vec<(u64, u8, usize)>,
    dropped: u64,
    rebinds: Vec<u64>,
}

impl<D: Display> Page<D> {
    fn new(d: D, cost: impl Fn(usize) -> Duration + 'static) -> Page<D> {
        Page {
            d,
            t0: Instant::now(),
            now: Duration::ZERO,
            streams: Vec::new(),
            cost: Box::new(cost),
            free_at: Duration::ZERO,
            acks: Vec::new(),
            seq: 0,
            deaf_from: None,
            sent: Vec::new(),
            dropped: 0,
            rebinds: Vec::new(),
        }
    }

    fn stream(mut self, track: u8, native: (usize, usize), interval: Duration) -> Self {
        self.streams.push(Stream {
            track,
            native,
            interval,
            next: self.now,
            room: None,
            thumb: false,
            lag: Duration::ZERO,
        });
        self
    }

    fn at(&self, d: Duration) -> Instant {
        self.t0 + d
    }

    fn set_room(&mut self, track: u8, room: Option<(u32, u32)>) {
        self.streams
            .iter_mut()
            .filter(|s| s.track == track)
            .for_each(|s| s.room = room);
    }

    /// The tile moved or changed role and the page said so at once (`call_tile_room`), as
    /// well as with the acknowledgements that follow.
    fn tile(&mut self, track: u8, room: (u32, u32), thumb: bool) {
        self.set_room(track, Some(room));
        self.streams
            .iter_mut()
            .filter(|s| s.track == track)
            .for_each(|s| s.thumb = thumb);
        self.d.tile(track, room, thumb);
    }

    fn set_lag(&mut self, track: u8, lag: Duration) {
        self.streams
            .iter_mut()
            .filter(|s| s.track == track)
            .for_each(|s| s.lag = lag);
    }

    fn room_of(&self, track: u8) -> (Option<(u32, u32)>, bool) {
        self.streams
            .iter()
            .find(|s| s.track == track)
            .map_or((None, false), |s| (s.room, s.thumb))
    }

    /// Acknowledge everything due by `until`, in order.
    fn deliver_acks(&mut self, until: Duration) {
        self.acks.sort_by_key(|&(due, seq, _)| (due, seq));
        while let Some(&(due, _, track)) = self.acks.first() {
            if due > until {
                break;
            }
            self.acks.remove(0);
            if self.deaf_from.is_some_and(|t| due >= t) {
                continue;
            }
            let (room, thumb) = self.room_of(track);
            let at = self.at(due);
            self.d.ack(at, track, room, thumb);
        }
    }

    fn run(&mut self, secs: u64) {
        let end = self.now + Duration::from_secs(secs);
        loop {
            let Some(i) = (0..self.streams.len()).min_by_key(|&i| self.streams[i].next) else {
                return;
            };
            let now = self.streams[i].next;
            if now >= end {
                self.now = end;
                self.deliver_acks(end);
                return;
            }
            self.now = now;
            self.deliver_acks(now);
            let (track, (w, h), lag) = {
                let s = &self.streams[i];
                (s.track, s.native, s.lag)
            };
            let at = self.at(now);
            match self.d.frame(at, track, w, h) {
                Some(width) => {
                    let start = self.free_at.max(now);
                    self.free_at = start + (self.cost)(width);
                    self.acks.push((self.free_at + lag, self.seq, track));
                    self.seq += 1;
                    self.sent.push((now.as_micros() as u64, track, width));
                }
                None => self.dropped += 1,
            }
            if self.d.rebind() {
                self.rebinds.push(now.as_millis() as u64);
            }
            let interval = self.streams[i].interval;
            self.streams[i].next += interval;
        }
    }

    fn widths(&self, track: u8) -> Vec<usize> {
        self.sent
            .iter()
            .filter(|s| s.1 == track)
            .map(|s| s.2)
            .collect()
    }

    fn sends_of(&self, track: u8) -> Vec<(u64, usize)> {
        self.sent
            .iter()
            .filter(|s| s.1 == track)
            .map(|s| (s.0, s.2))
            .collect()
    }
}

/// A page whose cost is proportional to the frame's area: `ms_at_1280` for a 1280×720.
fn page(ms_at_1280: f64) -> impl Fn(usize) -> Duration {
    move |w| {
        let area = (w * w) as f64 / (1280.0 * 1280.0);
        Duration::from_secs_f64(ms_at_1280 * area / 1000.0)
    }
}

fn hopeless(w: usize) -> Duration {
    if w > BASE_W {
        80 * MS
    } else {
        10 * MS
    }
}

fn only_just(w: usize) -> Duration {
    if w > BASE_W {
        48 * MS
    } else {
        15 * MS
    }
}

type Cost = fn(usize) -> Duration;
/// A page's cost per frame, by the frame's width.
type PageCost = Box<dyn Fn(usize) -> Duration>;

fn costs() -> Vec<(&'static str, PageCost, Duration)> {
    vec![
        ("capable", Box::new(page(8.0)), FPS20),
        ("hopeless at 1920", Box::new(hopeless as Cost), FPS20),
        ("only just at 1920", Box::new(only_just as Cost), FPS20),
        ("busy at the cap, 30 fps", Box::new(page(30.0)), FPS30),
    ]
}

#[test]
fn a_large_tile_takes_exactly_the_road_it_took_before() {
    // Every decision for a stream shown large — refused, written off, how wide, when
    // raised and when given up — the same as before there were thumbnails: one share, and
    // a camera and a share together, over every page, room and frame rate in the governor's
    // own tests, ten minutes each. Small rooms included: a stream the page does not call a
    // thumbnail is large however little room it has (the share being watched in a narrow
    // window, or on a small phone). Healthy pages: one that takes nothing at all for two
    // write-offs running is sent a trickle instead (see the test after the deaf page's),
    // which `main` did not do, and none of these pages ever does that.
    let rooms = [
        FULLSCREEN,
        Some((900, 700)),
        Some((1500, 844)),
        Some((2400, 700)),
        Some((641, 400)),
        Some((640, 360)),
        Some((300, 170)),
        Some((160, 90)),
        None,
    ];
    // What the runs went through between them, so a quiet pass is not mistaken for a
    // thorough one: raises, raises given up, frames refused.
    let (mut raised, mut given_up, mut refused) = (0, 0, 0);
    for room in rooms {
        for (name, cost, fps) in costs() {
            let cost: std::rc::Rc<dyn Fn(usize) -> Duration> = cost.into();
            let run = |two: bool| {
                let (c1, c2) = (cost.clone(), cost.clone());
                let mut before =
                    Page::new(Before::new(), move |w| c1(w)).stream(2, (1920, 1080), fps);
                let mut after =
                    Page::new(Frames::new(), move |w| c2(w)).stream(2, (1920, 1080), fps);
                if two {
                    before = before.stream(1, (640, 480), FPS30);
                    after = after.stream(1, (640, 480), FPS30);
                }
                for p in [&mut before.streams, &mut after.streams] {
                    p.iter_mut().for_each(|s| s.room = room);
                }
                before.run(600);
                after.run(600);
                (before, after)
            };
            for two in [false, true] {
                let (before, after) = run(two);
                assert!(
                    before.sent == after.sent,
                    "{name}, room {room:?}, two streams: {two}: the sends differ"
                );
                assert_eq!(before.dropped, after.dropped, "{name}, {room:?}, {two}");
                assert_eq!(before.rebinds, after.rebinds, "{name}, {room:?}, {two}");
                let widths = after.widths(2);
                assert!(widths.iter().all(|&w| w >= BASE_W));
                raised += widths.windows(2).filter(|p| p[1] > p[0]).count();
                given_up += widths.windows(2).filter(|p| p[1] < p[0]).count();
                refused += after.dropped;
            }
        }
    }
    assert!(
        raised > 50 && given_up > 30 && refused > 1000,
        "{raised} {given_up} {refused}"
    );
}

#[test]
fn a_tile_that_moves_between_large_sizes_is_followed_as_before() {
    // Fullscreen and back, a few times, the room arriving with acknowledgements as it
    // always has: the same sends either way.
    let mut before = Page::new(Before::new(), page(5.0)).stream(2, (1920, 1080), FPS20);
    let mut after = Page::new(Frames::new(), page(5.0)).stream(2, (1920, 1080), FPS20);
    for (secs, room) in [
        (30, (1000, 600)),
        (20, (2560, 1440)),
        (20, (1000, 600)),
        (40, (1500, 844)),
    ] {
        before.set_room(2, Some(room));
        after.set_room(2, Some(room));
        before.run(secs);
        after.run(secs);
    }
    assert_eq!(before.sent, after.sent);
    assert!(after.widths(2).contains(&1920) && after.widths(2).contains(&1600));
}

#[test]
fn a_small_tile_gets_a_small_picture_ten_times_a_second() {
    // The smallest of 320, 480 and 640 that covers the tile, the stream's own shape kept,
    // never more than ten a second — from a 30, 60, 20 or 25 fps stream alike.
    let cases = [
        (160, 320),
        (300, 320),
        (320, 320),
        (321, 480),
        (480, 480),
        (500, 640),
        (640, 640),
        // A corner bubble on a dense screen is wider than any thumbnail size: the widest.
        (800, 640),
    ];
    for (room_w, want) in cases {
        for interval in [FPS30, Duration::from_micros(16_667), FPS20, 40 * MS] {
            let mut p = Page::new(Frames::new(), page(8.0)).stream(2, (1920, 1080), interval);
            p.tile(2, (room_w, room_w * 9 / 16), true);
            p.run(60);
            let widths = p.widths(2);
            assert!(
                widths.iter().all(|&w| w == want),
                "room {room_w}: {widths:?}"
            );
            // Never more than ten a second: no two closer than 80 ms (a turn, less the
            // slack either side of it), and any hundred and one a full ten seconds apart.
            let times: Vec<u64> = p.sends_of(2).iter().map(|s| s.0).collect();
            for w in times.windows(2) {
                assert!(
                    w[1] - w[0] >= 80_000,
                    "{interval:?}: {} µs apart",
                    w[1] - w[0]
                );
            }
            for w in times.windows(101) {
                assert!(
                    w[100] - w[0] >= 9_980_000,
                    "{interval:?}: 101 in {} µs",
                    w[100] - w[0]
                );
            }
            // And not much fewer: a 20 fps or faster stream gives ten.
            if interval <= FPS20 {
                assert!(
                    times.len() >= 590,
                    "{interval:?}: {} in a minute",
                    times.len()
                );
            }
        }
    }
    // A stream narrower than the thumbnail goes at its own size, not stretched.
    let mut p = Page::new(Frames::new(), page(8.0)).stream(1, (240, 320), FPS30);
    p.tile(1, (600, 400), true);
    p.run(5);
    assert!(p.widths(1).iter().all(|&w| w == 240));
}

#[test]
fn a_small_tile_is_a_thumbnail_only_when_the_page_says_so() {
    // The share being watched in a narrow window: 600 device pixels across, and the page
    // says it is the large one. Every frame, at the governed width — what `main` sent it.
    let mut p = Page::new(Frames::new(), page(8.0)).stream(2, (1920, 1080), FPS30);
    p.tile(2, (600, 338), false);
    p.run(10);
    assert!(p.widths(2).iter().all(|&w| w == BASE_W));
    assert!(p.sent.len() > 290);
    // A page that says nothing (from before thumbnails, or one that left the word out) is
    // never throttled, whatever room it reports — on the room command or the acks.
    let mut f = Frames::new();
    let t0 = Instant::now();
    f.room(2, (160, 90), None);
    for k in 0..10 {
        let at = t0 + k * FPS30;
        assert_eq!(f.frame(at, 2, 1920, 1080), Some(BASE_W));
        f.acked(at + MS, 2, Some((160, 90)), None);
    }
    // The word given with the room, then an acknowledgement without it: the newest wins,
    // and absent is no.
    f.room(2, (160, 90), Some(true));
    assert_eq!(f.frame(t0 + 400 * MS, 2, 1920, 1080), Some(320));
    f.acked(t0 + 401 * MS, 2, Some((160, 90)), None);
    assert_eq!(f.frame(t0 + 433 * MS, 2, 1920, 1080), Some(BASE_W));
}

#[test]
fn a_slow_thumbnail_does_not_shrink_the_large_stream() {
    // The share being watched, fullscreen, on a page that can carry it at 1920; the
    // camera beside it in a 300-px tile that the page gets round to late — a quarter of a
    // second per frame, so it is refused all the time. Before, the camera's refusals
    // counted against the share, which never got its full size.
    let with_slow_thumb = |thumbs: bool| {
        let mut p = Page::new(Frames::new(), page(8.0)).stream(2, (1920, 1080), FPS20);
        p.tile(2, (2560, 1440), false);
        if thumbs {
            p = p.stream(1, (1920, 1080), FPS30);
            p.tile(1, (300, 170), true);
            p.set_lag(1, 250 * MS);
        }
        p.run(300);
        p
    };
    let alone = with_slow_thumb(false);
    let beside = with_slow_thumb(true);
    assert!(
        beside.dropped > 100,
        "the thumbnail was refused: {}",
        beside.dropped
    );
    assert_eq!(alone.widths(2).last(), Some(&1920));
    // Not just the same size in the end: the same frames, at the same widths, at the same
    // moments — the share cannot tell the thumbnail is there.
    assert_eq!(alone.sends_of(2), beside.sends_of(2));

    // The same page before, with the camera's tile at its old full size: the share is
    // held back by refusals that were the camera's.
    let mut before = Page::new(Before::new(), page(8.0))
        .stream(2, (1920, 1080), FPS20)
        .stream(1, (1920, 1080), FPS30);
    before.set_room(2, FULLSCREEN);
    before.set_room(1, Some((300, 170)));
    before.set_lag(1, 250 * MS);
    before.run(300);
    assert!(
        before.widths(2).iter().all(|&w| w == BASE_W),
        "before thumbnails, the slow tile kept the share at the cap"
    );
}

#[test]
fn a_thumbnails_quick_acknowledgements_raise_nothing() {
    // A minute as a thumbnail on a fast page — every frame acknowledged in well under a
    // millisecond — then made the large one, fullscreen. The first frames are the cap:
    // the raise waits for its own clean run at the large size, as it would for a stream
    // just switched on.
    let mut p = Page::new(Frames::new(), page(8.0)).stream(2, (1920, 1080), FPS20);
    p.tile(2, (160, 90), true);
    p.run(60);
    assert!(p.widths(2).iter().all(|&w| w == 320));
    let switched = p.now.as_micros() as u64;
    p.tile(2, (2560, 1440), false); // the viewer makes it the large one
    p.run(30);
    let large: Vec<(u64, usize)> = p
        .sends_of(2)
        .into_iter()
        .filter(|s| s.0 >= switched)
        .collect();
    // The very next frame is the large one.
    assert_eq!(large[0], (switched, BASE_W));
    let raised = large
        .iter()
        .find(|s| s.1 > BASE_W)
        .expect("raised in the end")
        .0;
    assert!(
        raised - switched >= 5_000_000,
        "raised {} µs after the switch, on the thumbnail's acknowledgements",
        raised - switched
    );
    assert_eq!(large.last().unwrap().1, 1920);
}

#[test]
fn thumbnails_never_look_like_a_stalled_page() {
    // Both streams down to the corner bubble for an hour, one of them a still share
    // sending a frame every two seconds: frames are few, and the page takes every one.
    let mut p = Page::new(Frames::new(), page(8.0))
        .stream(1, (640, 480), FPS30)
        .stream(2, (1920, 1080), 2000 * MS);
    p.tile(1, (160, 90), true);
    p.tile(2, (160, 90), true);
    p.run(3600);
    assert!(p.rebinds.is_empty(), "asked to rebind at {:?}", p.rebinds);
    // A page slow to get round to them (half a second each) is still not stuck.
    let mut p = Page::new(Frames::new(), page(8.0)).stream(2, (1920, 1080), FPS30);
    p.tile(2, (160, 90), true);
    p.set_lag(2, 500 * MS);
    p.run(3600);
    assert!(p.rebinds.is_empty(), "asked to rebind at {:?}", p.rebinds);
}

#[test]
fn a_page_that_stops_taking_thumbnails_is_still_asked_to_rebind() {
    // With the stage collapsed, thumbnails may be all that flows: a page that has stopped
    // taking frames must still be noticed.
    let mut p = Page::new(Frames::new(), page(8.0)).stream(2, (1920, 1080), FPS30);
    p.tile(2, (160, 90), true);
    p.run(10);
    p.deaf_from = Some(p.now);
    p.run(10);
    let first = *p.rebinds.first().expect("asked to rebind");
    assert!(
        (11_000..=13_500).contains(&first),
        "asked at {first} ms; stopped at 10 000"
    );
}

#[test]
fn a_thumbnail_written_off_leaves_the_large_size_alone() {
    // The share is raised; the camera thumbnail's acknowledgements go missing for long
    // enough to be written off. Only the governor of the frames that were lost is told.
    let mut f = Frames::new();
    let t0 = Instant::now();
    let mut t = Duration::ZERO;
    f.room(2, (2560, 1440), Some(false));
    for _ in 0..200 {
        f.frame(t0 + t, 2, 1920, 1080);
        f.ack(t0 + t + 8 * MS, 2, FULLSCREEN, false);
        t += FPS20;
    }
    assert_eq!(f.frame(t0 + t, 2, 1920, 1080), Some(1920));
    f.ack(t0 + t + 8 * MS, 2, FULLSCREEN, false);
    f.room(1, (300, 170), Some(true));
    for k in 0..40 {
        // Camera thumbnails, never acknowledged.
        f.frame(t0 + t + k * FPS30, 1, 1920, 1080);
    }
    t += 40 * FPS30;
    assert_eq!(f.frame(t0 + t, 2, 1920, 1080), Some(1920));
    assert!(
        f.take()
            .0
            .iter()
            .all(|n| !matches!(n, Note::Governor(2, Change::Lowered { .. }))),
        "the share was lowered for the camera's lost thumbnails"
    );
}

#[test]
fn leaving_a_thumbnail_shows_the_next_frame_large() {
    let mut f = Frames::new();
    let t0 = Instant::now();
    f.room(2, (300, 170), Some(true));
    assert_eq!(f.frame(t0, 2, 1920, 1080), Some(320));
    f.ack(t0 + MS, 2, Some((300, 170)), true);
    // The viewer clicks it: the next decoded frame, 33 ms later, is full size — no
    // waiting for the thumbnail's turn.
    f.room(2, (1600, 900), Some(false));
    assert_eq!(f.frame(t0 + 33 * MS, 2, 1920, 1080), Some(BASE_W));
    // And back: a thumbnail again at its next turn, a tenth of a second after the last.
    f.room(2, (300, 170), Some(true));
    assert_eq!(f.frame(t0 + 66 * MS, 2, 1920, 1080), None);
    assert_eq!(f.frame(t0 + 100 * MS, 2, 1920, 1080), Some(320));
    // The large frame is acknowledged, the thumbnail still being painted when the tile is
    // clicked again: the large frame still goes, there is credit for it.
    f.ack(t0 + 110 * MS, 2, Some((1600, 900)), false);
    f.room(2, (1600, 900), Some(false));
    assert_eq!(f.frame(t0 + 133 * MS, 2, 1920, 1080), Some(BASE_W));
    // Down to the corner bubble: a big tile on a dense screen, but the page says it is the
    // bubble's — the widest thumbnail, at its turn. And out again (the bubble expanded):
    // the very next decoded frame is the governed one, at full size.
    f.ack(t0 + 140 * MS, 2, Some((1600, 900)), false);
    f.room(2, (820, 460), Some(true));
    assert_eq!(f.frame(t0 + 200 * MS, 2, 1920, 1080), Some(640));
    f.ack(t0 + 201 * MS, 2, Some((820, 460)), true);
    f.room(2, (1600, 900), Some(false));
    assert_eq!(f.frame(t0 + 233 * MS, 2, 1920, 1080), Some(BASE_W));
    let notes = f.take().0;
    assert_eq!(
        notes,
        vec![
            Note::Thumb(2, Some(320)),
            Note::Thumb(2, None),
            Note::Thumb(2, Some(320)),
            Note::Thumb(2, None),
            Note::Thumb(2, Some(640)),
            Note::Thumb(2, None),
        ]
    );
}

#[test]
fn a_thumbnails_turns_are_ten_a_second_whatever_the_jitter() {
    let mut lane = Lane::new();
    let t0 = Instant::now();
    let mut sent = 0;
    // A 30 fps stream whose frames arrive up to 8 ms either side of their time.
    for k in 0..3000u64 {
        let jitter = Duration::from_millis((k * 7919) % 16);
        let at = t0 + Duration::from_micros(k * 33_333) + jitter;
        if lane.due(at) {
            lane.sent(at, true);
            sent += 1;
        }
    }
    // 100 s of stream: 1000 turns, give or take the first.
    assert!((995..=1001).contains(&sent), "{sent} in 100 s");
    // After a pause, no burst: the next frame goes, the one after waits its turn.
    let later = t0 + Duration::from_secs(200);
    assert!(lane.due(later));
    lane.sent(later, true);
    assert!(!lane.due(later + 33 * MS));
    assert!(lane.due(later + THUMB_EVERY));
}

#[test]
fn an_acknowledged_preview_is_not_a_peer_frame() {
    // Before previews were acknowledged, an ack for 101 or 102 would have landed on a
    // spare peer slot and released a credit a peer frame was holding.
    let mut f = Frames::new();
    let t0 = Instant::now();
    f.room(2, (2560, 1440), Some(false));
    f.frame(t0, 2, 1920, 1080);
    f.frame(t0 + 50 * MS, 2, 1920, 1080);
    for k in 0..5 {
        f.acked(t0 + 60 * MS + k * 10 * MS, 101, None, None);
        f.acked(t0 + 60 * MS + k * 10 * MS, 102, None, None);
    }
    // The peer frames are still owed: the previews' acknowledgements freed nothing of theirs.
    assert_eq!(f.in_flight[2], 2);
    assert_eq!(
        f.frame(t0 + 500 * MS, 2, 1920, 1080),
        None,
        "a peer frame got a preview's slot"
    );
}

#[test]
fn a_write_off_of_thumbnails_leaves_the_raised_size_alone() {
    // The share is raised, then a thumbnail for a while, and its thumbnails get stuck for
    // over a second; it is made large again. The write-off that follows is of thumbnails
    // only: the raised size is kept, and its wait before the next raise is not doubled.
    let mut f = Frames::new();
    let t0 = Instant::now();
    let mut t = Duration::ZERO;
    f.room(2, (2560, 1440), Some(false));
    for _ in 0..200 {
        f.frame(t0 + t, 2, 1920, 1080);
        f.ack(t0 + t + 8 * MS, 2, FULLSCREEN, false);
        t += FPS20;
    }
    assert_eq!(f.frame(t0 + t, 2, 1920, 1080), Some(1920));
    f.ack(t0 + t + 8 * MS, 2, FULLSCREEN, false);
    f.take();
    t += FPS20;
    f.room(2, (300, 170), Some(true));
    assert_eq!(f.frame(t0 + t, 2, 1920, 1080), Some(320));
    assert_eq!(f.frame(t0 + t + 100 * MS, 2, 1920, 1080), Some(320));
    // Stuck. Made large again; a second and more later, a frame writes them off.
    f.room(2, (2560, 1440), Some(false));
    assert_eq!(f.frame(t0 + t + 1200 * MS, 2, 1920, 1080), Some(1920));
    assert!(
        f.take()
            .0
            .iter()
            .all(|n| !matches!(n, Note::Governor(2, Change::Lowered { .. }))),
        "lowered for lost thumbnails"
    );
}

#[test]
fn a_page_that_takes_nothing_gets_a_trickle_until_it_does() {
    // The page goes away (an Android Activity gone while the call carries on, a wedged
    // channel): after two write-offs with nothing taken, one small frame a second per
    // stream — not two full ones, for the rest of the call — and the full picture again
    // the moment it takes one.
    let mut p = Page::new(Frames::new(), page(8.0))
        .stream(2, (1920, 1080), FPS30)
        .stream(1, (640, 480), FPS30);
    p.tile(2, (2560, 1440), false);
    p.tile(1, (300, 170), true);
    p.run(10);
    p.deaf_from = Some(p.now);
    let gone = p.now.as_micros() as u64;
    p.run(60);
    fn after(p: &Page<Frames>, track: u8, from: u64) -> Vec<(u64, usize)> {
        p.sends_of(track)
            .into_iter()
            .filter(|s| s.0 >= from)
            .collect()
    }
    // Settled (after the two write-offs that tell it): per stream, a frame a second or
    // fewer, none of them larger than the smallest thumbnail.
    let settled = gone + 3_000_000;
    for track in [1, 2] {
        let sent = after(&p, track, settled);
        assert!(sent.len() <= 58, "track {track}: {} in 57 s", sent.len());
        assert!(sent.iter().all(|s| s.1 <= 320), "track {track}: {sent:?}");
    }
    // It comes back: full size at once, for the stream being watched.
    p.deaf_from = None;
    let back = p.now.as_micros() as u64;
    p.run(5);
    let sent = after(&p, 2, back + 2_000_000);
    assert!(
        sent.iter().all(|s| s.1 == BASE_W) && sent.len() > 80,
        "{sent:?}"
    );
}

#[test]
fn a_group_members_stream_takes_exactly_the_road_a_1_1_stream_takes() {
    // A group call's members' streams (ids 3..=16) have what the 1:1 peer's two have: a
    // credit, a governor and a thumbnail lane each, and the one webview's refusals counting
    // against all of them. Two members' shares on 5 and 9 go exactly as the peer's screen
    // and camera on 2 and 1 under the same page — large or as thumbnails, decision for
    // decision; and the 1:1 ids, idle meanwhile, are left as they were.
    let rooms = [FULLSCREEN, Some((900, 700)), Some((300, 170)), None];
    let (mut raised, mut refused) = (0, 0);
    for room in rooms {
        for (name, cost, fps) in costs() {
            let cost: std::rc::Rc<dyn Fn(usize) -> Duration> = cost.into();
            for thumbs in [false, true] {
                let run = |ids: (u8, u8)| {
                    let c = cost.clone();
                    let mut p = Page::new(Frames::new(), move |w| c(w))
                        .stream(ids.0, (1920, 1080), fps)
                        .stream(ids.1, (1280, 720), FPS30);
                    p.streams.iter_mut().for_each(|s| s.room = room);
                    if thumbs {
                        p.tile(ids.1, (300, 170), true);
                    }
                    p.run(300);
                    p
                };
                let (one, group) = (run((2, 1)), run((5, 9)));
                let as_one =
                    |(at, id, w): &(u64, u8, usize)| (*at, if *id == 5 { 2 } else { 1 }, *w);
                let group_sent: Vec<(u64, u8, usize)> = group.sent.iter().map(as_one).collect();
                assert!(group_sent == one.sent, "{name}, {room:?}, thumbs {thumbs}");
                assert_eq!(one.dropped, group.dropped, "{name}, {room:?}, {thumbs}");
                assert_eq!(one.rebinds, group.rebinds, "{name}, {room:?}, {thumbs}");
                assert!(group.d.in_flight[1] == 0 && group.d.in_flight[2] == 0);
                let w = group.widths(5);
                raised += w.windows(2).filter(|p| p[1] > p[0]).count();
                refused += group.dropped;
            }
        }
    }
    assert!(raised > 5 && refused > 100, "{raised} {refused}");
}

#[test]
fn each_member_stream_has_its_own_credit_and_a_group_call_starts_clean() {
    let mut f = Frames::new();
    let t0 = Instant::now();
    assert!(f.reserve(t0, 3, false) && f.reserve(t0, 3, false));
    assert!(!f.reserve(t0 + MS, 3, false), "two in flight on 3");
    assert!(f.reserve(t0 + MS, 4, false), "4 has its own");
    assert!(f.reserve(t0 + MS, 2, false), "and the 1:1 screen its own");
    // A thumbnail word for a member's stream routes it small, as for the peer's.
    f.room(7, (300, 170), Some(true));
    f.offered(t0, 7, 1920, 1080);
    assert_eq!(f.route(t0, 7), Route::Thumb(320));
    // A new group call: nothing of the members' ids is left; the 1:1 ones are untouched.
    f.new_group_call();
    assert!(f.reserve(t0 + 2 * MS, 3, false), "3's credit is back");
    assert_eq!(f.in_flight[2], 1);
    assert_eq!(
        f.route(t0, 7),
        Route::Governed,
        "7's thumbnail word is gone"
    );
    // Ids that are no member's stream and no peer's share one slot, as before.
    assert_eq!((slot(0), slot(17), slot(101), slot(255)), (0, 0, 0, 0));
}
