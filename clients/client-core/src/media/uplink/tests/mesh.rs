//! `world` with its one link made many: a [`Fan`] over a [`Path`] per viewer, against a
//! model of a group share — one encoder; a pacer per pair; the sharer's **one uplink**,
//! which every pair's voice, share sound, thumbnails and video queue in, in the order
//! they were handed to it; behind it a downlink per viewer, with its own capacity and
//! latency; each far end measuring the voice and reporting, exactly as `world`'s does.
//!
//! The voice is on every pair, as it is in a mesh: N−1 copies of every 20 ms frame leave
//! the sharer's uplink together. It is each pair's probe and the thing each pair's
//! `Path` protects — and since a queue in the uplink is in front of all of them, the one
//! thing every `Path` sees at once.
//!
//! What was added to it for what the engine does that the first model did not:
//! * **What each viewer asks for.** A pair given a page schedule ([`Pair::page`]: how the
//!   viewer's page shows the share, from when) runs the viewer's own `want` logic
//!   (`group::want::Focus`, hysteresis and all) and its `want`s reach the sharer a one-way
//!   trip later; the sharer's Fan starts every such viewer on the thumbnail, as the engine
//!   does for one that has said nothing. Without one, a viewer wants the full stream from
//!   the start, as in the first model.
//! * **Legs that drop and come back** ([`Mesh::drop_leg`], [`Mesh::rejoin`]): nothing
//!   crosses a dropped leg; the new one has a new `Path`, new sequences, and the viewer
//!   says its `want` again.
//! * **Trouble on the sharer's uplink**: its capacity is a schedule (dips, outages), and
//!   [`Mesh::up_loss`] loses packets on it — each pair's own connection sends a lost one
//!   again a round trip later, holding up the rest of that pair's (not the others').
//! * **Downlinks shared between sharers** ([`Mesh::shared_down`]): what crosses the uplink
//!   is handed to `room`, which runs every member's one downlink for every share at once.

use super::super::*;
use super::world::{Content, CELL, VOICE_BYTES};
use crate::media::fan::{Fan, Layer, Rules};
use crate::media::group::want::Focus;

#[derive(Clone, Copy)]
pub(super) enum Packet {
    Voice {
        seq: u64,
        sent: u64,
    },
    /// The share's own sound, to a full-stream viewer.
    Sound,
    Cell {
        seq: u64,
        last_of: u64,
        frame: usize,
    },
}

pub(super) struct Frame {
    pub(super) captured: u64,
    pub(super) key: bool,
    pub(super) thumb: bool,
}

/// One viewer's pair: what the sharer holds for it, its downlink, its far end.
pub(super) struct Pair {
    pub(super) id: u32,
    pub(super) gone: bool,
    pub(super) joined: u64,
    // ── the sender's side of it ──
    pacer: Pacer,
    queue: VecDeque<(Packet, usize, bool, u64)>, // packet, bytes, first of its frame, queued at
    pub(super) backlog: usize,
    head_due: Option<Instant>,
    seq: u64,
    // ── its downlink: `(from ms, bits per second)`, one-way latency, and loss ──
    pub(super) down: Vec<(u64, u64)>,
    pub(super) delay: u64,
    /// Share of packets lost on the downlink and sent again a round trip later, holding
    /// up everything behind them (a reliable transport's head-of-line blocking).
    pub(super) loss: f64,
    bucket: f64,
    /// Through the uplink, waiting for the downlink: packet, bytes, and how much later it
    /// lands for having been lost on the uplink and sent again.
    relay: VecDeque<(Packet, usize, u64)>,
    pub(super) flying: VecDeque<(u64, Packet)>,
    // ── what the viewer asks for, and its leg ──
    /// How the viewer's page shows the share, from when: `(ms, layer)`. Empty: it wants
    /// the full stream from the start and never says otherwise (the first model).
    pub(super) page: Vec<(u64, Layer)>,
    focus: Focus,
    /// `want`s on their way to the sharer: when they arrive, what they say. And the last
    /// one that did (the sharer's record of it outlives a leg).
    wants: VecDeque<(u64, Layer)>,
    pub(super) asked: Option<Layer>,
    /// The pair's leg is down, since then.
    pub(super) down_at: Option<u64>,
    // ── the far end ──
    voice_count: u32,
    voice_lo: Option<i32>,
    voice_heard_at: u64,
    opened: Option<u64>,
    opened_at: u64,
    last_report: u64,
    report_due: bool,
    back: VecDeque<(u64, Report)>,
    // ── what happened ──
    /// `(arrived ms, how long it took ms)` of every voice frame.
    pub(super) voice_late: Vec<(u64, i64)>,
    /// `(frame, ms)` of every frame shown whole.
    pub(super) shown: Vec<(usize, u64)>,
    /// Milliseconds its `Path` held, in all; and milliseconds it held the others down.
    pub(super) held_ms: u64,
    pub(super) binding_ms: Vec<u64>,
}

impl Pair {
    fn new(id: u32, ms: u64, t0: Instant, delay: u64) -> Pair {
        Pair {
            id,
            gone: false,
            joined: ms,
            pacer: Pacer::new(t0 + Duration::from_millis(ms)),
            queue: VecDeque::new(),
            backlog: 0,
            head_due: None,
            seq: 0,
            down: vec![(0, 1_000_000_000)],
            delay,
            loss: 0.0,
            bucket: 0.0,
            relay: VecDeque::new(),
            flying: VecDeque::new(),
            page: Vec::new(),
            focus: Focus::new(),
            wants: VecDeque::new(),
            asked: None,
            down_at: None,
            voice_count: 0,
            voice_lo: None,
            voice_heard_at: ms,
            opened: None,
            opened_at: 0,
            last_report: 0,
            report_due: false,
            back: VecDeque::new(),
            voice_late: Vec::new(),
            shown: Vec::new(),
            held_ms: 0,
            binding_ms: Vec::new(),
        }
    }

    /// A packet off the downlink at `ms` (plus any time lost on the way), landing a one-way
    /// trip later — never before one that left before it (one connection, in order).
    pub(super) fn land(&mut self, ms: u64, packet: Packet) {
        let lands = (ms + self.delay).max(self.flying.back().map_or(0, |(at, _)| *at));
        self.flying.push_back((lands, packet));
    }

    fn push_frame(&mut self, bytes: usize, frame: usize, ms: u64) -> (u64, u64, u32) {
        let cells = bytes.div_ceil(CELL);
        let first = self.seq;
        let last = first + cells as u64 - 1;
        self.seq = last + 1;
        for i in 0..cells {
            self.queue.push_back((
                Packet::Cell {
                    seq: first + i as u64,
                    last_of: last,
                    frame,
                },
                CELL,
                i == 0,
                ms,
            ));
        }
        self.backlog += cells * CELL;
        (first, last, (cells * CELL) as u32)
    }
}

pub(super) struct Mesh {
    t0: Instant,
    pub(super) ms: u64,
    pub(super) fan: Fan,
    pub(super) pairs: Vec<Pair>,
    rng: u32,
    loss_rng: u32,
    qp_rng: u32,
    // ── the sharer ──
    pub(super) content: Content,
    pub(super) on: bool,
    /// The share carries its own sound, to every full-stream viewer.
    pub(super) sound: bool,
    next_frame: u64,
    capture_next: u64,
    pad_from: u64,
    built_at: Option<u32>,
    still_frames: u32,
    pub(super) motion_qp: f64,
    voice_seq: u64,
    voice_due: u64,
    /// What a thumbnail frame costs, bytes (480 wide, every one a keyframe).
    pub(super) thumb_bytes: usize,
    /// What a forced keyframe costs, in frames' worth of the rung: about four from the
    /// software encoder, about one from a hardware one (a one-frame VBV). `KEYS=hw` for the
    /// surveys ([`keys`]).
    pub(super) key_frames: f64,
    // ── the sharer's one uplink ──
    pub(super) up: Vec<(u64, u64)>,
    bucket: f64,
    wire: VecDeque<(usize, Packet, usize)>,
    wire_bytes: usize,
    /// Share of packets lost on it (each sent again by its pair's connection a round
    /// trip later).
    pub(super) up_loss: f64,
    up_rng: u32,
    /// What crosses the uplink goes to [`Mesh::outbox`] for `room`'s downlinks, not to
    /// each pair's own: `(pair, packet, bytes, how much later it lands)`.
    pub(super) shared_down: bool,
    pub(super) outbox: Vec<(usize, Packet, usize, u64)>,
    /// When the share began (the viewers hear of it a one-way trip later).
    shared_at: u64,
    // ── what happened ──
    pub(super) frames: Vec<Frame>,
    /// Every 100 ms: `(ms, rung index, width, viewers counted, full-stream viewers)`.
    pub(super) rungs: Vec<(u64, usize, u32, usize, usize)>,
    /// Every 10 ms: the uplink's queue, ms at its rate.
    pub(super) queue_ms: Vec<(u64, u64)>,
    /// `(ms, what)`: viewers moved between layers, copies thrown away.
    pub(super) log: Vec<(u64, String)>,
    pub(super) filler: u64,
    pub(super) trace: bool,
    was_layer: Vec<Layer>,
    was_counted: Vec<bool>,
    was_starved: bool,
}

/// What a forced keyframe costs in frames' worth ([`Mesh::key_frames`]): `KEYS=hw` one (a
/// hardware encoder's one-frame VBV), otherwise the software encoder's four.
pub(super) fn keys() -> f64 {
    match std::env::var("KEYS").as_deref() {
        Ok("hw") => 1.0,
        _ => 4.0,
    }
}

impl Mesh {
    /// A call with `viewers` other members, every one watching, on an uplink of `bps`.
    pub(super) fn new(up: u64, viewers: usize, rules: Rules) -> Mesh {
        let t0 = Instant::now();
        let mut m = Mesh {
            t0,
            ms: 0,
            fan: Fan::new(rules),
            pairs: Vec::new(),
            rng: 0x2545_f491,
            loss_rng: 0x6b43_a9b5,
            qp_rng: 0x9e37_79b9,
            content: Content::Busy,
            on: false,
            sound: true,
            next_frame: 0,
            capture_next: 0,
            pad_from: 0,
            built_at: None,
            still_frames: 0,
            motion_qp: 32.0,
            voice_seq: 0,
            voice_due: 0,
            thumb_bytes: 12_000,
            key_frames: keys(),
            up: vec![(0, up)],
            bucket: 0.0,
            wire: VecDeque::new(),
            wire_bytes: 0,
            up_loss: 0.0,
            up_rng: 0x5bd1_e995,
            shared_down: false,
            outbox: Vec::new(),
            shared_at: 0,
            frames: Vec::new(),
            rungs: Vec::new(),
            queue_ms: Vec::new(),
            log: Vec::new(),
            filler: 0,
            trace: std::env::var("MESH_TRACE").is_ok(),
            was_layer: Vec::new(),
            was_counted: Vec::new(),
            was_starved: false,
        };
        for _ in 0..viewers {
            m.add_pair();
        }
        m
    }

    /// A new member's pair; each a little further away than the last, as members are.
    fn add_pair(&mut self) -> usize {
        let i = self.pairs.len();
        let delay = 15 + 7 * i as u64 % 40;
        self.pairs
            .push(Pair::new(i as u32, self.ms, self.t0, delay));
        self.was_layer.push(Layer::Full);
        self.was_counted.push(false);
        i
    }

    pub(super) fn now(&self) -> Instant {
        self.t0 + Duration::from_millis(self.ms)
    }

    /// Another random stream for the encoder's frame sizes and the downlinks' losses.
    pub(super) fn reseed(&mut self, seed: u32) {
        self.rng = seed;
        self.loss_rng = seed.rotate_left(7) ^ 0x6b43_a9b5;
    }

    fn rand(state: &mut u32) -> f64 {
        *state ^= *state << 13;
        *state ^= *state >> 17;
        *state ^= *state << 5;
        *state as f64 / u32::MAX as f64
    }

    fn at<T: Copy>(schedule: &[(u64, T)], ms: u64) -> T {
        schedule
            .iter()
            .rev()
            .find(|(from, _)| *from <= ms)
            .map(|(_, v)| *v)
            .expect("schedule starts at 0")
    }

    fn open_path(&self, i: usize) -> Path {
        let mut path = Path::new();
        path.peer_reports(Some(Duration::from_millis(2 * self.pairs[i].delay)));
        path.track(SCREEN, true, self.now());
        path
    }

    /// The share begins: every member is a viewer of it.
    pub(super) fn share(&mut self) {
        self.on = true;
        self.next_frame = self.ms;
        self.pad_from = self.ms;
        self.shared_at = self.ms;
        let now = self.now();
        let viewers = (0..self.pairs.len())
            .filter(|i| self.pairs[*i].down_at.is_none() && !self.pairs[*i].gone)
            .map(|i| (i as u32, self.open_path(i), self.opening_want(i)))
            .collect();
        self.fan.open(viewers, now);
    }

    /// What the sharer has heard a viewer ask for when its leg (re)starts: the full stream
    /// in the first model; with a page schedule, its last `want` — or, before any, the
    /// thumbnail, as the engine starts a viewer that has said nothing.
    fn opening_want(&self, i: usize) -> Layer {
        let pair = &self.pairs[i];
        if pair.page.is_empty() {
            Layer::Full
        } else {
            pair.asked.unwrap_or(Layer::Thumb)
        }
    }

    /// A member joins the call, and watches.
    pub(super) fn join(&mut self, tune: impl FnOnce(&mut Pair)) -> usize {
        let i = self.add_pair();
        tune(&mut self.pairs[i]);
        if self.on {
            let path = self.open_path(i);
            let now = self.now();
            let wanted = self.opening_want(i);
            self.fan.join(i as u32, path, wanted, now);
        }
        self.log.push((self.ms, format!("{i} joins")));
        i
    }

    /// A member leaves the call.
    pub(super) fn leave(&mut self, i: usize) {
        let pair = &mut self.pairs[i];
        pair.gone = true;
        pair.queue.clear();
        pair.backlog = 0;
        self.fan.forget(i as u32);
        self.log.push((self.ms, format!("{i} leaves")));
    }

    /// A viewer's leg drops: nothing crosses it until [`Mesh::rejoin`]; the sharer's Fan is
    /// told the leg ended.
    pub(super) fn drop_leg(&mut self, i: usize) {
        let now = self.now();
        let pair = &mut self.pairs[i];
        pair.down_at = Some(self.ms);
        pair.queue.clear();
        pair.backlog = 0;
        pair.head_due = None;
        pair.relay.clear();
        pair.flying.clear();
        pair.back.clear();
        pair.wants.clear();
        self.fan.leave(i as u32, now);
        self.log.push((self.ms, format!("{i} drops")));
    }

    /// Its leg is back — a new one, through a downlink `tune` may change (a new network):
    /// new `Path`, new sequences, and the viewer says its `want` again.
    pub(super) fn rejoin(&mut self, i: usize, tune: impl FnOnce(&mut Pair)) {
        let (now, ms) = (self.now(), self.ms);
        let pair = &mut self.pairs[i];
        tune(pair);
        pair.down_at = None;
        pair.pacer = Pacer::new(now);
        pair.seq = 0;
        pair.bucket = 0.0;
        pair.opened = None;
        pair.voice_count = 0;
        pair.voice_lo = None;
        pair.voice_heard_at = ms;
        pair.last_report = ms;
        pair.joined = ms;
        pair.focus.restarted();
        if self.on {
            let path = self.open_path(i);
            let wanted = self.opening_want(i);
            self.fan.join(i as u32, path, wanted, now);
        }
        self.log.push((ms, format!("{i} rejoins")));
    }

    /// The viewers' side of `want`: each pair with a page polls its own `Focus` as the
    /// engine would (every 10 ms) once it has heard of the share, and what it sends
    /// reaches the sharer's Fan a one-way trip later.
    fn wants(&mut self, now: Instant) {
        for i in 0..self.pairs.len() {
            let pair = &mut self.pairs[i];
            if pair.page.is_empty() || pair.gone || pair.down_at.is_some() {
                continue;
            }
            if self.on && self.ms >= self.shared_at.max(pair.joined) + pair.delay {
                let page = Self::at(&pair.page, self.ms);
                if let Some(layer) = pair.focus.poll(page, now) {
                    pair.wants.push_back((self.ms + pair.delay, layer));
                }
            }
            while pair.wants.front().is_some_and(|(at, _)| *at <= self.ms) {
                let (_, layer) = pair.wants.pop_front().expect("checked");
                pair.asked = Some(layer);
                self.fan.want(pair.id, layer, now);
                self.log.push((self.ms, format!("{i} wants {layer:?}")));
            }
        }
    }

    pub(super) fn run(&mut self, until_ms: u64) {
        while self.ms < until_ms {
            self.step();
        }
    }

    fn step(&mut self) {
        self.step_out();
        if !self.shared_down {
            for i in 0..self.pairs.len() {
                self.downlink(i);
            }
        }
        self.step_in();
    }

    /// The sharer's side of a millisecond: what it sends, through its uplink.
    pub(super) fn step_out(&mut self) {
        let now = self.now();
        self.sender(now);
        self.uplink();
    }

    /// The far ends' side of it, once the downlinks have run: what they read and report,
    /// and the reports that reach the sharer. Then the clock.
    pub(super) fn step_in(&mut self) {
        let now = self.now();
        for i in 0..self.pairs.len() {
            self.far_end(i);
        }
        for i in 0..self.pairs.len() {
            let pair = &mut self.pairs[i];
            if pair.gone {
                continue;
            }
            while pair.back.front().is_some_and(|(at, _)| *at <= self.ms) {
                let (_, report) = pair.back.pop_front().expect("checked");
                if let Some(path) = self.fan.path_mut(pair.id) {
                    path.report(&report, now);
                }
            }
            if self.fan.viewer(pair.id).is_some_and(|v| v.path.holding()) {
                pair.held_ms += 1;
            }
        }
        self.record();
        self.ms += 1;
    }

    /// The sharer's loop: the voice cadence, the share's sound, the capture, the encode
    /// pump and a pacer per pair.
    fn sender(&mut self, now: Instant) {
        // ── voice: one frame every 20 ms, a copy to every member ──
        while self.voice_due <= self.ms {
            for (i, pair) in self.pairs.iter().enumerate() {
                if !pair.gone && pair.down_at.is_none() {
                    let voice = Packet::Voice {
                        seq: self.voice_seq,
                        sent: self.ms,
                    };
                    self.wire.push_back((i, voice, VOICE_BYTES));
                    self.wire_bytes += VOICE_BYTES;
                }
            }
            self.voice_seq += 1;
            self.voice_due += 20;
        }
        // ── the share's sound, to each full-stream viewer that has not given it up ──
        if self.sound && self.on && self.ms.is_multiple_of(20) {
            for i in 0..self.pairs.len() {
                if !self.pairs[i].gone
                    && self.pairs[i].down_at.is_none()
                    && self.fan.sound(i as u32)
                {
                    self.wire.push_back((i, Packet::Sound, VOICE_BYTES));
                    self.wire_bytes += VOICE_BYTES;
                }
            }
        }
        // ── the capture, at the rate it is asked for ──
        if self.on && self.ms >= self.capture_next {
            self.fan.fresh(now);
            self.capture_next = self.ms + (1000.0 / self.fan.cadence()) as u64;
        }
        // ── the encode pump ──
        if self.on && self.ms.is_multiple_of(10) {
            self.wants(now);
            let backlogs: Vec<usize> = self.pairs.iter().map(|p| p.backlog).collect();
            self.fan.tick(|id| backlogs[id as usize], |_| 0.0, now);
            if self.ms >= self.next_frame {
                if self.fan.may_encode(|id| backlogs[id as usize], now) {
                    self.encode(now);
                    self.next_frame = self.ms + (1000.0 / self.fan.rung().fps) as u64;
                }
                self.pad_from = self.ms;
            }
            self.thumbs(now);
        }
        // ── a pacer per pair ──
        for i in 0..self.pairs.len() {
            self.pace(i, now);
        }
    }

    fn encode(&mut self, now: Instant) {
        let forced = self.fan.take_key(now);
        let rung = self.fan.rung();
        let width = self.fan.width();
        let rebuilt = self.built_at != Some(width);
        let per_frame = rung.bitrate as f64 / rung.fps as f64 / 8.0;
        let moving = match self.content {
            Content::Busy => true,
            Content::Still => false,
            Content::Bursts => self.ms % 6_000 < 3_000,
        };
        let key = rebuilt || forced;
        let bytes = if rebuilt {
            self.built_at = Some(width);
            (46_000.0 * (width.max(640) as f64 / 960.0).powf(1.6)) as usize
        } else if key {
            (per_frame * self.key_frames) as usize
        } else if moving {
            (per_frame * (0.7 + 0.6 * Self::rand(&mut self.rng))) as usize
        } else {
            300
        }
        .max(200);
        let frame = self.frames.len();
        self.frames.push(Frame {
            captured: self.ms,
            key,
            thumb: false,
        });
        let interval = (1000.0 / rung.fps) as u64;
        let stands_for = (self.ms - self.pad_from).clamp(interval, interval * 4);
        let mut sent_to = Vec::new();
        for i in 0..self.pairs.len() {
            let id = i as u32;
            if self.pairs[i].gone || !self.fan.route(id, key) {
                continue;
            }
            let padded = (self.fan.padding(id) as f64 / 8.0 * stands_for as f64 / 1000.0) as usize;
            self.filler += padded.saturating_sub(bytes) as u64;
            let (first, last, sealed) = self.pairs[i].push_frame(bytes.max(padded), frame, self.ms);
            if let Some(path) = self.fan.path_mut(id) {
                path.queued(SCREEN, (first, last), sealed, rebuilt.then_some(width), now);
            }
            sent_to.push(id);
        }
        let qp = self.quantiser(rung, width, moving, rebuilt);
        self.fan.coded(
            Coded {
                width,
                qp: Some(qp),
                key,
                opening: rebuilt,
                refine: false,
            },
            &sent_to,
            now,
        );
    }

    /// `world`'s quantiser: six more per halving of a frame's bits, five per doubling of
    /// its pixels; a still picture refined to the floor.
    fn quantiser(&mut self, rung: Rung, width: u32, moving: bool, rebuilt: bool) -> u8 {
        if rebuilt || moving {
            self.still_frames = 0;
        }
        let qp = if moving {
            let bits = rung.bitrate as f64 / rung.fps as f64;
            self.motion_qp - 6.0 * (bits / 150_000.0).log2()
                + 10.0 * (width.max(320) as f64 / 1920.0).log2()
        } else {
            self.still_frames += 1;
            34.0 - 4.0 * self.still_frames as f64
        };
        let noise = Self::rand(&mut self.qp_rng) * 2.0 - 1.0;
        (qp + noise).round().clamp(18.0, 48.0) as u8
    }

    /// Thumbnails, to each viewer on that layer, through its own gate.
    fn thumbs(&mut self, now: Instant) {
        for i in 0..self.pairs.len() {
            let id = i as u32;
            if self.pairs[i].gone || !self.fan.thumb_due(id, self.pairs[i].backlog, now) {
                continue;
            }
            let bytes =
                (self.thumb_bytes as f64 * (0.8 + 0.4 * Self::rand(&mut self.rng))) as usize;
            let frame = self.frames.len();
            self.frames.push(Frame {
                captured: self.ms,
                key: true,
                thumb: true,
            });
            let (first, last, sealed) = self.pairs[i].push_frame(bytes, frame, self.ms);
            if let Some(path) = self.fan.path_mut(id) {
                path.queued(SCREEN, (first, last), sealed, None, now);
            }
            self.fan.thumb_sent(id, now);
        }
    }

    /// One pair's pacer: `world`'s, onto the shared uplink.
    fn pace(&mut self, i: usize, now: Instant) {
        let id = i as u32;
        if self.pairs[i].gone {
            return;
        }
        let oldest = self.pairs[i]
            .queue
            .front()
            .map(|(.., at)| self.t0 + Duration::from_millis(*at));
        if self
            .fan
            .should_abandon(id, self.pairs[i].backlog, oldest, now)
        {
            let pair = &mut self.pairs[i];
            pair.queue.clear();
            pair.backlog = 0;
            pair.head_due = None;
            self.fan.abandoned(id, now);
            self.log.push((self.ms, format!("{i} abandons")));
        }
        let Some(viewer) = self.fan.viewer(id) else {
            return;
        };
        let (holding, pace) = (viewer.path.holding(), viewer.path.pace(now));
        let pair = &mut self.pairs[i];
        while let Some((packet, bytes, first, _)) = pair.queue.front().copied() {
            if first && holding {
                break;
            }
            let due = *pair
                .head_due
                .get_or_insert_with(|| pair.pacer.book(bytes, pace, now));
            if due > now {
                break;
            }
            pair.head_due = None;
            pair.queue.pop_front();
            pair.backlog -= bytes;
            if let Packet::Cell { seq, .. } = packet {
                if let Some(path) = self.fan.path_mut(id) {
                    path.released(SCREEN, seq, now);
                }
            }
            self.wire.push_back((i, packet, bytes));
            self.wire_bytes += bytes;
        }
    }

    /// The sharer's uplink: one bucket, everything in the order it was handed over.
    fn uplink(&mut self) {
        let bps = Self::at(&self.up, self.ms);
        self.bucket = (self.bucket + bps as f64 / 8000.0).min(3000.0_f64.max(bps as f64 / 8000.0));
        while let Some((i, packet, bytes)) = self.wire.front().copied() {
            if self.bucket < bytes as f64 {
                break;
            }
            // Lost on the uplink: sent again by its pair's own connection a round trip
            // later — the bytes twice — and the rest of that pair's held up behind it.
            let lost = self.up_loss > 0.0 && Self::rand(&mut self.up_rng) < self.up_loss;
            self.bucket -= bytes as f64 * if lost { 2.0 } else { 1.0 };
            self.wire.pop_front();
            self.wire_bytes -= bytes;
            let pair = &mut self.pairs[i];
            let late = if lost { 2 * pair.delay + 20 } else { 0 };
            if pair.gone || pair.down_at.is_some() {
                continue;
            }
            if self.shared_down {
                self.outbox.push((i, packet, bytes, late));
            } else {
                pair.relay.push_back((packet, bytes, late));
            }
        }
    }

    /// A viewer's downlink, and the latency behind it. Latency never reorders.
    fn downlink(&mut self, i: usize) {
        let pair = &mut self.pairs[i];
        let bps = Self::at(&pair.down, self.ms);
        pair.bucket = (pair.bucket + bps as f64 / 8000.0).min(3000.0_f64.max(bps as f64 / 8000.0));
        while let Some((packet, bytes, up_late)) = pair.relay.front().copied() {
            if pair.bucket < bytes as f64 {
                break;
            }
            pair.relay.pop_front();
            let lost = pair.loss > 0.0 && Self::rand(&mut self.loss_rng) < pair.loss;
            // Lost, and sent again a round trip later: the bytes twice, and everything
            // behind it held up until it arrives.
            pair.bucket -= bytes as f64 * if lost { 2.0 } else { 1.0 };
            let extra = if lost { 2 * pair.delay + 20 } else { 0 };
            pair.land(self.ms + extra + up_late, packet);
        }
    }

    /// A viewer's far end: reads what has arrived, and reports — `world`'s.
    fn far_end(&mut self, i: usize) {
        let ms = self.ms;
        let pair = &mut self.pairs[i];
        if pair.gone || pair.down_at.is_some() {
            return;
        }
        while pair.flying.front().is_some_and(|(at, _)| *at <= ms) {
            let (_, packet) = pair.flying.pop_front().expect("checked");
            match packet {
                Packet::Sound => {}
                Packet::Voice { seq, sent } => {
                    pair.voice_late.push((ms, ms as i64 - sent as i64));
                    pair.voice_count = pair.voice_count.wrapping_add(1);
                    pair.voice_heard_at = ms;
                    let offset = (ms as i64 - seq as i64 * 20) as i32;
                    pair.voice_lo = Some(pair.voice_lo.map_or(offset, |lo| lo.min(offset)));
                }
                Packet::Cell {
                    seq,
                    last_of,
                    frame,
                } => {
                    pair.opened = Some(seq);
                    pair.opened_at = ms;
                    if seq == last_of {
                        pair.shown.push((frame, ms));
                        pair.report_due = true;
                    }
                }
            }
        }
        if ms - pair.voice_heard_at >= 60 && ms > pair.joined + 2_000 {
            pair.report_due = true;
        }
        let since = ms - pair.last_report;
        let watching = self.on && self.fan.viewer(pair.id).is_some();
        if watching && (since >= 100 || (pair.report_due && since >= 40)) {
            pair.last_report = ms;
            pair.report_due = false;
            let held = match pair.opened {
                Some(_) => (ms - pair.opened_at).min(60_000),
                None => 0,
            };
            let report = Report {
                slot: SCREEN,
                seq: pair.opened,
                held_ms: held as u32,
                voice: pair.voice_count,
                lo: pair.voice_lo,
                gap_ms: (ms - pair.voice_heard_at) as u32,
                decode_queue: 0,
            };
            pair.back.push_back((ms + pair.delay, report));
            pair.voice_lo = None;
        }
    }
}

mod measure;
pub(super) use measure::settled_changes;
