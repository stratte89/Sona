//! A screen share over a link that cannot carry it.
//!
//! The report this exists for: "when the person sharing has a bad connection, the share
//! gets really laggy". It was not the encoder and it was not the receiver. The sender
//! encoded at a fixed 3 Mb/s whatever the link could carry, and everything the link could
//! not carry was *accepted* — by the kernel's TCP send buffer on the WebSocket path, by
//! quinn's 10 MB send window on the QUIC one — and delivered late. Nothing was ever
//! dropped, so nothing ever caught up: the picture slid further into the past for as long
//! as the share ran, and on the WebSocket path the voice queued behind it.
//!
//! These tests put a real media session through a shaped link — by default behind an
//! **unbounded** queue, the worst case and the honest model of a bufferbloated home
//! uplink — and measure how old a frame is when the far end finally shows it. Every frame
//! carries the time it was captured, painted into its own pixels, so the measurement does
//! not trust anything the engine says about itself.
//!
//! Two of them run everywhere, small and loose enough for a debug build on a shared CI
//! machine. Six more are gates all the same, but ask for a frame rate, or compare one
//! stretch of a call with another to within a frame or two a second — which an
//! unoptimised encoder on a machine short of cores cannot deliver, whatever the link
//! is doing (it was tried, three times: the link at its top rung, and the picture at
//! six to ten frames a second for want of a processor).
//! Those are `gate_*`, for an optimised build before anything here is released. The
//! rest is [`matrix`]: every kind of bad link worth naming, at full screen size —
//!
//! ```text
//! cargo test --release --test share_uplink -- --ignored gate_
//! cargo test --release --test share_uplink -- --ignored --nocapture matrix
//! MATRIX=quic-up250k cargo test --release --test share_uplink -- --ignored --nocapture matrix
//! ```

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use client_core::call::{AudioIo, CallTicket, SAMPLES_PER_FRAME};
use client_core::media::{
    run_media_call, video, CaptureAsk, EncoderFactory, MediaEvent, MediaIo, MediaSink,
    MediaToggles, NoScreenAudio, Track, VideoSource, VideoStats, SCREEN_AUDIO_SAMPLES,
};
use client_core::Client;

mod common;
use common::spawn_relay;

// Both ends sharing at once, through the same harness.
#[path = "share_uplink/both_ways.rs"]
mod both_ways;

// ── A link with a rate, a length and a queue ────────────────────────────────────────

/// One direction's capacity over time: `(from this many ms into the run, bits/s)`.
/// Empty means unshaped. A rate of 0 is an outage: everything waits.
type Schedule = Vec<(u64, u64)>;

/// What stands between one client and the relay.
#[derive(Clone, Default)]
struct LinkSpec {
    /// Client → relay.
    up: Schedule,
    /// Relay → client.
    down: Schedule,
    /// One-way latency, each direction.
    delay_ms: u64,
    /// Extra latency that wanders between 0 and this, re-drawn ten times a second.
    /// Order is kept — this is a queue somewhere breathing, not packets overtaking.
    jitter_ms: u64,
    /// Share of packets lost outright. UDP only: a TCP forwarder cannot lose a byte.
    loss: f64,
    /// Deepest the bottleneck queue may get, as time at the current rate. `None` is
    /// unbounded — nothing is ever dropped, which is the hostile case: loss is the only
    /// thing a transport's own congestion control listens to, and a queue that never
    /// drops never tells it anything. `Some` is an ordinary router: UDP past the limit
    /// is tail-dropped, TCP stops being read.
    queue_ms: Option<u64>,
}

impl LinkSpec {
    fn up(bps: u64) -> LinkSpec {
        LinkSpec {
            up: vec![(0, bps)],
            ..LinkSpec::default()
        }
    }
    fn down(bps: u64) -> LinkSpec {
        LinkSpec {
            down: vec![(0, bps)],
            ..LinkSpec::default()
        }
    }
    fn up_schedule(up: Schedule) -> LinkSpec {
        LinkSpec {
            up,
            ..LinkSpec::default()
        }
    }
    fn delay(mut self, ms: u64) -> LinkSpec {
        self.delay_ms = ms;
        self
    }
    fn jitter(mut self, ms: u64) -> LinkSpec {
        self.jitter_ms = ms;
        self
    }
    fn loss(mut self, share: f64) -> LinkSpec {
        self.loss = share;
        self
    }
    fn queue(mut self, ms: u64) -> LinkSpec {
        self.queue_ms = Some(ms);
        self
    }
}

fn rate_at(schedule: &Schedule, at: Duration) -> Option<u64> {
    let ms = at.as_millis() as u64;
    schedule
        .iter()
        .rev()
        .find(|(from, _)| *from <= ms)
        .map(|(_, bps)| *bps)
}

/// Hands a chunk on, to be released at the given moment.
type Deliver = Box<dyn FnOnce(Vec<u8>, Instant) + Send>;

/// One direction of a link: a leaky bucket with no burst credit (an idle link does not
/// bank capacity for later), then the path's latency.
struct Pipe {
    tx: tokio::sync::mpsc::UnboundedSender<(Vec<u8>, Deliver, Instant)>,
    /// Bytes waiting for the bucket.
    queued: Arc<AtomicUsize>,
    schedule: Schedule,
    epoch: Instant,
    queue_ms: Option<u64>,
    loss: f64,
    dice: Mutex<u32>,
    /// Bytes through the bucket in each second of the run.
    carried: Mutex<Vec<u64>>,
}

fn xorshift(mut x: u32) -> u32 {
    x ^= x << 13;
    x ^= x >> 17;
    x ^= x << 5;
    x
}

impl Pipe {
    fn new(schedule: Schedule, spec: &LinkSpec, epoch: Instant) -> Arc<Pipe> {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<(Vec<u8>, Deliver, Instant)>();
        let pipe = Arc::new(Pipe {
            tx,
            queued: Arc::default(),
            schedule,
            epoch,
            queue_ms: spec.queue_ms,
            loss: spec.loss,
            dice: Mutex::new(0x2545_f491),
            carried: Mutex::default(),
        });
        let (p, delay_ms, jitter_ms) = (pipe.clone(), spec.delay_ms, spec.jitter_ms);
        tokio::spawn(async move {
            let mut next_free = Instant::now();
            let mut rng = 0x9e37_79b9u32;
            let mut wander = (0u64, Instant::now());
            // Latency never lets a later chunk out before an earlier one.
            let mut last_release = Instant::now();
            while let Some((bytes, deliver, arrived)) = rx.recv().await {
                // The chunk goes into the bucket when it arrived, or when the bucket is
                // next free if that is later, and is through it when its own bits have
                // been sent — never at whenever this task happens to wake. (A sleep wakes
                // on a whole millisecond. Counted from the wake, every chunk shorter than
                // that lost the rest of one, and the link carried 54–60 % of a nominal 8
                // Mbit/s, about 9 Mbit/s at most whatever it was set to: `link_capacity`.
                // Handed on at the wake, chunks the task was late for left together, and
                // a 6 Mbit/s link was shown to carry 7.8.)
                let mut taken = arrived;
                let mut through = None;
                loop {
                    match rate_at(&p.schedule, p.epoch.elapsed()) {
                        None => break,
                        Some(0) => {
                            // An outage: nothing is banked for after it.
                            tokio::time::sleep(Duration::from_millis(10)).await;
                            taken = Instant::now();
                            next_free = next_free.max(taken);
                        }
                        Some(bps) => {
                            let start = next_free.max(taken);
                            let now = Instant::now();
                            if start > now {
                                tokio::time::sleep(start - now).await;
                                continue; // the rate may have changed while this waited
                            }
                            let cost =
                                Duration::from_secs_f64(bytes.len() as f64 * 8.0 / bps as f64);
                            next_free = start + cost;
                            through = Some(next_free);
                            break;
                        }
                    }
                }
                p.queued.fetch_sub(bytes.len(), Ordering::Relaxed);
                {
                    let second = through
                        .unwrap_or_else(Instant::now)
                        .saturating_duration_since(p.epoch)
                        .as_secs() as usize;
                    let mut carried = p.carried.lock().unwrap();
                    if carried.len() <= second {
                        carried.resize(second + 1, 0);
                    }
                    carried[second] += bytes.len() as u64;
                }
                if jitter_ms > 0 && wander.1.elapsed() >= Duration::from_millis(100) {
                    rng = xorshift(rng);
                    wander = (rng as u64 % (jitter_ms + 1), Instant::now());
                }
                let through = through.unwrap_or_else(Instant::now);
                let at = (through + Duration::from_millis(delay_ms + wander.0)).max(last_release);
                last_release = at;
                deliver(bytes, at);
            }
        });
        pipe
    }

    /// No room for more: a TCP forwarder waits, a UDP one drops.
    fn full(&self) -> bool {
        let Some(ms) = self.queue_ms else {
            return false;
        };
        // During an outage the queue is whatever it was sized for before it.
        let now = self.epoch.elapsed().as_millis() as u64;
        let bps = self
            .schedule
            .iter()
            .rev()
            .find(|(from, bps)| *from <= now && *bps > 0)
            .map(|(_, bps)| *bps);
        bps.is_some_and(|bps| self.queued.load(Ordering::Relaxed) as u64 * 8000 > bps * ms)
    }

    fn lose(&self) -> bool {
        if self.loss <= 0.0 {
            return false;
        }
        let mut dice = self.dice.lock().unwrap();
        *dice = xorshift(*dice);
        (*dice as f64 / u32::MAX as f64) < self.loss
    }

    /// Bits a second carried between two moments of the run (whole seconds).
    fn rate(&self, from_ms: u32, to_ms: u32) -> f64 {
        let (from, to) = (from_ms as usize / 1000, to_ms as usize / 1000);
        let carried = self.carried.lock().unwrap();
        let bytes: u64 = carried
            .iter()
            .skip(from)
            .take(to.saturating_sub(from))
            .sum();
        bytes as f64 * 8.0 / (to.saturating_sub(from).max(1)) as f64
    }

    fn push(&self, bytes: Vec<u8>, deliver: Deliver) {
        self.queued.fetch_add(bytes.len(), Ordering::Relaxed);
        let _ = self.tx.send((bytes, deliver, Instant::now()));
    }
}

struct Link {
    up: Arc<Pipe>,
    down: Arc<Pipe>,
}

impl Link {
    fn new(spec: &LinkSpec, epoch: Instant) -> Arc<Link> {
        Arc::new(Link {
            up: Pipe::new(spec.up.clone(), spec, epoch),
            down: Pipe::new(spec.down.clone(), spec, epoch),
        })
    }
}

/// Copy one direction of a TCP connection through a pipe, in order.
async fn carry(
    mut from: tokio::net::tcp::OwnedReadHalf,
    mut to: tokio::net::tcp::OwnedWriteHalf,
    pipe: Arc<Pipe>,
) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let (out_tx, mut out_rx) = tokio::sync::mpsc::unbounded_channel::<(Vec<u8>, Instant)>();
    let writer = tokio::spawn(async move {
        while let Some((bytes, at)) = out_rx.recv().await {
            tokio::time::sleep_until(at.into()).await;
            if to.write_all(&bytes).await.is_err() {
                break;
            }
        }
    });
    // Packet-sized reads: the bucket then releases the stream the way a link would.
    let mut buf = vec![0u8; 1200];
    loop {
        while pipe.full() {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        match from.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let out = out_tx.clone();
                pipe.push(
                    buf[..n].to_vec(),
                    Box::new(move |bytes, at| {
                        let _ = out.send((bytes, at));
                    }),
                );
            }
        }
    }
    writer.abort();
}

/// A TCP forwarder to `upstream` through `link`.
async fn shaped_tcp(upstream: std::net::SocketAddr, link: Arc<Link>) -> std::net::SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((client, _)) = listener.accept().await {
            let link = link.clone();
            tokio::spawn(async move {
                let Ok(server) = tokio::net::TcpStream::connect(upstream).await else {
                    return;
                };
                let _ = client.set_nodelay(true);
                let _ = server.set_nodelay(true);
                let (cr, cw) = client.into_split();
                let (sr, sw) = server.into_split();
                let up = tokio::spawn(carry(cr, sw, link.up.clone()));
                let down = tokio::spawn(carry(sr, cw, link.down.clone()));
                let (stop_up, stop_down) = (up.abort_handle(), down.abort_handle());
                tokio::select! {
                    _ = up => {}
                    _ = down => {}
                }
                stop_up.abort();
                stop_down.abort();
            });
        }
    });
    addr
}

/// The same link for a QUIC leg: a UDP forwarder to `upstream` through `link`.
async fn shaped_udp(upstream: std::net::SocketAddr, link: Arc<Link>) -> u16 {
    let front = Arc::new(tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap());
    let back = Arc::new(tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap());
    back.connect(upstream).await.unwrap();
    let port = front.local_addr().unwrap().port();
    let client: Arc<Mutex<Option<std::net::SocketAddr>>> = Arc::default();
    {
        let (front, back, client, link) =
            (front.clone(), back.clone(), client.clone(), link.clone());
        tokio::spawn(async move {
            let mut buf = vec![0u8; 2048];
            while let Ok((n, from)) = front.recv_from(&mut buf).await {
                *client.lock().unwrap() = Some(from);
                if link.up.lose() || link.up.full() {
                    continue;
                }
                let back = back.clone();
                link.up.push(
                    buf[..n].to_vec(),
                    Box::new(move |bytes, at| {
                        tokio::spawn(async move {
                            tokio::time::sleep_until(at.into()).await;
                            let _ = back.send(&bytes).await;
                        });
                    }),
                );
            }
        });
    }
    tokio::spawn(async move {
        let mut buf = vec![0u8; 2048];
        while let Ok(n) = back.recv(&mut buf).await {
            let Some(to) = *client.lock().unwrap() else {
                continue;
            };
            if link.down.lose() || link.down.full() {
                continue;
            }
            let front = front.clone();
            link.down.push(
                buf[..n].to_vec(),
                Box::new(move |bytes, at| {
                    tokio::spawn(async move {
                        tokio::time::sleep_until(at.into()).await;
                        let _ = front.send_to(&bytes, to).await;
                    });
                }),
            );
        }
    });
    port
}

// ── A screen that says what time it is ──────────────────────────────────────────────

/// The capture time is painted as this many bits, one square each, along the top edge.
const STAMP_BITS: usize = 24;

/// What is on the screen being shared.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Content {
    /// Every pixel changes every frame: smooth shapes in motion with fine grain over
    /// them. Not a gradient (an encoder with nothing to say never fills the link) and
    /// not white noise (which costs the same at every quantiser, so no bitrate target
    /// can be met) — the middle that a playing video sits in, where spending fewer bits
    /// buys a coarser picture rather than an impossible one.
    Busy,
    /// A page of text in a window: three seconds of scrolling, three of reading. What a
    /// screen share mostly is — and the content whose keyframes are largest, because
    /// text is all edges.
    Desktop,
    /// The same page, not moving at all.
    Still,
    /// A moving picture that codes small: the busy picture's waves without its grain, as a
    /// test pattern or a slow pan is — the encoder sends well under a high rung.
    Smooth,
    /// A game's menu, or a paused video: soft shading, a few flat panels, large lettering,
    /// and nothing moving. Its keyframe is a fraction of a page of text's (a real one,
    /// from a game: 23 kB at 1920 wide against 139), which is what lets a modest link
    /// carry it at full size.
    Menu,
}

fn mix(mut x: u32) -> u32 {
    x ^= x >> 16;
    x = x.wrapping_mul(0x7feb_352d);
    x ^= x >> 15;
    x = x.wrapping_mul(0x846c_a68b);
    x ^ (x >> 16)
}

/// A tall page of something with the statistics of text: rows of glyph-sized cells,
/// each a fixed pattern of dark pixels, in words and paragraphs.
fn text_page(w: usize, rows: usize) -> Vec<u8> {
    let mut page = vec![236u8; w * rows];
    let margin = w / 24;
    for y in 0..rows {
        let (line, ly) = (y / 22, y % 22);
        if ly >= 13 || line % 9 == 8 {
            continue; // leading between lines, and a blank line between paragraphs
        }
        for x in margin..w - margin {
            let (cell, cx) = (x / 9, x % 9);
            if cx >= 7 || mix((line * 131 + cell) as u32).is_multiple_of(6) {
                continue; // between glyphs, and between words
            }
            let glyph = mix((line * 7919 + cell) as u32) % 64;
            if mix(glyph * 977 + (cx * 16 + ly) as u32) % 100 < 42 {
                page[y * w + x] = 38;
            }
        }
    }
    page
}

/// A still menu screen (see [`Content::Menu`]).
fn menu(w: usize, h: usize) -> Vec<u8> {
    let mut page = vec![0u8; w * h];
    for y in 0..h {
        for x in 0..w {
            // Shading across the whole screen, as a game's backdrop has.
            page[y * w + x] = (40 + (x * 3 + y * 5) * 120 / (3 * w + 5 * h)) as u8;
        }
    }
    // Five buttons down the middle, each a flat panel with a word on it in letters
    // three times the size of a page's.
    let (bw, bh) = (w / 4, h / 14);
    for b in 0..5 {
        let (x0, y0) = (w * 3 / 8, h / 4 + b * h / 9);
        for y in y0..y0 + bh {
            for x in x0..x0 + bw {
                let (ly, lx) = ((y - y0) / 3, (x - x0) / 3);
                let (cell, cx) = (lx / 9, lx % 9);
                let glyph = mix((b * 31 + cell) as u32) % 64;
                let ink = (4..17).contains(&ly)
                    && cx < 7
                    && (2..bw / 27 - 2).contains(&cell)
                    && mix(glyph * 977 + (cx * 16 + ly - 4) as u32) % 100 < 42;
                page[y * w + x] = if ink { 230 } else { 70 };
            }
        }
    }
    page
}

/// A real page, if one was supplied: `MATRIX_PAGE` names a file of raw 8-bit luma, `w`
/// pixels wide and at least `rows` tall (a rendered document, a screenshot). The
/// synthetic page above is deliberately the hard case — every glyph is noise — and a
/// real one is what says how large frames are in practice.
fn real_page(w: usize, rows: usize) -> Option<Vec<u8>> {
    let page = std::fs::read(std::env::var("MATRIX_PAGE").ok()?).ok()?;
    (page.len() >= w * rows && page.len() % w == 0).then_some(page)
}

/// A screen, stamped with its own capture time, decimated to whatever width the engine
/// asks for (as the real capture sources are). Painted a frame at a time by
/// [`StampedScreen::paint_frame`]; [`Captured`] does that on a thread of its own at the
/// rate the engine asks for, as a real capture does.
struct StampedScreen {
    epoch: Instant,
    n: u32,
    w: usize,
    h: usize,
    content: Content,
    /// What the engine asks of the capture (`CaptureAsk`).
    ask: Arc<AtomicU32>,
    sine: Vec<i16>,
    rng: u32,
    page: Vec<u8>,
    scroll: usize,
    /// Milliseconds of the page's life painted so far: what its scrolling and reading
    /// are timed by, whatever rate it is painted at.
    shown_ms: u64,
    /// Hand over a frame only when something changed — and here nothing does, but the
    /// size it is asked for — as a Windows monitor or an Android projection does.
    changes_only: bool,
    /// The size (longer side) of the last frame handed over.
    sent_width: usize,
}

impl StampedScreen {
    fn new(
        epoch: Instant,
        (w, h): (usize, usize),
        content: Content,
        ask: Arc<AtomicU32>,
    ) -> StampedScreen {
        StampedScreen {
            epoch,
            n: 0,
            w,
            h,
            content,
            ask,
            sine: (0..1024)
                .map(|i| ((i as f32 / 1024.0 * std::f32::consts::TAU).sin() * 256.0) as i16)
                .collect(),
            rng: 0x9e37_79b9,
            page: match content {
                Content::Busy | Content::Smooth => Vec::new(),
                Content::Menu => menu(w, h),
                _ => real_page(w, h * 4).unwrap_or_else(|| text_page(w, h * 4)),
            },
            scroll: 0,
            shown_ms: 0,
            changes_only: false,
            sent_width: 0,
        }
    }

    /// The size asked for — the longer side, as the capture sources bound it — within the
    /// source's own.
    fn asked_size(&self) -> usize {
        let long = self.w.max(self.h);
        match CaptureAsk::unpack(self.ask.load(Ordering::Relaxed)).width as usize {
            0 => long,
            asked => asked.min(long) & !1,
        }
    }

    /// The next frame, standing for `step_ms` of the screen's life — or nothing, from a
    /// capture of changes asked for the size it last handed over.
    fn paint_frame(&mut self, step_ms: u64) -> Option<video::Frame> {
        let asked = self.asked_size();
        if self.changes_only && asked == self.sent_width {
            return None;
        }
        self.sent_width = asked;
        self.n += 1;
        self.shown_ms += step_ms;
        let luma = self.paint(step_ms);
        let (w, h) = (self.w, self.h);
        // Decimate to the size the engine asked for, by averaging — what a capture
        // source does, and what keeps a small picture from being all aliasing.
        let (tw, th) = if h > w {
            ((w * asked / h) & !1, asked)
        } else {
            (asked, (h * asked / w) & !1)
        };
        let mut i420 = vec![128u8; tw * th * 3 / 2];
        if (tw, th) == (w, h) {
            i420[..w * h].copy_from_slice(&luma);
        } else {
            for y in 0..th {
                let (y0, y1) = (y * h / th, ((y + 1) * h / th).max(y * h / th + 1));
                for x in 0..tw {
                    let (x0, x1) = (x * w / tw, ((x + 1) * w / tw).max(x * w / tw + 1));
                    let mut sum = 0u32;
                    for sy in y0..y1 {
                        for sx in x0..x1 {
                            sum += luma[sy * w + sx] as u32;
                        }
                    }
                    i420[y * tw + x] = (sum / ((y1 - y0) * (x1 - x0)) as u32) as u8;
                }
            }
        }
        Some(video::Frame {
            width: tw,
            height: th,
            i420,
        })
    }

    fn paint(&mut self, step_ms: u64) -> Vec<u8> {
        let (w, h) = (self.w, self.h);
        let t = self.n as usize;
        let mut luma = vec![128u8; w * h];
        match self.content {
            Content::Busy | Content::Smooth => {
                let sin = |phase: usize| self.sine[phase & 1023] as i32;
                for y in 0..h {
                    let row = sin(y * 9 + t * 23);
                    for x in 0..w {
                        // Two drifting waves and a diagonal one.
                        let v = 128
                            + ((sin(x * 7 + t * 31) * row) >> 10)
                            + (sin((x + y) * 13 + t * 47) >> 3);
                        luma[y * w + x] = v.clamp(16, 235) as u8;
                    }
                }
                // Fine grain over a third of the picture, new every frame.
                let grain_rows = if self.content == Content::Busy {
                    h / 3..2 * h / 3
                } else {
                    0..0
                };
                for y in grain_rows.step_by(2) {
                    for x in (0..w).step_by(2) {
                        self.rng = self.rng.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                        let grain = ((self.rng >> 27) as i32) - 16;
                        for (dy, dx) in [(0, 0), (0, 1), (1, 0), (1, 1)] {
                            let p = &mut luma[(y + dy) * w + x + dx];
                            *p = (*p as i32 + grain).clamp(16, 235) as u8;
                        }
                    }
                }
            }
            Content::Menu => luma.copy_from_slice(&self.page),
            Content::Desktop | Content::Still => {
                // Three seconds scrolling, three reading: eight lines of pixels every
                // twentieth of a second, however often it is painted.
                if self.content == Content::Desktop && (self.shown_ms / 3000).is_multiple_of(2) {
                    self.scroll = (self.scroll + (8 * step_ms / 50) as usize) % (h * 3);
                }
                // A sidebar that never moves, and a document that does.
                let split = w / 5;
                for y in 0..h {
                    let row = &mut luma[y * w..(y + 1) * w];
                    row[..split].copy_from_slice(&self.page[y * w..y * w + split]);
                    let from = (y + self.scroll) * w;
                    row[split..].copy_from_slice(&self.page[from + split..from + w]);
                }
            }
        }
        // The stamp: milliseconds since the run's epoch, most significant bit first,
        // black or white squares big enough to survive any quantiser and any scaling.
        let px = w / STAMP_BITS;
        let ms = self.epoch.elapsed().as_millis() as u32;
        for bit in 0..STAMP_BITS {
            let on = (ms >> (STAMP_BITS - 1 - bit)) & 1 == 1;
            let v = if on { 235 } else { 16 };
            for y in 0..px {
                let row = y * w + bit * px;
                luma[row..row + px].fill(v);
            }
        }
        luma
    }
}

/// A [`StampedScreen`] painted on a thread of its own, at the rate the engine asks for
/// (20 a second until it says), into a mailbox the engine takes the newest frame from —
/// as the real captures do (`media_shell::SlotShared`).
///
/// It used to be painted on the engine's own task, inside its tick, before the encode:
/// 6 ms a frame at 1920 wide and 19 at 1440 (the scaling here is a plain loop, not the
/// shell's), and gated at fifty milliseconds from one handover to the next, which the
/// engine's ten-millisecond look made sixty. The frame rates the gates measured were
/// this source's as much as the engine's.
struct Captured {
    mailbox: Arc<Mutex<Option<video::Frame>>>,
    /// The last frame painted, kept for comparing with what the far end shows.
    painted: Arc<Mutex<Option<video::Frame>>>,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Captured {
    fn start(mut screen: StampedScreen) -> Captured {
        let mailbox: Arc<Mutex<Option<video::Frame>>> = Arc::default();
        let painted: Arc<Mutex<Option<video::Frame>>> = Arc::default();
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let (mailbox, painted, stop) = (mailbox.clone(), painted.clone(), stop.clone());
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    let began = Instant::now();
                    let every = match CaptureAsk::unpack(screen.ask.load(Ordering::Relaxed)).fps {
                        0 => Duration::from_millis(50),
                        fps => Duration::from_secs_f64(1.0 / f64::from(fps)),
                    };
                    if let Some(frame) = screen.paint_frame(every.as_millis() as u64) {
                        *painted.lock().unwrap() = Some(frame.clone());
                        *mailbox.lock().unwrap() = Some(frame);
                    }
                    std::thread::sleep(every.saturating_sub(began.elapsed()));
                }
            })
        };
        Captured {
            mailbox,
            painted,
            stop,
            thread: Some(thread),
        }
    }
}

impl VideoSource for Captured {
    fn frame(&mut self) -> Option<video::Frame> {
        self.mailbox.lock().unwrap().take()
    }
}

impl Drop for Captured {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Read the stamp back out of a decoded frame, whatever size it arrived at.
fn read_stamp(frame: &video::Frame) -> u32 {
    let px = frame.width as f64 / STAMP_BITS as f64;
    let mut ms = 0u32;
    for bit in 0..STAMP_BITS {
        let cx = ((bit as f64 + 0.5) * px) as usize;
        let cy = (0.5 * px) as usize;
        // Average a small patch around the square's centre.
        let mut sum = 0u32;
        let mut n = 0u32;
        for y in cy.saturating_sub(3)..(cy + 3).min(frame.height) {
            for x in cx.saturating_sub(3)..(cx + 3).min(frame.width) {
                sum += frame.i420[y * frame.width + x] as u32;
                n += 1;
            }
        }
        ms = (ms << 1) | u32::from(sum / n.max(1) > 128);
    }
    ms
}

/// Records, for every screen frame shown, when it arrived, how old it was, and how large
/// (its longer side: its width, for a landscape screen).
#[derive(Clone)]
struct AgeSink {
    epoch: Instant,
    /// `(arrival ms since epoch, age ms)`.
    ages: Arc<Mutex<Vec<(u32, u32)>>>,
    /// `(arrival ms since epoch, longer side)`.
    widths: Arc<Mutex<Vec<(u32, u32)>>>,
    /// The last frame shown.
    last: Arc<Mutex<Option<video::Frame>>>,
}

impl MediaSink for AgeSink {
    fn video(&mut self, track: Track, frame: video::Frame) {
        if track != Track::Screen {
            return;
        }
        let now = self.epoch.elapsed().as_millis() as u32;
        self.widths
            .lock()
            .unwrap()
            .push((now, frame.width.max(frame.height) as u32));
        let stamp = read_stamp(&frame);
        // A stamp from the future is a misread square, not a fast network.
        if stamp <= now {
            self.ages.lock().unwrap().push((now, now - stamp));
        }
        *self.last.lock().unwrap() = Some(frame);
    }
    fn video_off(&mut self, _t: Track) {}
    fn screen_audio(&mut self, _p: &[i16; SCREEN_AUDIO_SAMPLES]) {}
}

/// A microphone that clicks once a second, and a speaker that notes when it hears one.
///
/// On WebSocket, voice shares the socket with the video: if the video is allowed to
/// queue, the voice queues behind it. On QUIC it shares the congestion window. Either
/// way, how late a click arrives is the other half of the measurement.
struct Clicker {
    epoch: Instant,
    /// The second the last click was for.
    clicked: u64,
}
impl AudioIo for Clicker {
    fn read_frame(&mut self, buf: &mut [i16; SAMPLES_PER_FRAME]) -> bool {
        // One click per second of the epoch: in the first frame read after each second
        // begins, whatever phase the voice cadence happens to have.
        let second = self.epoch.elapsed().as_secs();
        let on = second != std::mem::replace(&mut self.clicked, second);
        for (i, s) in buf.iter_mut().enumerate() {
            *s = if on {
                ((i as f32 * 2.0 * std::f32::consts::PI * 1000.0 / 48_000.0).sin() * 20_000.0)
                    as i16
            } else {
                0
            };
        }
        true
    }
    fn write_frame(&mut self, _frame: &[i16; SAMPLES_PER_FRAME]) {}
}

#[derive(Clone)]
struct ClickListener {
    epoch: Instant,
    /// `(when heard, ms since epoch; how late, ms past the top of its second)`.
    heard: Arc<Mutex<Vec<(u32, u32)>>>,
    loud: Arc<AtomicBool>,
}
impl AudioIo for ClickListener {
    fn read_frame(&mut self, _buf: &mut [i16; SAMPLES_PER_FRAME]) -> bool {
        false
    }
    fn write_frame(&mut self, frame: &[i16; SAMPLES_PER_FRAME]) {
        let energy: i64 = frame.iter().map(|s| (*s as i64).abs()).sum::<i64>() / 960;
        let loud = energy > 2_000;
        // Rising edge only: one entry per click.
        if loud && !self.loud.swap(true, Ordering::Relaxed) {
            let ms = self.epoch.elapsed().as_millis() as u32;
            self.heard.lock().unwrap().push((ms, ms % 1000));
        } else if !loud {
            self.loud.store(false, Ordering::Relaxed);
        }
    }
}

// ── One call, measured ──────────────────────────────────────────────────────────────

/// Which transport a leg rides. They fail differently and are steered from different
/// evidence: on WebSocket a frame's cells arrive, and are acknowledged, one by one; on
/// QUIC a frame is a stream read to its end before any of it surfaces, so a large frame
/// is silence and then a single acknowledgement.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Via {
    WebSocket,
    Quic,
}

#[derive(Clone)]
struct Scenario {
    sharer_via: Via,
    watcher_via: Via,
    /// `None`: straight to the relay.
    sharer_link: Option<LinkSpec>,
    watcher_link: Option<LinkSpec>,
    size: (usize, usize),
    content: Content,
    secs: u64,
    /// When the share starts, ms into the call.
    share_at_ms: u64,
    /// The watcher takes part in video feedback. `false` is a client from before it
    /// existed: no acknowledgements, no answer to a probe.
    watcher_feedback: bool,
    /// The sharer's own "Adaptive video" switch, flipped at these moments of the call
    /// (ms, to). It starts on.
    sharer_adaptive: Vec<(u64, bool)>,
    /// The same switch on the watcher's side.
    watcher_adaptive: Vec<(u64, bool)>,
    /// Print the engine's own account, second by second.
    verbose: bool,
    /// The screen hands over a frame only when it changes (see `StampedScreen`).
    changes_only: bool,
    /// A camera too: a moving 640×480 picture, thirty frames a second.
    camera: bool,
    /// The screen's encoder restarts to change its rate, as the hardware ones do — and
    /// so is run at the controller's bands, and opens again with a keyframe each time.
    coarse: bool,
    /// The watcher shares a screen of its own as well, from this moment of the call (ms):
    /// the same size and content as the sharer's, sent through its own link. `None`, the
    /// usual case: it only watches. (And a sharer whose `share_at_ms` is [`NEVER`] only
    /// watches the watcher's.)
    watcher_shares_at_ms: Option<u64>,
    /// Each end runs on a runtime of its own with four workers, as the app's engine does —
    /// and as two machines would. On one runtime, two ends that both encode and both decode
    /// queue their codec work behind each other's, which no call between two machines does.
    machines: bool,
}

/// A share that never starts.
const NEVER: u64 = u64::MAX / 2;

impl Scenario {
    fn new(sharer_via: Via, sharer_link: Option<LinkSpec>, secs: u64) -> Scenario {
        Scenario {
            sharer_via,
            watcher_via: Via::WebSocket,
            sharer_link,
            watcher_link: None,
            size: (480, 270),
            content: Content::Busy,
            secs,
            share_at_ms: 0,
            watcher_feedback: true,
            sharer_adaptive: Vec::new(),
            watcher_adaptive: Vec::new(),
            verbose: true,
            changes_only: false,
            camera: false,
            coarse: false,
            watcher_shares_at_ms: None,
            machines: false,
        }
    }
}

/// What became of one end's share, and of its voice, as the other end saw and heard them.
struct Outcome {
    /// `(arrival ms, age ms)` for every screen frame the far end showed.
    ages: Vec<(u32, u32)>,
    /// `(when heard ms, how late ms)` for each voice click.
    clicks: Vec<(u32, u32)>,
    /// `(arrival ms, longer side)` for every screen frame the far end showed.
    widths: Vec<(u32, u32)>,
    /// Every frame each encoder made, camera then screen: `(ms, bytes, ms it took)`.
    made: Frames,
    /// Keyframes each encoder was asked for (camera, screen): a far end that lost its
    /// place, a frame written off, or a track nobody reports on coming due.
    forced: [u32; 2],
    /// The engine's own account, second by second: `(ms, line)` — this session's alone.
    accounts: Vec<(u32, String)>,
    /// This end's own link, if it has a shaped one.
    link: Option<Arc<Link>>,
    /// When this end's voice tick ran, µs from the start (see [`tick_lateness`]).
    ticks: Vec<u64>,
    /// How close the last frame the far end showed is to the last one painted, dB of
    /// luma below the stamp; `None` if they are not the same size or nothing was shown.
    last_psnr: Option<f64>,
}

/// Luma PSNR of `shown` against `painted`, below the stamp (which changes every frame by
/// design); `None` unless they are the same size.
fn psnr(painted: &video::Frame, shown: &video::Frame) -> Option<f64> {
    let (w, h) = (painted.width, painted.height);
    if (shown.width, shown.height) != (w, h) {
        return None;
    }
    let top = w / STAMP_BITS + 2;
    let mut se = 0f64;
    for i in top * w..w * h {
        let d = painted.i420[i] as f64 - shown.i420[i] as f64;
        se += d * d;
    }
    let mse = se / ((h - top) * w) as f64;
    Some(if mse <= 0.0 {
        99.0
    } else {
        10.0 * (255.0f64 * 255.0 / mse).log10()
    })
}

/// What the far end saw of the share between two moments of the run.
struct Window {
    frames: usize,
    fps: f64,
    p50: u32,
    p90: u32,
    worst: u32,
    /// Longest gap between two frames, ms (the whole window if there were none).
    freeze: u32,
}

impl Outcome {
    /// What the sharer's encoder for `slot` (0 camera, 1 screen) made between two moments:
    /// frames a second and kbit a second.
    fn made(&self, slot: usize, from_ms: u32, to_ms: u32) -> (f64, f64) {
        let (frames, bytes) = self.made[slot]
            .iter()
            .filter(|(at, ..)| (from_ms..to_ms).contains(at))
            .fold((0usize, 0usize), |(n, b), (_, len, _)| (n + 1, b + len));
        let secs = (to_ms - from_ms) as f64 / 1000.0;
        (frames as f64 / secs, bytes as f64 * 8.0 / 1000.0 / secs)
    }

    fn window(&self, from_ms: u32, to_ms: u32) -> Window {
        let inside: Vec<(u32, u32)> = self
            .ages
            .iter()
            .copied()
            .filter(|(at, _)| (from_ms..to_ms).contains(at))
            .collect();
        let mut ages: Vec<u32> = inside.iter().map(|(_, age)| *age).collect();
        ages.sort_unstable();
        let mut freeze = 0;
        let mut prev = from_ms;
        for (at, _) in &inside {
            freeze = freeze.max(at - prev);
            prev = *at;
        }
        freeze = freeze.max(to_ms - prev);
        Window {
            frames: inside.len(),
            fps: inside.len() as f64 * 1000.0 / (to_ms - from_ms) as f64,
            p50: percentile(&ages, 0.5),
            p90: percentile(&ages, 0.9),
            worst: ages.last().copied().unwrap_or(u32::MAX),
            freeze,
        }
    }

    /// Lateness of the clicks heard between two moments, sorted.
    fn clicks_late(&self, from_ms: u32, to_ms: u32) -> Vec<u32> {
        let mut late: Vec<u32> = self
            .clicks
            .iter()
            .filter(|(at, _)| (from_ms..to_ms).contains(at))
            .map(|(_, late)| *late)
            .collect();
        late.sort_unstable();
        late
    }
}

/// How late an end's voice tick ran between two moments, ms: its median, 99th percentile
/// and worst, the share of ticks more than 5 ms late, and how many times the cadence was
/// given up and started again.
///
/// The tick keeps absolute deadlines a period apart (`call::VoicePacer`), so the k-th tick
/// of a stretch is due at `t0 + 20 ms × k`, `t0` taken from the least late of them — until
/// the loop is away for longer than the pacer catches up on (eight periods), when it starts
/// again from where it is: a gap that long begins a new stretch, and is counted. What this
/// measures is the engine's runtime: a task not polled when its timer is due.
fn tick_lateness(ticks: &[u64], from_ms: u32, to_ms: u32) -> Option<(f64, f64, f64, f64, u32)> {
    let inside: Vec<i64> = ticks
        .iter()
        .map(|at| *at as i64)
        .filter(|at| (from_ms as i64 * 1000..to_ms as i64 * 1000).contains(at))
        .collect();
    let mut late = Vec::new();
    let mut restarts = 0;
    let mut stretch: Vec<i64> = Vec::new();
    let settle = |stretch: &mut Vec<i64>, late: &mut Vec<f64>| {
        let t0 = stretch
            .iter()
            .enumerate()
            .map(|(k, at)| at - 20_000 * k as i64)
            .min();
        if let Some(t0) = t0 {
            late.extend(
                stretch
                    .iter()
                    .enumerate()
                    .map(|(k, at)| (at - 20_000 * k as i64 - t0) as f64 / 1000.0),
            );
        }
        stretch.clear();
    };
    for at in inside {
        if stretch.last().is_some_and(|last| at - last > 180_000) {
            // The cadence was started again; the tick that ended the gap was late by it.
            restarts += 1;
            let gap = (at - stretch.last().copied().unwrap_or(at) - 20_000) as f64 / 1000.0;
            settle(&mut stretch, &mut late);
            late.push(gap);
        }
        stretch.push(at);
    }
    settle(&mut stretch, &mut late);
    if late.is_empty() {
        return None;
    }
    late.sort_by(|a, b| a.partial_cmp(b).expect("finite"));
    let at = |p: f64| late[((late.len() - 1) as f64 * p) as usize];
    let over = late.iter().filter(|l| **l > 5.0).count() as f64 / late.len() as f64;
    Some((at(0.5), at(0.99), at(1.0), over, restarts))
}

fn percentile(sorted: &[u32], p: f64) -> u32 {
    if sorted.is_empty() {
        return u32::MAX;
    }
    sorted[((sorted.len() - 1) as f64 * p) as usize]
}

/// One end's share as the far end saw it: what the sharer sent, in a call where the
/// watcher only watches. See [`run_ends`].
async fn run(sc: &Scenario) -> Outcome {
    let [sharer, _] = run_ends(sc).await;
    sharer
}

/// Spawn on an end's own runtime, if it has one (see [`Scenario::machines`]).
fn spawn_on<F>(rt: Option<&tokio::runtime::Runtime>, task: F) -> tokio::task::JoinHandle<F::Output>
where
    F: std::future::Future + Send + 'static,
    F::Output: Send + 'static,
{
    match rt {
        Some(rt) => rt.spawn(task),
        None => tokio::spawn(task),
    }
}

/// The call, and what became of each end's share and voice: `[sharer's, watcher's]`, each
/// as the other end saw and heard it. An end that never shares has no screen and makes
/// nothing, and its outcome is the voice alone.
async fn run_ends(sc: &Scenario) -> [Outcome; 2] {
    let (base, ws, state) = spawn_relay().await;
    let pinned = Client::fetch_kt_pubkey(&base, None).await.unwrap();
    let relay_addr: std::net::SocketAddr = base.trim_start_matches("http://").parse().unwrap();
    let ticket = CallTicket::mint();
    let epoch = Instant::now();
    let real_quic = state.quic.lock().unwrap().clone().expect("quic endpoint");
    let relay_udp = std::net::SocketAddr::from(([127, 0, 0, 1], real_quic.port));
    let machines: [Option<tokio::runtime::Runtime>; 2] = [(); 2].map(|_| {
        sc.machines.then(|| {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(4)
                .enable_all()
                .build()
                .expect("an end's runtime")
        })
    });

    // Each side reaches the relay through its own link, or directly — and joins the call
    // from its own runtime, if it has one, so that its transport runs there too.
    let mut media = Vec::new();
    let mut links = Vec::new();
    for (end, (via, spec)) in [
        (sc.sharer_via, &sc.sharer_link),
        (sc.watcher_via, &sc.watcher_link),
    ]
    .into_iter()
    .enumerate()
    {
        let rt = machines[end].as_ref();
        let call_id = ticket.call_id.clone();
        let link = spec.as_ref().map(|spec| Link::new(spec, epoch));
        links.push(link.clone());
        media.push(match via {
            Via::WebSocket => {
                let ws_url = match link {
                    Some(link) => {
                        format!("ws://{}/v1/ws", shaped_tcp(relay_addr, link).await)
                    }
                    None => ws.clone(),
                };
                let client = Client::new(&base, ws_url, &pinned);
                spawn_on(
                    rt,
                    async move { client.join_call_ws(&call_id).await.unwrap() },
                )
                .await
                .unwrap()
            }
            Via::Quic => {
                // The client learns the QUIC port from the relay's discovery document,
                // so that is where a shaped link is spliced in: the relay advertises the
                // forwarder's port in place of its own while this side joins. The
                // certificate pin is by hash and does not care which port it came by.
                let port = match link {
                    Some(link) => shaped_udp(relay_udp, link).await,
                    None => real_quic.port,
                };
                *state.quic.lock().unwrap() = Some(server::quic::QuicInfo {
                    port,
                    ..real_quic.clone()
                });
                let client = Client::new(&base, &ws, &pinned);
                let joined = spawn_on(rt, async move { client.join_call(&call_id).await.unwrap() })
                    .await
                    .unwrap();
                assert_eq!(joined.transport(), "quic", "the QUIC leg was not used");
                joined
            }
        });
    }

    // When each end starts sharing, if it does within the call.
    let share_at = [Some(sc.share_at_ms), sc.watcher_shares_at_ms]
        .map(|at| at.filter(|at| *at < sc.secs * 1000));
    let both = share_at.iter().all(Option::is_some);
    let sinks = [(); 2].map(|_| AgeSink {
        epoch,
        ages: Arc::default(),
        widths: Arc::default(),
        last: Arc::default(),
    });
    let listeners = [(); 2].map(|_| ClickListener {
        epoch,
        heard: Arc::default(),
        loud: Arc::default(),
    });
    let made = [(); 2].map(|_| Made::default());
    let ticks: [Arc<Mutex<Vec<u64>>>; 2] = Default::default();
    let toggles = [(); 2].map(|_| MediaToggles {
        video_stats: VideoStats::own(),
        ..MediaToggles::default()
    });
    toggles[1]
        .video_feedback
        .store(sc.watcher_feedback, Ordering::Relaxed);
    let mut painted = Vec::new();
    let mut stops = Vec::new();
    let mut tasks = Vec::new();
    for (end, media) in media.into_iter().enumerate() {
        let screen = Source(share_at[end].map(|_| {
            let mut screen = StampedScreen::new(
                epoch,
                sc.size,
                sc.content,
                toggles[end].screen_width.clone(),
            );
            screen.changes_only = sc.changes_only;
            Captured::start(screen)
        }));
        painted.push(screen.0.as_ref().map(|s| s.painted.clone()));
        let camera = Source((end == 0 && sc.camera).then(|| {
            let ask = Arc::new(AtomicU32::new(
                CaptureAsk {
                    width: 640,
                    fps: 30,
                }
                .pack(),
            ));
            Captured::start(StampedScreen::new(epoch, (640, 480), Content::Busy, ask))
        }));
        let io = MediaIo {
            audio: Voice {
                clicker: Clicker { epoch, clicked: 0 },
                listener: listeners[end].clone(),
                ticks: ticks[end].clone(),
            },
            camera,
            screen,
            screen_audio: NoScreenAudio,
            encoders: Some(made[end].factory(epoch, sc.coarse)),
            sink: sinks[end].clone(),
        };
        let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
        let (ev_tx, ev_rx) = tokio::sync::mpsc::unbounded_channel::<MediaEvent>();
        let (key, tg) = (ticket.key_b64.clone(), toggles[end].clone());
        tasks.push(spawn_on(machines[end].as_ref(), async move {
            // (The events are not read, but are kept open for as long as the call.)
            let _events = ev_rx;
            run_media_call(
                media,
                &key,
                end == 0,
                Arc::new(AtomicBool::new(true)),
                io,
                stop_rx,
                tg,
                ev_tx,
            )
            .await
        }));
        stops.push(stop_tx);
    }

    let end = epoch + Duration::from_secs(sc.secs);
    let mut accounts = [Vec::new(), Vec::new()];
    let mut sharing = [false; 2];
    let mut switches = [
        (sc.sharer_adaptive.clone(), &toggles[0]),
        (sc.watcher_adaptive.clone(), &toggles[1]),
    ];
    while Instant::now() < end {
        tokio::time::sleep(Duration::from_millis(50)).await;
        for (plan, toggles) in &mut switches {
            while let Some((_, on)) = plan
                .first()
                .copied()
                .filter(|(at, _)| epoch.elapsed() >= Duration::from_millis(*at))
            {
                plan.remove(0);
                toggles.video_adaptive.store(on, Ordering::Relaxed);
            }
        }
        for (e, at) in share_at.iter().enumerate() {
            if !sharing[e] && at.is_some_and(|at| epoch.elapsed() >= Duration::from_millis(at)) {
                sharing[e] = true;
                toggles[e].screen_on.store(true, Ordering::Relaxed);
                toggles[e]
                    .camera_on
                    .store(e == 0 && sc.camera, Ordering::Relaxed);
            }
        }
        // Each engine's own account. Not asserted on — the assertions are about what the
        // far end saw — but it is what makes a failure readable.
        for (e, record) in accounts.iter_mut().enumerate() {
            for line in toggles[e].video_stats.take() {
                let at = epoch.elapsed().as_millis() as u32;
                if sc.verbose {
                    let who = if both { ["A ", "B "][e] } else { "" };
                    eprintln!("  [{at:>5} ms] {who}{line}");
                }
                record.push((at, line));
            }
        }
    }
    for stop in &stops {
        let _ = stop.send(true);
    }
    for task in tasks {
        let _ = tokio::time::timeout(Duration::from_secs(5), task).await;
    }
    // A session's tasks are aborted as it ends, not waited for, and the codec threads they
    // own (`media::offload`) finish the frame in hand before they go. Nothing the app minds
    // (its engine's runtime lives as long as it does), but the runtime is about to be shut
    // down under them here: give them a frame's worth to finish.
    tokio::time::sleep(Duration::from_millis(200)).await;
    for rt in machines.into_iter().flatten() {
        rt.shutdown_background();
    }

    let [a, b] = [0, 1].map(|e| {
        let far = 1 - e;
        let last_psnr = match (
            painted[e].as_ref().and_then(|p| p.lock().unwrap().clone()),
            sinks[far].last.lock().unwrap().as_ref(),
        ) {
            (Some(painted), Some(shown)) => psnr(&painted, shown),
            _ => None,
        };
        let (made, forced) = made[e].taken();
        Outcome {
            ages: sinks[far].ages.lock().unwrap().clone(),
            clicks: listeners[far].heard.lock().unwrap().clone(),
            widths: sinks[far].widths.lock().unwrap().clone(),
            made,
            forced,
            accounts: std::mem::take(&mut accounts[e]),
            link: links[e].clone(),
            ticks: std::mem::take(&mut *ticks[e].lock().unwrap()),
            last_psnr,
        }
    });
    [a, b]
}

/// An optional source (a camera, or the screen of an end that shares one), as one type.
struct Source(Option<Captured>);

impl VideoSource for Source {
    fn frame(&mut self) -> Option<video::Frame> {
        self.0.as_mut().and_then(|c| c.frame())
    }
}

/// Each end's microphone and speaker: a click once a second ([`Clicker`]), and an ear for
/// the other end's ([`ClickListener`]).
struct Voice {
    clicker: Clicker,
    listener: ClickListener,
    /// When the engine asked for each frame, µs from the start: when its voice tick ran.
    ticks: Arc<Mutex<Vec<u64>>>,
}

impl AudioIo for Voice {
    fn read_frame(&mut self, buf: &mut [i16; SAMPLES_PER_FRAME]) -> bool {
        let at = self.clicker.epoch.elapsed().as_micros() as u64;
        self.ticks.lock().unwrap().push(at);
        self.clicker.read_frame(buf)
    }
    fn write_frame(&mut self, frame: &[i16; SAMPLES_PER_FRAME]) {
        self.listener.write_frame(frame)
    }
}

/// Per track (camera, screen): when each frame was made, ms from the start, its bytes, and
/// how long the encoder took over it, ms.
type Frames = [Vec<(u32, usize, f32)>; 2];

/// What an end's encoders made, frame by frame, and the keyframes they were asked for: the
/// software encoder, counted.
#[derive(Clone, Default)]
struct Made(Arc<Mutex<(Frames, [u32; 2])>>);

impl Made {
    fn factory(&self, epoch: Instant, coarse: bool) -> EncoderFactory {
        let made = self.clone();
        Arc::new(move |content| {
            let inner = video::Encoder::realtime(content).ok()?;
            let slot = usize::from(content == video::Content::Screen);
            Some(Box::new(Counted {
                inner,
                content,
                slot,
                made: made.clone(),
                epoch,
                coarse: coarse && slot == 1,
            }) as Box<dyn video::H264Encode>)
        })
    }

    fn taken(&self) -> (Frames, [u32; 2]) {
        std::mem::take(&mut *self.0.lock().unwrap())
    }
}

struct Counted {
    inner: video::Encoder,
    content: video::Content,
    slot: usize,
    made: Made,
    epoch: Instant,
    /// Restart to change rate (see [`Scenario::coarse`]).
    coarse: bool,
}

impl video::H264Encode for Counted {
    fn encode(&mut self, frame: &video::Frame) -> Result<Vec<u8>, String> {
        let began = Instant::now();
        let out = self.inner.encode(frame)?;
        if !out.is_empty() {
            let took = began.elapsed().as_secs_f32() * 1000.0;
            let at = self.epoch.elapsed().as_millis() as u32;
            self.made.0.lock().unwrap().0[self.slot].push((at, out.len(), took));
        }
        Ok(out)
    }
    fn force_keyframe(&mut self) {
        self.made.0.lock().unwrap().1[self.slot] += 1;
        self.inner.force_keyframe();
    }
    fn set_rate(&mut self, bitrate: u32, fps: f32) {
        if self.coarse {
            // A new encoder at the new rate: its first frame is a keyframe of the whole
            // picture, as a hardware one's reopen is.
            if let Ok(fresh) = video::Encoder::realtime(self.content) {
                self.inner = fresh;
            }
        }
        self.inner.set_rate(bitrate, fps);
    }
    fn rate_change_restarts(&self) -> bool {
        self.coarse
    }
}

// ── The report, as tests ────────────────────────────────────────────────────────────

/// A share through an uplink a quarter the size of the encoder's default appetite must
/// stay **live** — bounded delay, and still moving.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_share_through_a_slow_uplink_stays_live() {
    slow_uplink_stays_live(Via::WebSocket).await;
}

/// The same, on the transport most calls actually use — where the evidence the sender
/// steers by arrives a whole frame at a time.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_share_through_a_slow_uplink_stays_live_on_quic() {
    slow_uplink_stays_live(Via::Quic).await;
}

async fn slow_uplink_stays_live(via: Via) {
    // 800 kbit/s for everything: 112 of it is voice, the rest is what video may have.
    let out = run(&Scenario::new(via, Some(LinkSpec::up(800_000)), 16)).await;

    // Skip the opening: the first keyframe is the largest frame of the share and the
    // sender knows nothing about the link until it has been acknowledged.
    let steady = out.window(5_000, 16_000);
    let clicks = out.clicks_late(4_000, 16_000);
    eprintln!(
        "slow uplink: {} frames after warm-up ({:.1} fps), age p50 {} ms, p90 {} ms, worst {} \
         ms; voice clicks late by {clicks:?} ms",
        steady.frames, steady.fps, steady.p50, steady.p90, steady.worst
    );

    // Deliberately loose. The content is busy enough that the encoder's own rate
    // control drops frames at these bitrates, and this runs unoptimised on whatever
    // machine CI has; what is being told apart is a share that moves from one that has
    // stopped (the uncontrolled sender managed about one frame a second, nine seconds
    // late).
    assert!(
        steady.fps >= 3.0,
        "the share stopped moving: {:.1} frames a second reached the far end",
        steady.fps
    );
    assert!(
        steady.p90 <= 1200,
        "the share is in the past: nine frames in ten should be under 1.2 s old, and the \
         90th percentile was {} ms (worst {} ms)",
        steady.p90,
        steady.worst
    );
    // The voice rides the same socket. If video queues, speech queues behind it.
    assert!(
        clicks.len() >= 6,
        "voice stopped arriving: {} clicks heard",
        clicks.len()
    );
    assert!(
        percentile(&clicks, 0.9) <= 700,
        "voice is queued behind the video: clicks arrived {clicks:?} ms late"
    );
}

/// The other half: none of that may cost a healthy link anything. On an uplink with room
/// to spare the share must run at full rate and stay close to real time.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "a gate for an optimised build on a machine with cores to spare: --release -- --ignored gate_"]
async fn gate_a_share_through_a_fast_uplink_is_not_held_back() {
    let out = run(&Scenario::new(
        Via::WebSocket,
        Some(LinkSpec::up(50_000_000)),
        16,
    ))
    .await;
    // Once it has opened. How fast it opens is another matter, and on a machine that
    // is itself struggling not a quick one: the opening frame measures the link in
    // under a second if nothing disturbs it, and if something does, the share climbs
    // a rung at a time instead
    // (`costs::a_hiccup_while_a_share_opens_does_not_hold_a_good_link_down`: eight
    // seconds at the outside). What a healthy link must never be is *kept* down.
    let steady = out.window(10_000, 16_000);
    eprintln!(
        "fast uplink: {} frames after warm-up ({:.1} fps), age p90 {} ms",
        steady.frames, steady.fps, steady.p90
    );
    assert!(
        steady.fps >= 12.0,
        "a healthy link was throttled: only {:.1} frames a second",
        steady.fps
    );
    assert!(
        steady.p90 <= 400,
        "a healthy link was delayed: p90 {} ms",
        steady.p90
    );
}

/// The rungs at thirty frames a second (`uplink::SCREEN_LADDER`), on a link with room for
/// them: once a share is past its opening (ten seconds, in which nothing above 3 Mb/s and
/// twenty frames a second is tried), the far end is shown well over twenty frames a
/// second of a full-size moving picture, close to real time, with the voice on time.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "a gate for an optimised build on a machine with cores to spare: --release -- --ignored gate_"]
async fn gate_a_fast_uplink_gets_thirty_frames_a_second() {
    let (w, h) = fast_size();
    let out = run(&Scenario {
        size: (w, h),
        content: Content::Busy,
        ..Scenario::new(Via::Quic, Some(LinkSpec::up(50_000_000)), 30)
    })
    .await;
    let opening = out.window(4_000, 10_000);
    let steady = out.window(18_000, 30_000);
    let clicks = out.clicks_late(4_000, 30_000);
    eprintln!(
        "fast uplink, {w}x{h} moving: {:.1} fps in the opening, {:.1} fps from 18 s (age p90 \
         {} ms, longest gap {} ms); voice clicks late by {clicks:?} ms",
        opening.fps, steady.fps, steady.p90, steady.freeze
    );
    assert!(
        steady.fps >= 26.0,
        "{w}x{h}: {:.1} frames a second at the rungs at thirty",
        steady.fps
    );
    assert!(steady.p90 <= 400, "{w}x{h}: p90 {} ms old", steady.p90);
    assert!(
        clicks.len() >= 20 && percentile(&clicks, 0.9) <= 150,
        "voice late: {clicks:?}"
    );
}

/// The picture size for [`gate_a_fast_uplink_gets_thirty_frames_a_second`]:
/// `FAST_SIZE=WxH`, 1280x720 unless set. (At 1920x1080 this harness's moving picture
/// costs the software encoder 25–30 ms a frame on a Ryzen 5 3600 with the far end decoding
/// in the same process: over its budget for thirty a second, so the engine keeps it at the
/// rungs of twenty, by design — `FAST_SIZE=1920x1080` shows that, and fails this gate.)
fn fast_size() -> (usize, usize) {
    std::env::var("FAST_SIZE")
        .ok()
        .and_then(|v| {
            let (w, h) = v.split_once('x')?;
            Some((w.parse().ok()?, h.parse().ok()?))
        })
        .unwrap_or((1280, 720))
}

/// **A share nobody steers sends what it always sent.** The encoder budgets each frame at
/// its bitrate over its frame rate, so frames a second are bits a second, and nothing
/// paces or gates a leg nobody reports on: a frame schedule that sends the rung's true
/// rate (as a steered leg now does) would pour a quarter more into a link nobody is
/// measuring. An unsteered leg keeps the schedule it always had (`media.rs`, `pump`).
/// Held to what `main` (125c3c1, the last release) makes in this same scenario, measured
/// on the machine the gates are run on: [`MAIN_UNSTEERED`].
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "a gate for an optimised build on a machine with cores to spare: --release -- --ignored gate_"]
async fn gate_an_unsteered_share_sends_what_it_always_did() {
    let out = run(&Scenario {
        size: (1280, 720),
        content: Content::Busy,
        camera: true,
        watcher_feedback: false,
        ..Scenario::new(Via::WebSocket, Some(LinkSpec::up(50_000_000)), 20)
    })
    .await;
    let [camera, screen] = [0, 1].map(|slot| out.made(slot, 8_000, 20_000));
    eprintln!(
        "unsteered: screen {:.1} fps, {:.0} kbit/s; camera {:.1} fps, {:.0} kbit/s — main: \
         {MAIN_UNSTEERED:?}",
        screen.0, screen.1, camera.0, camera.1
    );
    for (name, (fps, kbps), (was_fps, was_kbps)) in [
        ("screen", screen, MAIN_UNSTEERED[1]),
        ("camera", camera, MAIN_UNSTEERED[0]),
    ] {
        assert!(
            fps <= was_fps + 1.0 && kbps <= was_kbps * 1.05,
            "{name}: {fps:.1} fps, {kbps:.0} kbit/s against {was_fps:.1} and {was_kbps:.0} on main"
        );
        assert!(
            fps >= was_fps - 2.0 && kbps >= was_kbps * 0.8,
            "{name}: {fps:.1} fps, {kbps:.0} kbit/s — less than main ({was_fps:.1}, {was_kbps:.0})"
        );
    }
}

/// What `main` (125c3c1) made in [`gate_an_unsteered_share_sends_what_it_always_did`]'s
/// scenario, on a Ryzen 5 3600 (camera, screen): frames a second, kbit a second, over the
/// same twelve seconds. Measured twice: camera 23.2 / 23.0 fps, 469 / 466 kbit/s; screen
/// 14.8 / 14.8 fps, 2210 / 2210 kbit/s. (`15b77e7`, which gave unsteered legs the steered
/// schedule: camera 29.8 fps, 594–596 kbit/s; screen 19.9–20.0 fps, 2966–2980 kbit/s.)
const MAIN_UNSTEERED: [(f64, f64); 2] = [(23.2, 469.0), (14.8, 2210.0)];

/// **A portrait screen is sized like a landscape one.** The capture bounds a screen's
/// longer side, and the engine reckons a frame's size by it: a portrait 1080×1920 screen
/// on a modest link starts at 540×960 and earns 1080×1920 as a landscape one earns
/// 1920×1080 (`gate_a_still_screen_on_a_modest_link_is_shown_at_full_width`), and in
/// motion on a link too small for it is made smaller (`gate_a_moving_picture_…`).
/// Reckoned by its width, it read as a source that does not fill what is allowed, and
/// never grew.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "a gate for an optimised build on a machine with cores to spare: --release -- --ignored gate_"]
async fn gate_a_portrait_screen_is_sized_like_a_landscape_one() {
    let still = run(&Scenario {
        size: (1080, 1920),
        content: Content::Menu,
        ..Scenario::new(Via::Quic, Some(LinkSpec::up(600_000)), 45)
    })
    .await;
    let first = still.widths.first().map(|(_, long)| *long);
    let full_at = still
        .widths
        .iter()
        .find(|(_, long)| *long >= 1920)
        .map(|(at, _)| *at);
    let end: Vec<u32> = still
        .widths
        .iter()
        .filter(|(at, _)| *at >= 35_000)
        .map(|(_, long)| *long)
        .collect();
    let moving = run(&Scenario {
        size: (1080, 1920),
        content: Content::Busy,
        ..Scenario::new(Via::Quic, Some(LinkSpec::up(1_200_000)), 40)
    })
    .await;
    let moving_end: Vec<u32> = moving
        .widths
        .iter()
        .filter(|(at, _)| *at >= 30_000)
        .map(|(_, long)| *long)
        .collect();
    eprintln!(
        "portrait: still menu at 600 kbit/s first {first:?} long, full at {full_at:?} ms, the \
         last ten seconds {:?}; moving at 1.2 Mbit/s, the last ten seconds {:?}",
        end.iter().min().zip(end.iter().max()),
        moving_end.iter().min().zip(moving_end.iter().max())
    );
    assert!(
        first.is_some_and(|long| long < 1920),
        "did not start small: {first:?}"
    );
    assert!(
        full_at.is_some_and(|at| at <= 30_000),
        "never grew to full size: first at {full_at:?} ms"
    );
    assert!(
        !end.is_empty() && end.iter().all(|long| *long >= 1920),
        "not kept at full size: {end:?}"
    );
    assert!(
        !moving_end.is_empty() && moving_end.iter().all(|long| *long < 1920),
        "moving, kept at full size: {moving_end:?}"
    );
}

/// A screen that is not moving is drawn sharp at any bitrate — so on a modest link it is
/// shown at the full width of its source, once the link has shown it can carry the
/// keyframe, and not held at the width the rung alone would give it (1280 here). The
/// voice is held to the bound the slow-uplink gate holds it to.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "a gate for an optimised build on a machine with cores to spare: --release -- --ignored gate_"]
async fn gate_a_still_screen_on_a_modest_link_is_shown_at_full_width() {
    let out = run(&Scenario {
        size: (1920, 1080),
        content: Content::Menu,
        ..Scenario::new(Via::Quic, Some(LinkSpec::up(600_000)), 45)
    })
    .await;
    let full_at = out
        .widths
        .iter()
        .find(|(_, width)| *width >= 1920)
        .map(|(at, _)| *at);
    let end: Vec<u32> = out
        .widths
        .iter()
        .filter(|(at, _)| *at >= 35_000)
        .map(|(_, width)| *width)
        .collect();
    let clicks = out.clicks_late(4_000, 45_000);
    eprintln!(
        "still screen, 600 kbit/s: full width at {full_at:?} ms; widths over the last ten \
         seconds {:?}; voice clicks late by {clicks:?} ms",
        end.iter().min().zip(end.iter().max())
    );
    assert!(
        full_at.is_some_and(|at| at <= 30_000),
        "not at full width within 30 s: first at {full_at:?} ms"
    );
    assert!(
        !end.is_empty() && end.iter().all(|width| *width >= 1920),
        "not kept at full width: {end:?}"
    );
    assert!(
        clicks.len() >= 30 && percentile(&clicks, 0.9) <= 700,
        "voice queued behind the climb: clicks arrived {clicks:?} ms late"
    );
}

/// Motion at full width needs about twice the top rung's bitrate to be anything but
/// blocks. On a link whose rung would give it full width — and on a small one — a
/// moving picture ends up smaller than its source, and stays there.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "a gate for an optimised build on a machine with cores to spare: --release -- --ignored gate_"]
async fn gate_a_moving_picture_is_not_kept_at_full_width_on_a_link_too_small_for_it() {
    for bps in [1_200_000u64, 3_000_000] {
        let out = run(&Scenario {
            size: (1920, 1080),
            content: Content::Busy,
            ..Scenario::new(Via::Quic, Some(LinkSpec::up(bps)), 40)
        })
        .await;
        let end: Vec<u32> = out
            .widths
            .iter()
            .filter(|(at, _)| *at >= 30_000)
            .map(|(_, width)| *width)
            .collect();
        let steady = out.window(30_000, 40_000);
        eprintln!(
            "moving picture, {bps} bit/s: widths over the last ten seconds {:?}, {:.1} fps",
            end.iter().min().zip(end.iter().max()),
            steady.fps
        );
        assert!(
            !end.is_empty() && end.iter().all(|width| *width < 1920),
            "{bps}: kept at full width: {end:?}"
        );
        assert!(steady.fps >= 5.0, "{bps}: {:.1} fps", steady.fps);
    }
}

/// A capture that hands over a frame only when the screen changes (a Windows monitor,
/// Android) hands over nothing once it stops — and the frame it last sent, the moment a
/// page appeared, was coded coarse. A capture that grabs at a steady rate gives the
/// encoder the same picture again and it is refined to sharp; this one is sent again for
/// the same — until the encoder's quantiser says it is sharp, and long enough for the
/// size to be chosen by — and then left alone. On a link that affords it, the picture
/// gets to full width this way, as a steady capture's would.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "a gate for an optimised build on a machine with cores to spare: --release -- --ignored gate_"]
async fn gate_a_still_picture_from_a_capture_of_changes_is_sharpened_then_left_alone() {
    let out = run(&Scenario {
        size: (1920, 1080),
        content: Content::Menu,
        changes_only: true,
        ..Scenario::new(Via::WebSocket, Some(LinkSpec::up(2_000_000)), 30)
    })
    .await;
    let clicks = out.clicks_late(2_000, 30_000);
    // Frames shown at each size: the capture hands over one per size it is asked for,
    // and the engine sends it again until it is sharp.
    let mut sizes: Vec<(u32, usize)> = Vec::new();
    for (_, width) in &out.widths {
        match sizes.last_mut() {
            Some((w, n)) if w == width => *n += 1,
            _ => sizes.push((*width, 1)),
        }
    }
    let last = out.widths.last().map(|(at, _)| *at);
    eprintln!(
        "a capture of changes: frames shown per size {sizes:?}, the last at {last:?} ms; the \
         last shown against the last painted {:?} dB; voice clicks late by {clicks:?} ms",
        out.last_psnr
    );
    assert!(
        sizes.last().is_some_and(|(width, _)| *width >= 1920),
        "never at full width: {sizes:?}"
    );
    // Sharp: a page of text at full width, the floor quantiser reached or nearly.
    assert!(
        out.last_psnr.is_some_and(|db| db >= SHARP_DB),
        "left coarse: {:?} dB against the picture",
        out.last_psnr
    );
    // ... and then left alone: nothing for the last ten seconds.
    assert!(
        last.is_some_and(|at| at < 20_000),
        "sent again without end: the last frame at {last:?} ms, {sizes:?}"
    );
    assert!(percentile(&clicks, 0.9) <= 150, "voice late: {clicks:?}");
}

/// What the far end shows of the still menu at full width against what was painted, luma
/// below the stamp, once it has been sharpened: 49.3 dB measured (the floor quantiser);
/// left as the opening keyframe and the frames that paid for it, about 37.
const SHARP_DB: f64 = 45.0;

/// A link of `bps` that stops for `len` ms every `every` ms, from ten seconds in.
fn hiccups(bps: u64, len: u64, every: u64, until: u64) -> Schedule {
    let mut up = vec![(0, bps)];
    let mut at = 10_000;
    while at < until {
        up.push((at, 0));
        up.push((at + len, bps));
        at += every;
    }
    up
}

/// A path that stops for a moment now and then is not a slow one, and must not come to
/// be treated as one. (It did: each stop was read as the link's capacity, a cut at a
/// time, and a 20 Mbit/s link that hiccuped every ten seconds was at the bottom rung and
/// a frame every other second inside a minute.)
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "a gate for an optimised build on a machine with cores to spare: --release -- --ignored gate_"]
async fn gate_a_link_that_hiccups_is_not_talked_down() {
    hiccuping_link_keeps_its_rate(Via::WebSocket).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "a gate for an optimised build on a machine with cores to spare: --release -- --ignored gate_"]
async fn gate_a_link_that_hiccups_is_not_talked_down_on_quic() {
    hiccuping_link_keeps_its_rate(Via::Quic).await;
}

async fn hiccuping_link_keeps_its_rate(via: Via) {
    // 150 ms of nothing every four seconds, six times over.
    let link = LinkSpec::up_schedule(hiccups(50_000_000, 150, 4_000, 34_000));
    let out = run(&Scenario::new(via, Some(link), 34)).await;
    let before = out.window(4_000, 10_000);
    let later = out.window(22_000, 34_000);
    eprintln!(
        "hiccups ({via:?}): {:.1} fps before them; {:.1} fps over the last three (age p90 {}          ms, longest gap {} ms)",
        before.fps, later.fps, later.p90, later.freeze
    );
    // What a stall costs is the frames that could not be sent during it and a moment's
    // hold after. Not the rate: the share is still moving as it did before them.
    assert!(
        later.fps >= 8.0 && later.fps >= before.fps * 0.6,
        "the share was talked down by the stalls: {:.1} frames a second after them, {:.1}          before",
        later.fps,
        before.fps
    );
    assert!(
        later.p90 <= 700,
        "frames are arriving late between the stalls: p90 {} ms",
        later.p90
    );
}

/// ... and there is a way back from however low a moment's trouble takes the rate. (There
/// was not: under what the lowest rungs need, a trial of more could never complete, and
/// a three-second dip left a share at the bottom for the rest of the call.)
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "a gate for an optimised build on a machine with cores to spare: --release -- --ignored gate_"]
async fn gate_a_dip_to_almost_nothing_is_recovered_from() {
    let link = LinkSpec::up_schedule(vec![(0, 50_000_000), (6_000, 100_000), (9_000, 50_000_000)]);
    let out = run(&Scenario::new(Via::Quic, Some(link), 60)).await;
    let before = out.window(3_000, 6_000);
    let after = out.window(48_000, 60_000);
    eprintln!(
        "dip: {:.1} fps before it, {:.1} fps from forty seconds after (age p90 {} ms)",
        before.fps, after.fps, after.p90
    );
    assert!(
        after.fps >= 8.0 && after.fps >= before.fps * 0.6,
        "the share never came back from the dip: {:.1} frames a second long after it,          {:.1} before",
        after.fps,
        before.fps
    );
}

/// "Adaptive video", switched off and on again in the middle of a share. Off is the way
/// out if adapting ever misbehaves on some network, so it has to *be* a way out: the
/// video goes on, unsteered, the moment it is flipped — not a picture frozen waiting for
/// reports the sender has just stopped listening to. And on again has to mean steered
/// again, without hanging up first.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "a gate for an optimised build on a machine with cores to spare: --release -- --ignored gate_"]
async fn gate_adaptive_video_can_be_switched_off_and_on_mid_call() {
    let out = run(&Scenario {
        sharer_adaptive: vec![(10_000, false), (20_000, true)],
        ..Scenario::new(Via::Quic, Some(LinkSpec::up(800_000)), 65)
    })
    .await;
    let steered = out.window(5_000, 10_000);
    let unsteered = out.window(13_000, 20_000);
    // Not at once. Ten seconds unsteered into a link a quarter the size leave a queue
    // ten seconds deep, and everything waits its turn in it — the question that asks
    // the far end whether it reports, and the acknowledgements its answers ride on,
    // included. Steering resumes when that has drained, which is anything from a few
    // seconds to a quarter of a minute after the switch; the promise is that it does.
    let again = out.window(55_000, 65_000);
    eprintln!(
        "adaptive on: {:.1} fps, age p90 {} ms | off: {:.1} fps, age p90 {} ms, worst {} ms |          on again: {:.1} fps, age p90 {} ms",
        steered.fps,
        steered.p90,
        unsteered.fps,
        unsteered.p90,
        unsteered.worst,
        again.fps,
        again.p90
    );
    assert!(
        steered.fps >= 3.0 && steered.p90 <= 1200,
        "not steered to begin with: {:.1} fps, p90 {} ms",
        steered.fps,
        steered.p90
    );
    // Off: frames keep coming (it is not waiting on anything), and — this being a link a
    // quarter the size of what an unsteered sender asks of it — they fall behind, which
    // is what the switch promises: the sender as it was before any of this.
    assert!(
        unsteered.frames >= 5,
        "switching adaptive video off froze the share: {} frames in seven seconds",
        unsteered.frames
    );
    assert!(
        unsteered.worst > steered.p90.max(1200),
        "switched off, the share is still being held to the link (worst age {} ms)",
        unsteered.worst
    );
    // On again: steered again, once what the unsteered stretch queued has drained.
    assert!(
        again.fps >= 3.0 && again.p90 <= 1500,
        "switched back on, the share did not come back under control: {:.1} fps, p90 {} ms",
        again.fps,
        again.p90
    );
}

/// ... and it is *this end's* switch. The other person turning theirs off changes how
/// they send, and nothing about how this end is steered: they go on reporting. (As first
/// written, off also stopped the reports — and a sender whose reports stop mid-call
/// cannot tell that from a link that has gone, so one person's switch froze the other
/// person's share to a frame every two seconds.)
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "a gate for an optimised build on a machine with cores to spare: --release -- --ignored gate_"]
async fn gate_the_other_side_switching_adaptive_video_off_does_not_touch_this_sides_share() {
    let out = run(&Scenario {
        watcher_adaptive: vec![(8_000, false)],
        ..Scenario::new(Via::Quic, Some(LinkSpec::up(800_000)), 24)
    })
    .await;
    let before = out.window(4_000, 8_000);
    let after = out.window(11_000, 24_000);
    eprintln!(
        "watcher's switch off at 8 s: {:.1} fps (age p90 {} ms) before, {:.1} fps (age p90 {}          ms, longest gap {} ms) after",
        before.fps, before.p90, after.fps, after.p90, after.freeze
    );
    assert!(
        after.fps >= 3.0 && after.fps >= before.fps * 0.6,
        "the watcher's switch froze the sharer's video: {:.1} fps after, {:.1} before",
        after.fps,
        before.fps
    );
    assert!(
        after.p90 <= 1200,
        "the watcher's switch left the sharer unsteered: age p90 {} ms",
        after.p90
    );
}

// ── Every kind of bad link worth naming ─────────────────────────────────────────────

/// One row of the matrix: a scenario, and the phases of it worth reporting separately
/// (`(label, from ms, to ms)`).
struct Case {
    name: &'static str,
    scenario: Scenario,
    phases: Vec<(&'static str, u32, u32)>,
}

fn cases(size: (usize, usize)) -> Vec<Case> {
    const FAST: u64 = 100_000_000;
    let base = |via: Via, link: Option<LinkSpec>, secs: u64| Scenario {
        size,
        content: Content::Desktop,
        share_at_ms: 3_000,
        verbose: std::env::var("MATRIX_VERBOSE").is_ok(),
        ..Scenario::new(via, link, secs)
    };
    // The share starts at 3 s; "start" is its first five seconds, "steady" the rest.
    let whole = |secs: u32| vec![("start", 3_000, 8_000), ("steady", 8_000, secs * 1000)];
    let mut out = Vec::new();
    let mut case =
        |name: &'static str, scenario: Scenario, phases: Vec<(&'static str, u32, u32)>| {
            out.push(Case {
                name,
                scenario,
                phases,
            });
        };

    for (tag, via) in [("ws", Via::WebSocket), ("quic", Via::Quic)] {
        let name =
            |rest: &str| -> &'static str { Box::leak(format!("{tag}-{rest}").into_boxed_str()) };
        // A healthy link, as the control.
        case(
            name("fast"),
            base(via, Some(LinkSpec::up(FAST)), 20),
            whole(20),
        );
        // The sharer's uplink, from generous to hopeless. Voice alone is 112 kbit/s.
        for (label, bps) in [
            ("up2m", 2_000_000),
            ("up800k", 800_000),
            ("up500k", 500_000),
            ("up250k", 250_000),
            ("up150k", 150_000),
        ] {
            case(
                name(label),
                base(via, Some(LinkSpec::up(bps)), 30),
                whole(30),
            );
        }
        // The same slow uplink with moving video on screen instead of a page of text.
        case(
            name("up800k-busy"),
            Scenario {
                content: Content::Busy,
                ..base(via, Some(LinkSpec::up(800_000)), 30)
            },
            whole(30),
        );
        // ... and with nothing moving at all.
        case(
            name("up500k-still"),
            Scenario {
                content: Content::Still,
                ..base(via, Some(LinkSpec::up(500_000)), 30)
            },
            whole(30),
        );
        // Sharing the instant the call connects, before anything is known about the peer.
        case(
            name("up500k-immediate"),
            Scenario {
                share_at_ms: 0,
                ..base(via, Some(LinkSpec::up(500_000)), 30)
            },
            vec![("start", 0, 8_000), ("steady", 8_000, 30_000)],
        );
        // An ordinary router rather than an endless queue: 300 ms deep, then it drops.
        case(
            name("up800k-queue300"),
            base(via, Some(LinkSpec::up(800_000).queue(300)), 30),
            whole(30),
        );
        // The WATCHER's downlink is the small one; the sharer's uplink is fine.
        case(
            name("down800k"),
            Scenario {
                watcher_via: via,
                watcher_link: Some(LinkSpec::down(800_000)),
                ..base(via, None, 30)
            },
            whole(30),
        );
        // A long path: 300 ms each way, with and without a small uplink.
        case(
            name("fast-rtt600"),
            base(via, Some(LinkSpec::up(FAST).delay(300)), 25),
            whole(25),
        );
        case(
            name("up800k-rtt600"),
            base(via, Some(LinkSpec::up(800_000).delay(300)), 30),
            whole(30),
        );
        // A path whose latency wanders by up to 150 ms.
        case(
            name("fast-jitter150"),
            base(via, Some(LinkSpec::up(FAST).jitter(150)), 25),
            whole(25),
        );
        case(
            name("up2m-jitter150"),
            base(via, Some(LinkSpec::up(2_000_000).jitter(150)), 30),
            whole(30),
        );
        // The link collapses mid-share and comes back.
        case(
            name("cliff"),
            base(
                via,
                Some(LinkSpec::up_schedule(vec![
                    (0, FAST),
                    (12_000, 400_000),
                    (27_000, FAST),
                ])),
                50,
            ),
            vec![
                ("before", 6_000, 12_000),
                ("falling", 12_000, 17_000),
                ("low", 17_000, 27_000),
                ("rising", 27_000, 37_000),
                ("after", 37_000, 50_000),
            ],
        );
        // The link goes away entirely for five seconds.
        case(
            name("outage"),
            base(
                via,
                Some(LinkSpec::up_schedule(vec![
                    (0, 2_000_000),
                    (12_000, 0),
                    (17_000, 2_000_000),
                ])),
                35,
            ),
            vec![
                ("before", 6_000, 12_000),
                ("out", 12_000, 17_000),
                ("back", 17_000, 22_000),
                ("after", 22_000, 35_000),
            ],
        );
        // The link stops for a moment every few seconds — a Wi-Fi scan — and is
        // otherwise what it was: ample, and not.
        for (label, bps) in [("hiccups", FAST), ("up2m-hiccups", 2_000_000)] {
            case(
                name(label),
                base(
                    via,
                    Some(LinkSpec::up_schedule(hiccups(bps, 150, 5_000, 45_000))),
                    45,
                ),
                vec![
                    ("before", 6_000, 10_000),
                    ("first", 10_000, 25_000),
                    ("later", 25_000, 45_000),
                ],
            );
        }
        // Three seconds of almost nothing, and then the link as it was.
        case(
            name("dip"),
            base(
                via,
                Some(LinkSpec::up_schedule(vec![
                    (0, FAST),
                    (12_000, 100_000),
                    (15_000, FAST),
                ])),
                75,
            ),
            vec![
                ("before", 6_000, 12_000),
                ("dip", 12_000, 15_000),
                ("after 15 s", 15_000, 30_000),
                ("after 30 s", 30_000, 45_000),
                ("after 45 s", 45_000, 60_000),
                ("after 60 s", 60_000, 75_000),
            ],
        );
        // The watcher is a client from before video feedback existed.
        case(
            name("up800k-oldpeer"),
            Scenario {
                watcher_feedback: false,
                ..base(via, Some(LinkSpec::up(800_000)), 30)
            },
            whole(30),
        );
    }
    // Loss is a UDP thing: TCP hides it as delay, and the forwarder cannot lose a byte.
    for (name, spec) in [
        ("quic-fast-loss3", LinkSpec::up(FAST).loss(0.03)),
        ("quic-up2m-loss3", LinkSpec::up(2_000_000).loss(0.03)),
        ("quic-up2m-loss10", LinkSpec::up(2_000_000).loss(0.10)),
    ] {
        case(name, base(Via::Quic, Some(spec), 30), whole(30));
    }
    out
}

/// Run the matrix (or the rows whose name contains `MATRIX`) and print what the far end
/// saw. Asserts nothing: it is the instrument, and the numbers are judged by reading
/// them. `MATRIX_SIZE=1280x720` changes the screen; `MATRIX_VERBOSE=1` adds the engine's
/// own second-by-second account.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
#[ignore = "an instrument, not a gate: run in release with --ignored --nocapture"]
async fn matrix() {
    let size = std::env::var("MATRIX_SIZE")
        .ok()
        .and_then(|s| {
            let (w, h) = s.split_once('x')?;
            Some((w.parse().ok()?, h.parse().ok()?))
        })
        .unwrap_or((1920, 1080));
    let only = std::env::var("MATRIX").unwrap_or_default();
    let exact = std::env::var("MATRIX_EXACT").is_ok();
    for case in cases(size) {
        if (exact && case.name != only) || (!exact && !case.name.contains(only.as_str())) {
            continue;
        }
        // `MATRIX_NOSHARE=1`: the same call with the share never started — what the
        // link does to the voice by itself, to read the other rows against.
        let mut scenario = case.scenario.clone();
        if std::env::var("MATRIX_NOSHARE").is_ok() {
            scenario.share_at_ms = u64::MAX / 2;
        }
        let out = run(&scenario).await;
        let share_at = case.scenario.share_at_ms as u32;
        let first = out
            .ages
            .iter()
            .find(|(at, _)| *at >= share_at)
            .map(|(at, _)| at - share_at);
        println!(
            "CASE {:<22} first frame {}",
            case.name,
            first.map_or("NEVER".to_string(), |ms| format!("after {ms} ms"))
        );
        for (label, from, to) in &case.phases {
            let w = out.window(*from, *to);
            let clicks = out.clicks_late(*from, *to);
            let expected = (to - from) / 1000;
            println!(
                "ROW  {:<22} {:<8} video {:>5.1} fps  age p50 {:>6} p90 {:>6} max {:>6}  \
                 freeze {:>5} ms | voice {:>2}/{:<2} clicks, late p50 {:>5} max {:>5} ms",
                case.name,
                label,
                w.fps,
                fmt_ms(w.p50),
                fmt_ms(w.p90),
                fmt_ms(w.worst),
                w.freeze,
                clicks.len(),
                expected,
                fmt_ms(percentile(&clicks, 0.5)),
                fmt_ms(clicks.last().copied().unwrap_or(u32::MAX)),
            );
        }
    }
}

fn fmt_ms(ms: u32) -> String {
    if ms == u32::MAX {
        "-".to_string()
    } else {
        ms.to_string()
    }
}

/// How a share climbs to the rungs at thirty through a link that carries them, second by
/// second from the engine's own account: when it is first at 4.5 and at 6 Mb/s, every
/// change of rung (with `C` where a ceiling is believed and `H` for a hold), what it sent
/// at the top, and the voice. `CLIMB_BPS` (8 and 6 Mbit/s unless set), `CLIMB_SECS` (180),
/// `CLIMB_SIZE` (1280x720: at 1920x1080 the software encoder here cannot take thirty a
/// second within its budget, and the rungs at thirty stay closed for that alone);
/// `CLIMB_ONLY=busy-false` (content, restarting encoder) for one case, `CLIMB_VERBOSE`
/// for the engine's account second by second.
/// Run one at a time — it is timing the machine as much as the link:
/// `cargo test --release --test share_uplink -- --ignored --nocapture --test-threads=1 climb_to_thirty`
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "an instrument: run in release with --ignored --nocapture --test-threads=1"]
async fn climb_to_thirty() {
    let env = |k: &str| std::env::var(k).ok();
    let links: Vec<u64> = env("CLIMB_BPS")
        .map(|v| v.split(',').filter_map(|b| b.parse().ok()).collect())
        .unwrap_or_else(|| vec![8_000_000, 6_000_000]);
    let secs = env("CLIMB_SECS")
        .and_then(|v| v.parse().ok())
        .unwrap_or(180);
    let size = env("CLIMB_SIZE")
        .and_then(|v| {
            let (w, h) = v.split_once('x')?;
            Some((w.parse().ok()?, h.parse().ok()?))
        })
        .unwrap_or((1280, 720));
    for bps in links {
        for (content, name) in [
            (Content::Busy, "busy"),
            (Content::Smooth, "smooth"),
            (Content::Desktop, "desktop"),
        ] {
            for coarse in [false, true] {
                // (A page scrolling three seconds in six — what the encoder sends least of —
                // only when asked for by name.)
                let only = env("CLIMB_ONLY");
                if only
                    .as_ref()
                    .is_some_and(|only| *only != format!("{name}-{coarse}"))
                    || (only.is_none() && content == Content::Desktop)
                {
                    continue;
                }
                let out = run(&Scenario {
                    size,
                    content,
                    coarse,
                    verbose: env("CLIMB_VERBOSE").is_some(),
                    ..Scenario::new(Via::Quic, Some(LinkSpec::up(bps)), secs)
                })
                .await;
                let mut seen = Vec::new();
                let (mut last, mut thirty, mut top) = (String::new(), None, None);
                for (at, line) in out.accounts.iter().filter(|(_, l)| l.starts_with("screen")) {
                    let rung = line
                        .split("; rung ")
                        .nth(1)
                        .and_then(|r| r.split(" kbit/s").next())
                        .map(|r| r.replace(" (", ":"))
                        .unwrap_or_default();
                    let mark = format!(
                        "{rung}{}{}",
                        if line.contains("(ceiling") { "C" } else { "" },
                        if line.contains(", holding") { "H" } else { "" }
                    );
                    if rung.ends_with(":4500") {
                        thirty.get_or_insert(*at);
                    }
                    if rung.ends_with(":6000") {
                        thirty.get_or_insert(*at);
                        top.get_or_insert(*at);
                    }
                    if mark != last {
                        seen.push(format!("{:.0}s {mark}", *at as f64 / 1000.0));
                        last = mark;
                    }
                }
                let to = secs as u32 * 1000;
                let clicks = out.clicks_late(4_000, to);
                let (fps, kbps) = out.made(1, to.saturating_sub(30_000), to);
                eprintln!(
                    "{bps:>8} {name:>6} {}: at 4.5 or 6 Mb/s from {thirty:?} ms, at 6 from {top:?} \
                     ms; last 30 s {fps:.1} fps {kbps:.0} kbit/s; clicks late p90 {} worst {} ms | {}",
                    if coarse { "restarting" } else { "software  " },
                    percentile(&clicks, 0.9),
                    clicks.last().copied().unwrap_or(0),
                    seen.join(" ")
                );
            }
        }
    }
}

/// What this file's own link really carries at a nominal rate: chunks of the sizes the
/// forwarders hand it (a QUIC datagram, a TCP read of up to 1200 bytes) offered at a
/// quarter more than the rate for three seconds, and how much came out in that time.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "an instrument: run in release with --ignored --nocapture"]
async fn link_capacity() {
    for bps in [
        800_000u64, 3_000_000, 6_000_000, 8_000_000, 20_000_000, 50_000_000,
    ] {
        for size in [1200usize, 1452] {
            let epoch = Instant::now();
            let spec = LinkSpec::up(bps);
            let pipe = Pipe::new(spec.up.clone(), &spec, epoch);
            let got = Arc::new(AtomicUsize::new(0));
            let every = size as f64 * 8.0 / (bps as f64 * 1.25);
            let start = Instant::now();
            let mut n = 0u64;
            while start.elapsed() < Duration::from_secs(3) {
                while n as f64 * every <= start.elapsed().as_secs_f64() {
                    let got = got.clone();
                    pipe.push(
                        vec![0; size],
                        Box::new(move |b: Vec<u8>, _| {
                            got.fetch_add(b.len(), Ordering::Relaxed);
                        }),
                    );
                    n += 1;
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            let carried = got.load(Ordering::Relaxed) as f64 * 8.0 / 3.0;
            eprintln!(
                "{:>5.1} Mbit/s nominal, {size}-byte chunks: carried {:.2} Mbit/s ({:.0} %)",
                bps as f64 / 1e6,
                carried / 1e6,
                carried / bps as f64 * 100.0
            );
        }
    }
}

/// What the software encoder actually produces for a page of text at each rung: the
/// keyframe, and ordinary frames while the page scrolls and while it sits still. The
/// ladder is only as good as the encoder's willingness to follow it, and this is the
/// instrument that says how willing it is.
#[test]
#[ignore = "an instrument: run in release with --ignored --nocapture"]
fn encoder_sizes() {
    let epoch = Instant::now();
    println!(
        "{:>5} {:>5} {:>4} | {:>8} | {:>26} | {:>26} | {:>9} | {:>9}",
        "width",
        "kbps",
        "fps",
        "IDR kB",
        "scroll: kbit/s avg/max kB skip",
        "still: kbit/s avg/max kB skip",
        "ms/frame",
        "source ms"
    );
    for rung in client_core::media::uplink::SCREEN_LADDER {
        let want = Arc::new(AtomicU32::new(rung.width));
        let content = match std::env::var("MATRIX_CONTENT").as_deref() {
            Ok("busy") => Content::Busy,
            _ => Content::Desktop,
        };
        let mut screen = StampedScreen::new(epoch, (1920, 1080), content, want);
        let mut enc = video::Encoder::realtime(video::Content::Screen).unwrap();
        enc.set_rate(rung.bitrate, rung.fps);
        let every = (20.0 / rung.fps).round() as u32;
        let mut idr = 0usize;
        // [scroll, still]: bytes, frames encoded, largest, skipped, source frames
        let mut tally = [(0usize, 0u32, 0usize, 0u32, 0u32); 2];
        let mut spent = Duration::ZERO;
        let mut encoded = 0u32;
        // What the test's own source costs to paint and scale a frame: in the engine
        // tests it runs on the engine's thread, inside the tick, before the encode.
        let mut painting = Duration::ZERO;
        for n in 0..360u32 {
            let painted = Instant::now();
            let frame = screen.paint_frame(50).unwrap();
            painting += painted.elapsed();
            if n % every != 0 {
                continue;
            }
            let phase = usize::from((n / 60) % 2 == 1);
            let started = Instant::now();
            let out = enc.encode(&frame).unwrap();
            spent += started.elapsed();
            encoded += 1;
            if n == 0 {
                idr = out.len();
                continue;
            }
            let t = &mut tally[phase];
            t.4 += 1;
            if out.is_empty() {
                t.3 += 1;
            } else {
                t.0 += out.len();
                t.1 += 1;
                t.2 = t.2.max(out.len());
            }
        }
        let cell = |t: (usize, u32, usize, u32, u32)| {
            let secs = t.4 as f64 / rung.fps as f64;
            format!(
                "{:>7.0} {:>5.1}/{:>5.1} {:>3}",
                t.0 as f64 * 8.0 / 1000.0 / secs,
                t.0 as f64 / 1000.0 / t.1.max(1) as f64,
                t.2 as f64 / 1000.0,
                t.3
            )
        };
        println!(
            "{:>5} {:>5} {:>4} | {:>8.1} | {:>26} | {:>26} | {:>9.1} | {:>9.1}",
            rung.width,
            rung.bitrate / 1000,
            rung.fps,
            idr as f64 / 1000.0,
            cell(tally[0]),
            cell(tally[1]),
            spent.as_secs_f64() * 1000.0 / encoded as f64,
            painting.as_secs_f64() * 1000.0 / 360.0
        );
    }
}

/// How good the picture is, not how many bytes it took: PSNR of what a decoder shows
/// against what was captured, mid-scroll and at intervals after the page stops, plus a
/// crop of each written out to look at (`QUALITY_OUT=dir`). Text has to end up sharp
/// once it stops moving, whatever happened while it moved.
#[test]
#[ignore = "an instrument: run in release with --ignored --nocapture"]
fn encoder_quality() {
    let epoch = Instant::now();
    let out_dir = std::env::var("QUALITY_OUT").ok();
    let tag = std::env::var("QUALITY_TAG").unwrap_or_else(|_| "x".into());
    println!(
        "{:>5} {:>5} {:>4} | PSNR dB: {:>7} {:>7} {:>7} {:>7} | shown fps while scrolling",
        "width", "kbps", "fps", "scroll", "+0.1s", "+1s", "+2.5s"
    );
    for rung in client_core::media::uplink::SCREEN_LADDER {
        let want = Arc::new(AtomicU32::new(rung.width));
        let mut screen = StampedScreen::new(epoch, (1920, 1080), Content::Desktop, want);
        let mut enc = video::Encoder::realtime(video::Content::Screen).unwrap();
        enc.set_rate(rung.bitrate, rung.fps);
        let mut dec = video::Decoder::new().unwrap();
        let every = (20.0 / rung.fps).round() as u32;
        let mut shown: Option<video::Frame> = None;
        let mut psnr = [0f64; 4];
        let mut scroll_frames = 0u32;
        for n in 0..112u32 {
            let frame = screen.paint_frame(50).unwrap();
            if n % every == 0 {
                let out = enc.encode(&frame).unwrap();
                if !out.is_empty() {
                    if let Ok(Some(f)) = dec.decode(&out) {
                        shown = Some(f);
                        scroll_frames += u32::from((20..60).contains(&n));
                    }
                }
            }
            let at = match n {
                40 => 0,
                62 => 1,
                80 => 2,
                110 => 3,
                _ => continue,
            };
            let Some(shown) = shown.as_ref() else {
                continue;
            };
            // Luma only, skipping the stamp row (it changes every frame by design).
            let (w, h) = (frame.width, frame.height);
            let top = w / STAMP_BITS + 2;
            let mut se = 0f64;
            for i in top * w..w * h {
                let d = frame.i420[i] as f64 - shown.i420[i] as f64;
                se += d * d;
            }
            let mse = se / ((h - top) * w) as f64;
            psnr[at] = if mse <= 0.0 {
                99.0
            } else {
                10.0 * (255.0f64 * 255.0 / mse).log10()
            };
            if let (Some(dir), true) = (out_dir.as_ref(), at == 0 || at == 2) {
                // A 640x360 crop from the middle of the document, as a PGM.
                let (cw, ch) = (640.min(w), 360.min(h));
                let (x0, y0) = (w / 2 - cw / 2, h / 2 - ch / 2);
                let mut pgm = format!("P5\n{cw} {ch}\n255\n").into_bytes();
                for y in y0..y0 + ch {
                    pgm.extend_from_slice(&shown.i420[y * w + x0..y * w + x0 + cw]);
                }
                let name = format!(
                    "{dir}/{tag}-{}w-{}k-{}.pgm",
                    rung.width,
                    rung.bitrate / 1000,
                    if at == 0 { "scroll" } else { "still1s" }
                );
                let _ = std::fs::write(name, pgm);
            }
        }
        println!(
            "{:>5} {:>5} {:>4} |          {:>7.1} {:>7.1} {:>7.1} {:>7.1} | {:>4.1}",
            rung.width,
            rung.bitrate / 1000,
            rung.fps,
            psnr[0],
            psnr[1],
            psnr[2],
            psnr[3],
            scroll_frames as f64 / 2.0
        );
    }
}
