//! [`Path`] against a model of everything around it: the 10 ms encode pump, the pacer, a
//! bottleneck the voice shares, the far end measuring and reporting, and the way back.
//!
//! The voice is in the model on purpose. It is the probe the controller steers by and
//! the thing it exists to protect, and a link model without it would be a model of a
//! link nobody makes calls on: 112 kbit/s of the capacity is spoken for before the
//! first frame of video, and every video byte that queues, queues in front of speech.

use super::super::*;

pub(super) const VOICE_BYTES: usize = 280; // 112 kbit/s at 50 frames a second
pub(super) const CELL: usize = 1100;
/// The random streams every sweep is run on.
pub(super) const SEEDS: [u32; 3] = [0x2545_f491, 0x9e37_79b9, 0x1234_5678];

#[derive(Clone, Copy)]
pub(super) enum Packet {
    /// The share's own sound: as much again as the voice, while it is not shed.
    Sound,
    /// Reports on the far end's own share, and acknowledgements of it (see `wayback`).
    Back,
    Voice {
        seq: u64,
        /// When it left the sender, ms: what it is *really* late against. The far end
        /// has only `seq` to go by, which is the same thing until the sender's cadence
        /// restarts.
        sent: u64,
    },
    Cell {
        slot: usize,
        seq: u64,
        last_of: u64,
        frame: usize,
    },
}

/// What is on the screen: how much of a rung's bitrate the content asks for.
#[derive(Clone, Copy)]
pub(super) enum Content {
    /// Constant motion: every frame is the rung's full allowance, give or take. (How
    /// hard that motion is to code — what quantiser it needs — is [`World::motion_qp`].)
    Busy,
    /// Nothing moving: frames of a few hundred bytes.
    Still,
    /// [`World::burst_ms`] of motion, then [`World::still_ms`] (as long, unless set) of
    /// nothing; three seconds each unless set.
    Bursts,
}

pub(super) struct Frame {
    pub(super) bytes: usize,
    pub(super) captured: u64,
    pub(super) shown: Option<u64>,
    pub(super) key: bool,
}

pub(super) struct World {
    t0: Instant,
    pub(super) ms: u64,
    pub(super) path: Path,
    pub(super) pacer: Pacer,
    pub(super) rng: u32,
    // ── the sender ──
    pub(super) content: Content,
    pub(super) on: [bool; 2],
    pub(super) seq: [u64; 2],
    pub(super) next_frame: [u64; 2],
    /// Width the screen encoder was last built at; a change is a full-size keyframe.
    pub(super) built_at: Option<u32>,
    pub(super) force_key: [bool; 2],
    /// The voice cadence, as `call::VoicePacer` keeps it: the next frame's number and
    /// when it is due.
    pub(super) voice_seq: u64,
    pub(super) voice_due: u64,
    /// The sender's loop does not run between these times (a suspended laptop, a
    /// process starved of its core): no voice, no video, no reports read.
    pub(super) tx_stalls: Vec<(u64, u64)>,
    pub(super) queue: VecDeque<(Packet, usize, bool, bool)>, // packet, bytes, first of frame, last of frame
    pub(super) backlog: usize,
    pub(super) head_due: Option<Instant>,
    pub(super) frames: Vec<Frame>,
    // ── the link: sender → far end ──
    /// `(from ms, bits per second)`; 0 is an outage.
    pub(super) capacity: Vec<(u64, u64)>,
    /// One-way latency by time, `(from ms, ms)`.
    pub(super) delay: Vec<(u64, u64)>,
    /// Extra latency that wanders between 0 and this, ms.
    pub(super) jitter: u64,
    pub(super) wander: u64,
    pub(super) bucket: f64,
    pub(super) wire: VecDeque<(Packet, usize)>,
    pub(super) flying: VecDeque<(u64, Packet)>,
    /// The far end sees a frame only once all of it has arrived (QUIC through a relay
    /// that forwards whole groups).
    pub(super) whole_frames: bool,
    // ── the far end ──
    pub(super) reports: bool,
    pub(super) voice_count: u32,
    pub(super) voice_lo: Option<i32>,
    pub(super) voice_best: Option<i64>,
    pub(super) voice_heard_at: u64,
    pub(super) opened: [Option<u64>; 2],
    pub(super) opened_at: [u64; 2],
    pub(super) held: Vec<(usize, u64, u64)>, // slot, seq, last_of — cells waiting for their frame
    pub(super) completed_at: Option<u64>,
    pub(super) last_report: u64,
    pub(super) report_due: bool,
    /// Reports stop being sent between these times (the way back is down).
    pub(super) report_gap: Option<(u64, u64)>,
    /// The far end's loop does not run between these times: what arrives waits to be
    /// read, and nothing is reported. On waking it reports *before* it reads, as the
    /// real one does.
    pub(super) rx_stalls: Vec<(u64, u64)>,
    pub(super) rx_asleep: bool,
    /// An outage of the link is an outage of the way back too (a radio that is off
    /// the channel is off it in both directions): reports wait it out.
    pub(super) both_ways: bool,
    /// The path's latency wanders only between these times (all the time, if `None`).
    pub(super) jitter_span: Option<(u64, u64)>,
    /// The encoder cannot follow every rung: it runs at [`Path::band`], as the
    /// hardware ones do.
    pub(super) coarse: bool,
    /// The share carries its own sound as well ("stream system audio").
    pub(super) sound: bool,
    /// Milliseconds that sound was given up for, in all.
    pub(super) sound_shed_ms: u64,
    pub(super) back: VecDeque<(u64, Report)>,
    // ── what happened ──
    pub(super) voice_late: Vec<(u64, i64)>,
    /// Milliseconds spent holding, in all.
    pub(super) held_ms: u64,
    pub(super) trace: bool,
    pub(super) seen: (u32, usize),
    /// `UPLINK_EVENTS`: a line whenever the controller changes its mind, and no others.
    pub(super) events: bool,
    pub(super) mind: (u64, bool, bool),
    pub(super) worst_since: i64,
    /// The source hands over a fresh frame at most this often, whatever the rung asks
    /// (a capture capped under the ladder's frame rates, as Android's is) — and, of a
    /// screen that is not moving, only this often (a capture driven by damage).
    pub(super) source_fps: Option<f64>,
    pub(super) still_fps: Option<f64>,
    pub(super) source_next: [u64; 2],
    /// When each track's source next hands over a new frame, as the controller is told of
    /// it ([`Path::fresh`]): at the rate it is asked for ([`Path::cadence`]), or at
    /// [`World::source_fps`] / [`World::still_fps`] if those are less. (Only that: when a
    /// frame is *encoded* is the pump's business below, as it always was.)
    pub(super) capture_next: [u64; 2],
    was_moving: bool,
    /// Since when each track's next frame has been the source's to produce (and not
    /// the controller's to allow): what its padding is reckoned over, as the engine's.
    pub(super) pad_from: [u64; 2],
    /// Holds begun, milliseconds a trial was running for, filler bytes sent, and the
    /// times the share's sound was given up.
    pub(super) holds: u32,
    pub(super) trial_ms: u64,
    pub(super) filler: u64,
    pub(super) sheds: u32,
    was: (bool, bool),
    // ── the screen encoder's quantiser (see `quant`) ──
    /// The bitstream can be read: each screen frame's quantiser is reported. Off, it is
    /// reported as unreadable, the way a backend the reader does not follow would be.
    pub(super) qp: bool,
    /// The quantiser moving content needs at 3 Mb/s, 20 frames a second, 1920 wide: how
    /// busy the motion is. 32 is a scrolling page or a window being dragged about; 42 is
    /// fast full-screen motion, a game (measured: 41.9).
    pub(super) motion_qp: f64,
    /// A keyframe's size against a page of text (1.0). A game's menu is about a sixth of
    /// that (measured: 23 kB at 1920 wide against 139).
    pub(super) key_scale: f64,
    /// How long each half of [`Content::Bursts`] lasts, ms: the moving one, and the
    /// still one if it is not as long.
    pub(super) burst_ms: u64,
    pub(super) still_ms: Option<u64>,
    /// Frames of a still picture since its encoder started, which is what refines it.
    still_frames: u32,
    qp_rng: u32,
    /// Every change of the screen's width while it is shared: `(ms, width)`.
    pub(super) widths: Vec<(u64, u32)>,
    /// The far end shares too, and the reports come back behind its share (`wayback`).
    pub(super) way_back: Option<super::wayback::WayBack>,
    /// Video waits in front of the link between these times; the voice passes (`unseen`).
    pub(super) video_stall: Option<(u64, u64)>,
}

impl World {
    pub(super) fn new(bps: u64) -> World {
        let t0 = Instant::now();
        World {
            t0,
            ms: 0,
            path: Path::new(),
            pacer: Pacer::new(t0),
            rng: 0x2545_f491,
            content: Content::Busy,
            on: [false, false],
            seq: [0, 0],
            next_frame: [0, 0],
            built_at: None,
            force_key: [true, true],
            voice_seq: 0,
            voice_due: 0,
            tx_stalls: Vec::new(),
            queue: VecDeque::new(),
            backlog: 0,
            head_due: None,
            frames: Vec::new(),
            capacity: vec![(0, bps)],
            delay: vec![(0, 20)],
            jitter: 0,
            wander: 0,
            bucket: 0.0,
            wire: VecDeque::new(),
            flying: VecDeque::new(),
            whole_frames: false,
            reports: true,
            voice_count: 0,
            voice_lo: None,
            voice_best: None,
            voice_heard_at: 0,
            opened: [None, None],
            opened_at: [0, 0],
            held: Vec::new(),
            completed_at: None,
            last_report: 0,
            report_due: false,
            report_gap: None,
            rx_stalls: Vec::new(),
            rx_asleep: false,
            both_ways: false,
            jitter_span: None,
            coarse: false,
            sound: false,
            sound_shed_ms: 0,
            back: VecDeque::new(),
            voice_late: Vec::new(),
            held_ms: 0,
            trace: std::env::var("UPLINK_TRACE").is_ok(),
            seen: (0, 0),
            events: std::env::var("UPLINK_EVENTS").is_ok(),
            mind: (0, false, false),
            worst_since: 0,
            source_fps: None,
            still_fps: None,
            source_next: [0, 0],
            capture_next: [0, 0],
            was_moving: false,
            pad_from: [0, 0],
            holds: 0,
            trial_ms: 0,
            filler: 0,
            sheds: 0,
            was: (false, false),
            qp: true,
            motion_qp: 32.0,
            key_scale: 1.0,
            burst_ms: 3_000,
            still_ms: None,
            still_frames: 0,
            qp_rng: 0x9e37_79b9,
            widths: Vec::new(),
            way_back: None,
            video_stall: None,
        }
    }

    pub(super) fn now(&self) -> Instant {
        self.t0 + Duration::from_millis(self.ms)
    }

    pub(super) fn rand(&mut self) -> f64 {
        self.rng ^= self.rng << 13;
        self.rng ^= self.rng >> 17;
        self.rng ^= self.rng << 5;
        self.rng as f64 / u32::MAX as f64
    }

    pub(super) fn at<T: Copy>(schedule: &[(u64, T)], ms: u64) -> T {
        schedule
            .iter()
            .rev()
            .find(|(from, _)| *from <= ms)
            .map(|(_, v)| *v)
            .expect("schedule starts at 0")
    }

    /// The far end answers the probe and a track goes on.
    pub(super) fn share(&mut self, slot: usize) {
        if self.reports {
            self.path.peer_reports(Some(Duration::from_millis(
                2 * Self::at(&self.delay, self.ms),
            )));
        }
        self.on[slot] = true;
        self.force_key[slot] = true;
        self.next_frame[slot] = self.ms;
        let now = self.now();
        self.path.track(slot, true, now);
    }

    pub(super) fn encode(&mut self, slot: usize) {
        // What the encoder is run at — and what a rung on trial is padded up to, which
        // is the rung itself whatever the encoder makes of it.
        let asked = self.path.rung(slot);
        let rung = if self.coarse {
            self.path.band(slot)
        } else {
            asked
        };
        let width = if slot == SCREEN { self.path.width() } else { 0 };
        let rebuilt = slot == SCREEN && self.built_at != Some(width);
        let per_frame = rung.bitrate as f64 / rung.fps as f64 / 8.0;
        let moving = self.moving();
        let key = rebuilt | std::mem::take(&mut self.force_key[slot]) | self.path.take_resync(slot);
        let bytes = if rebuilt {
            // A freshly built encoder opens at a fixed quantiser: the size of the
            // picture decides, not the bitrate. A page of text, measured.
            self.built_at = Some(width);
            (46_000.0 * self.key_scale * (width.max(640) as f64 / 960.0).powf(1.6)) as usize
        } else if key {
            // A keyframe asked of a running encoder is rate-controlled.
            (per_frame * 4.0) as usize
        } else if moving {
            (per_frame * (0.7 + 0.6 * self.rand())) as usize
        } else {
            300
        }
        .max(200);
        // A rung on trial is padded up to what it would send, as the engine does: over
        // the rung's own interval, or as long as the source took over this frame if
        // that was longer (up to four of them).
        let interval = (1000.0 / asked.fps) as u64;
        let stands_for = (self.ms - self.pad_from[slot]).clamp(interval, interval * 4);
        let padded = (self.path.padding(slot) as f64 / 8.0 * stands_for as f64 / 1000.0) as usize;
        self.filler += padded.saturating_sub(bytes) as u64;
        let bytes = bytes.max(padded);
        let cells = bytes.div_ceil(CELL);
        let first = self.seq[slot];
        let last = first + cells as u64 - 1;
        self.seq[slot] = last + 1;
        let frame = self.frames.len();
        self.frames.push(Frame {
            bytes: cells * CELL,
            captured: self.ms,
            shown: None,
            key,
        });
        let now = self.now();
        self.path.queued(
            slot,
            (first, last),
            (cells * CELL) as u32,
            // Only an encoder's opening keyframe says what a picture this size costs.
            (rebuilt && slot == SCREEN).then_some(width),
            now,
        );
        if slot == SCREEN {
            let qp = self.quantiser(rung, width, moving, rebuilt);
            self.path.coded(
                Coded {
                    width,
                    qp: self.qp.then_some(qp),
                    key,
                    opening: rebuilt,
                    refine: false,
                },
                now,
            );
        }
        for i in 0..cells {
            self.queue.push_back((
                Packet::Cell {
                    slot,
                    seq: first + i as u64,
                    last_of: last,
                    frame,
                },
                CELL,
                i == 0,
                i + 1 == cells,
            ));
            self.backlog += CELL;
        }
    }

    /// Is anything on the screen moving, now?
    pub(super) fn moving(&self) -> bool {
        match self.content {
            Content::Busy => true,
            Content::Still => false,
            Content::Bursts => {
                self.ms % (self.burst_ms + self.still_ms.unwrap_or(self.burst_ms)) < self.burst_ms
            }
        }
    }

    /// The most frames a second the source hands over now: [`World::source_fps`], and of a
    /// picture that is not moving, [`World::still_fps`] (a capture of changes).
    fn source_cap(&self) -> Option<f64> {
        match (self.moving(), self.still_fps) {
            (false, Some(still)) => Some(self.source_fps.map_or(still, |fps| fps.min(still))),
            _ => self.source_fps,
        }
    }

    /// The screen encoder's quantiser for a frame, as measured on real footage: six more
    /// per halving of the bits a frame is given, five more per doubling of its pixels,
    /// from [`World::motion_qp`] at 3 Mb/s, 20 fps, 1920 wide — and a picture that is not
    /// moving refined down to the floor within a few frames, whatever its size. Within
    /// the encoder's range, 18 to 48, give or take one from frame to frame.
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
        // A stream of its own, so that the link's random draws are the same as they were
        // before the model had a quantiser.
        self.qp_rng ^= self.qp_rng << 13;
        self.qp_rng ^= self.qp_rng >> 17;
        self.qp_rng ^= self.qp_rng << 5;
        let noise = self.qp_rng as f64 / u32::MAX as f64 * 2.0 - 1.0;
        (qp + noise).round().clamp(18.0, 48.0) as u8
    }

    fn within(windows: &[(u64, u64)], ms: u64) -> bool {
        windows.iter().any(|(from, to)| (*from..*to).contains(&ms))
    }

    pub(super) fn step(&mut self) {
        let now = self.now();
        if !Self::within(&self.tx_stalls, self.ms) {
            self.sender(now);
        }
        self.link();
        self.far_end();
        if let Some(way) = self.way_back.as_mut() {
            let delay = Self::at(&self.delay, self.ms);
            for bytes in way.step(self.ms, delay, &mut self.back) {
                self.wire.push_back((Packet::Back, bytes));
            }
        }
        let cut_off = self.both_ways && Self::at(&self.capacity, self.ms) == 0;
        while !cut_off
            && !Self::within(&self.tx_stalls, self.ms)
            && self.back.front().is_some_and(|(at, _)| *at <= self.ms)
        {
            let (_, report) = self.back.pop_front().expect("checked");
            self.path.report(&report, now);
        }
        let (holding, shed) = (
            self.path.holding(),
            self.sound && self.on[SCREEN] && self.path.shed_audio(),
        );
        if holding {
            self.held_ms += 1;
        }
        self.holds += u32::from(holding && !self.was.0);
        self.sheds += u32::from(shed && !self.was.1);
        self.was = (holding, shed);
        self.trial_ms += u64::from(self.path.offer.is_some());
        // (While a share is on: before, nobody is steering it, and the width is moot.)
        let width = self.path.width();
        if self.on[SCREEN] && self.widths.last().is_none_or(|(_, w)| *w != width) {
            self.widths.push((self.ms, width));
        }
        self.narrate(now);
        self.ms += 1;
    }

    /// The sender's loop: the voice cadence, the encode pump and the pacer.
    fn sender(&mut self, now: Instant) {
        // ── voice: a 20 ms cadence kept the way `call::VoicePacer` keeps it — a frame
        // for every slot that has come due, unless the loop was away for so long that
        // the schedule is given up and started again from now.
        while self.voice_due <= self.ms {
            self.wire.push_back((
                Packet::Voice {
                    seq: self.voice_seq,
                    sent: self.ms,
                },
                VOICE_BYTES,
            ));
            self.voice_seq += 1;
            self.voice_due += 20;
            if self.voice_due + 160 < self.ms {
                self.voice_due = self.ms + 20;
                self.path.voice_restarted(now);
            }
        }
        // ── the share's own sound, beside the voice, unless it has been given up ──
        if self.sound && self.on[SCREEN] {
            if self.path.shed_audio() {
                self.sound_shed_ms += 1;
            } else if self.ms.is_multiple_of(20) {
                self.wire.push_back((Packet::Sound, VOICE_BYTES));
            }
        }
        // ── the capture, handing over new frames at the rate it is asked for ──
        for slot in [CAMERA, SCREEN] {
            if !self.on[slot] || self.ms < self.capture_next[slot] {
                continue;
            }
            let fps = (self.path.cadence(slot) as f64).min(self.source_cap().unwrap_or(f64::MAX));
            self.path.fresh(slot, now);
            self.capture_next[slot] = self.ms + (1000.0 / fps) as u64;
        }
        // A capture of changes hands over the first change at once, however long the
        // picture had been still.
        let moving = self.moving();
        if self.still_fps.is_some() && moving && !self.was_moving {
            self.capture_next = [self.ms; 2];
            self.source_next = [self.ms; 2];
        }
        self.was_moving = moving;
        // ── the encode pump ──
        if self.ms.is_multiple_of(10) {
            self.path.tick(self.backlog, 0.0, now);
            for slot in [CAMERA, SCREEN] {
                if !self.on[slot] || self.ms < self.next_frame[slot] {
                    continue;
                }
                // Has the source a fresh frame at all?
                let cap = self.source_cap();
                if cap.is_some() && self.ms < self.source_next[slot] {
                    continue;
                }
                if self.path.may_send(slot, self.backlog, now) {
                    self.encode(slot);
                    let fps = if self.coarse {
                        self.path.band(slot).fps
                    } else {
                        self.path.rung(slot).fps
                    };
                    self.next_frame[slot] = self.ms + (1000.0 / fps) as u64;
                    if let Some(fps) = cap {
                        self.source_next[slot] = self.ms + (1000.0 / fps) as u64;
                    }
                }
                // (Sent, or not allowed to be: either way what comes next is not a
                // frame the source has been keeping anyone waiting for.)
                self.pad_from[slot] = self.ms;
            }
        }
        // ── the pacer ──
        // The link collapsed under what is waiting: throw it away and start again.
        if self.path.should_abandon(self.backlog, now) {
            self.queue.clear();
            self.backlog = 0;
            self.head_due = None;
            self.path.abandoned();
            self.force_key = [true, true];
        }
        // A hold applies between frames, never inside one: a frame that has begun is
        // finished (or abandoned), or what did leave could never be acknowledged whole.
        while let Some((packet, bytes, first, last)) = self.queue.front().copied() {
            if first && self.path.holding() {
                break;
            }
            let pace = self.path.pace(now);
            let due = *self
                .head_due
                .get_or_insert_with(|| self.pacer.book(bytes, pace, now));
            if due > now {
                break;
            }
            self.head_due = None;
            self.queue.pop_front();
            self.backlog -= bytes;
            let _ = (first, last);
            if let Packet::Cell { slot, seq, .. } = packet {
                self.path.released(slot, seq, now);
            }
            self.wire.push_back((packet, bytes));
        }
    }

    /// The bottleneck, and the latency behind it.
    fn link(&mut self) {
        let bps = Self::at(&self.capacity, self.ms);
        self.bucket = (self.bucket + bps as f64 / 8000.0).min(3000.0_f64.max(bps as f64 / 8000.0));
        if bps == 0 {
            self.bucket = 0.0;
        }
        let stalled = self
            .video_stall
            .is_some_and(|(a, b)| (a..b).contains(&self.ms));
        let next = |p: &(Packet, usize)| !stalled || !matches!(p.0, Packet::Cell { .. });
        while let Some(i) = self.wire.iter().position(next) {
            let (packet, bytes) = self.wire[i];
            if self.bucket < bytes as f64 {
                break;
            }
            self.bucket -= bytes as f64;
            self.wire.remove(i);
            let wandering = self
                .jitter_span
                .is_none_or(|(from, to)| (from..to).contains(&self.ms));
            if self.jitter > 0 && wandering && self.ms.is_multiple_of(100) {
                self.wander = (self.rand() * self.jitter as f64) as u64;
            } else if !wandering {
                self.wander = 0;
            }
            let lands = self.ms + Self::at(&self.delay, self.ms) + self.wander;
            // Latency never reorders.
            let lands = lands.max(self.flying.back().map_or(0, |(at, _)| *at));
            self.flying.push_back((lands, packet));
        }
    }

    /// The far end: reads what has arrived, and reports.
    fn far_end(&mut self) {
        let asleep = Self::within(&self.rx_stalls, self.ms);
        let woke = std::mem::replace(&mut self.rx_asleep, asleep) && !asleep;
        if asleep {
            return;
        }
        if woke {
            // Its tick runs before anything that queued up is read: one report that
            // says the voice has been missing for as long as it was away.
            self.report_due = true;
            self.reports_out();
        }
        while self.flying.front().is_some_and(|(at, _)| *at <= self.ms) {
            let (_, packet) = self.flying.pop_front().expect("checked");
            match packet {
                Packet::Sound | Packet::Back => {}
                Packet::Voice { seq, sent } => {
                    let offset = self.ms as i64 - seq as i64 * 20;
                    let best = *self.voice_best.get_or_insert(offset);
                    self.voice_best = Some(best.min(offset));
                    self.voice_late
                        .push((self.ms, self.ms as i64 - sent as i64));
                    self.voice_count = self.voice_count.wrapping_add(1);
                    self.voice_heard_at = self.ms;
                    let offset = offset as i32;
                    self.voice_lo = Some(self.voice_lo.map_or(offset, |lo| lo.min(offset)));
                }
                Packet::Cell {
                    slot,
                    seq,
                    last_of,
                    frame,
                } => {
                    if self.whole_frames && seq < last_of {
                        self.held.push((slot, seq, last_of));
                        continue;
                    }
                    self.held.retain(|(s, _, l)| !(*s == slot && *l == last_of));
                    self.opened[slot] = Some(seq);
                    self.opened_at[slot] = self.ms;
                    if seq == last_of {
                        self.frames[frame].shown = Some(self.ms);
                        self.completed_at = Some(self.ms);
                        self.report_due = true;
                    }
                }
            }
        }
        // ... and at once when the voice goes missing: silence is news.
        if self.ms - self.voice_heard_at >= 60 && self.ms > 2_000 {
            self.report_due = true;
        }
        self.reports_out();
    }

    /// A report every 100 ms, and at once when there is news (40 ms apart).
    fn reports_out(&mut self) {
        let since = self.ms - self.last_report;
        let quiet = self
            .report_gap
            .is_some_and(|(from, to)| (from..to).contains(&self.ms));
        if self.reports
            && !quiet
            && self.on.iter().any(|on| *on)
            && (since >= 100 || (self.report_due && since >= 40))
        {
            self.last_report = self.ms;
            self.report_due = false;
            for slot in [CAMERA, SCREEN] {
                if !self.on[slot] {
                    continue;
                }
                // Nothing opened yet is still a report, about the voice.
                let held = match self.opened[slot] {
                    Some(_) => (self.ms - self.opened_at[slot]).min(60_000),
                    None => 0,
                };
                self.send_report(slot, self.opened[slot], held as u32);
            }
            self.voice_lo = None;
            self.completed_at = None;
        }
    }

    fn narrate(&mut self, now: Instant) {
        if self.events {
            if let Some((_, late)) = self.voice_late.last() {
                let best = self.voice_best.unwrap_or(0);
                let _ = best;
                self.worst_since = self.worst_since.max(*late);
            }
            let inner = self.path.inner(now);
            let mind = (
                (self.path.verified() / 1000.0) as u64,
                self.path.holding(),
                inner.contains("offer Some"),
            );
            if mind != self.mind {
                self.mind = mind;
                eprintln!(
                    "{:>7} ms  verified {:>5}k rung {}/{} hold {:<5} late {:?} (voice transit up to {} ms since last) {}",
                    self.ms,
                    mind.0,
                    self.path.rung_index(SCREEN),
                    self.path.rung_index(CAMERA),
                    mind.1,
                    self.path.late(now).map(|d| d.as_millis()),
                    self.worst_since,
                    &inner[..inner.find(" clean").unwrap_or(inner.len())],
                );
                self.worst_since = 0;
            }
        }
        if self.trace && (self.path.width(), self.path.rung_index(SCREEN)) != self.seen {
            self.seen = (self.path.width(), self.path.rung_index(SCREEN));
            eprintln!(
                "  @{} ms: width {} rung {} (verified {:.0}k)",
                self.ms,
                self.seen.0,
                self.seen.1,
                self.path.verified() / 1000.0
            );
        }
        let step = std::env::var("UPLINK_TRACE")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .filter(|v| *v > 1)
            .unwrap_or(500);
        if self.trace && self.ms.is_multiple_of(step) {
            eprintln!(
                "{:>6} ms  verified {:>5.0}k pace {:>5}k limit {:?} rung {}/{} width {} late {:?} quiet {} backlog {:>6} wire {:>7} holding {} {}",
                self.ms,
                self.path.verified() / 1000.0,
                self.path.pace(now) / 1000,
                self.path.limit(now).map(|l| (l / 1000.0) as u64),
                self.path.rung_index(SCREEN),
                self.path.rung_index(CAMERA),
                self.path.width(),
                self.path.late(now).map(|d| d.as_millis()),
                self.path.quiet().as_millis(),
                self.backlog,
                self.wire.iter().map(|(_, b)| *b).sum::<usize>(),
                self.path.holding(),
                self.path.inner(now),
            );
        }
    }

    pub(super) fn send_report(&mut self, slot: usize, seq: Option<u64>, held_ms: u32) {
        let lands = self.ms + Self::at(&self.delay, self.ms);
        let report = Report {
            slot,
            seq,
            held_ms,
            voice: self.voice_count,
            lo: self.voice_lo,
            gap_ms: (self.ms - self.voice_heard_at) as u32,
            decode_queue: 0,
        };
        match self.way_back.as_mut() {
            Some(way) => way.report(report),
            None => self.back.push_back((lands, report)),
        }
    }

    pub(super) fn run(&mut self, until_ms: u64) {
        while self.ms < until_ms {
            self.step();
        }
    }

    // ── measurements ──

    /// How late voice frames landing in `[from, to)` were, against the best the path
    /// ever did, ms: `(median, 95th percentile, worst)`.
    pub(super) fn voice(&self, from: u64, to: u64) -> (i64, i64, i64) {
        let best = self.voice_late.iter().map(|(_, o)| *o).min().unwrap_or(0);
        let mut late: Vec<i64> = self
            .voice_late
            .iter()
            .filter(|(at, _)| (from..to).contains(at))
            .map(|(_, o)| o - best)
            .collect();
        late.sort_unstable();
        if late.is_empty() {
            return (i64::MAX, i64::MAX, i64::MAX);
        }
        (
            late[late.len() / 2],
            late[late.len() * 95 / 100],
            *late.last().expect("non-empty"),
        )
    }

    /// Frames shown in `[from, to)`: how many a second, and how old the 90th percentile
    /// was when it appeared, ms.
    pub(super) fn video(&self, from: u64, to: u64) -> (f64, u64) {
        let mut ages: Vec<u64> = self
            .frames
            .iter()
            .filter_map(|f| {
                f.shown
                    .filter(|at| (from..to).contains(at))
                    .map(|at| at - f.captured)
            })
            .collect();
        ages.sort_unstable();
        let fps = ages.len() as f64 * 1000.0 / (to - from) as f64;
        (
            fps,
            ages.get(ages.len() * 9 / 10).copied().unwrap_or(u64::MAX),
        )
    }

    /// How late every voice frame landing in `[from, to)` was, against the best the
    /// path ever did, ms, in order.
    pub(super) fn lateness(&self, from: u64, to: u64) -> Vec<i64> {
        let best = self.voice_late.iter().map(|(_, o)| *o).min().unwrap_or(0);
        let mut late: Vec<i64> = self
            .voice_late
            .iter()
            .filter(|(at, _)| (from..to).contains(at))
            .map(|(_, o)| o - best)
            .collect();
        late.sort_unstable();
        late
    }

    /// What was sent as video between two times, bits per second.
    pub(super) fn sent(&self, from: u64, to: u64) -> f64 {
        let bytes: usize = self
            .frames
            .iter()
            .filter(|f| (from..to).contains(&f.captured))
            .map(|f| f.bytes)
            .sum();
        bytes as f64 * 8000.0 / (to - from) as f64
    }

    /// Seconds in `[from, to)` the voice spent more than `over` ms late.
    pub(super) fn seconds_late(&self, from: u64, to: u64, over: i64) -> f64 {
        self.lateness(from, to)
            .iter()
            .filter(|late| **late > over)
            .count() as f64
            * 0.02
    }

    pub(super) fn first_shown(&self) -> Option<u64> {
        self.frames.iter().filter_map(|f| f.shown).min()
    }

    pub(super) fn keyframes(&self, from: u64, to: u64) -> usize {
        self.frames
            .iter()
            .filter(|f| f.key && (from..to).contains(&f.captured))
            .count()
    }
}

/// A screen share on `bps`, for `secs`, starting two seconds into the call.
pub(super) fn shared(bps: u64, secs: u64, tune: impl FnOnce(&mut World)) -> World {
    shared_with(bps, secs, false, tune)
}

/// The same, with the camera on as well if asked.
pub(super) fn shared_with(
    bps: u64,
    secs: u64,
    camera: bool,
    tune: impl FnOnce(&mut World),
) -> World {
    let mut w = World::new(bps);
    tune(&mut w);
    w.run(2_000);
    w.share(SCREEN);
    if camera {
        w.share(CAMERA);
    }
    w.run(secs * 1000);
    w
}
