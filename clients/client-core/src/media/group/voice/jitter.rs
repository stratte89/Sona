//! One leg's jitter queue: decoded voice frames waiting for the mix (see the module docs
//! of `voice` for what it keeps and what it gives back).

use std::collections::VecDeque;

use crate::call::SAMPLES_PER_FRAME;

/// One decoded 20 ms frame.
pub(in crate::media::group) type Pcm = [i16; SAMPLES_PER_FRAME];

/// Max buffered playout frames per leg (200 ms) — `run_group_call`'s `JITTER_FRAMES`.
pub(super) const JITTER_FRAMES: usize = 10;
/// Frames a leg must hold before it is mixed, and again after it runs dry (60 ms) —
/// `run_group_call`'s `JITTER_PREFILL`. The least the queue is ever drained to.
pub(super) const JITTER_PREFILL: usize = 3;
/// How long a queue must have stood deeper than it needs before it gives a frame back
/// (see the module docs): every tick of it at least one frame over its cushion.
pub(super) const DRAIN_EVERY: u32 = 10; // ticks: 200 ms
/// How far back the link's lateness is looked at (see [`Lateness`]), seconds.
pub(super) const LATE_FOR: u64 = 15;
/// The queue runs dry this many times within [`DRY_WITHIN`] seconds: the link is stalling
/// again and again, and the queue keeps its depth (gives nothing back — `run_group_call`'s
/// queue) ...
pub(super) const DRY_OFTEN: usize = 4;
pub(super) const DRY_WITHIN: u64 = 15;
/// ... until no frame has come later than the starting cushion rides out for this long,
/// seconds (twice the gap between the stalls of a link that stalls every few seconds).
pub(super) const KEPT_UNTIL_CALM: u64 = 10;
/// Frames kept over what a stall needs (a tick's phase against the arrivals).
pub(super) const CUSHION_MARGIN: usize = 1;

/// See the module docs.
pub(in crate::media::group) struct Jitter {
    frames: VecDeque<Pcm>,
    playing: bool,
    /// The least the queue held at a tick since the window began, and the window's ticks;
    /// a frame is owed back (waiting for two frames without a transient between them).
    low: usize,
    ticks: u32,
    owed: bool,
    /// How late frames arrived lately.
    late: Lateness,
    /// When it ran dry lately (second of arrivals), and whether it keeps its depth now
    /// (see [`DRY_OFTEN`]); the knobs ([`DRY_OFTEN`], [`DRY_WITHIN`], [`KEPT_UNTIL_CALM`],
    /// [`CUSHION_MARGIN`]; the measurement's variants turn them).
    dry: VecDeque<u64>,
    keeping: bool,
    often: usize,
    within: u64,
    calm: u64,
    margin: usize,
    /// For the leg's account: frames given back, times it ran dry, times it began keeping
    /// its depth.
    pub(in crate::media::group) drained: u64,
    pub(in crate::media::group) dried: u64,
    pub(in crate::media::group) kept: u64,
}

/// How late a leg's frames arrived, per second of arrivals: the least and the most
/// `arrival − nominal send time`, ms, over the last [`LATE_FOR`]. How much later than the
/// earliest a second's latest frame came is the delay the queue must hold to ride out what
/// the link did then — a stall's backlog arrives that much later than the frames before it
/// — a difference of two times on this end's clock (the two ends' clocks never meet).
struct Lateness {
    /// `(second, least, most)`, oldest first.
    secs: VecDeque<(u64, i32, i32)>,
    /// As of the last frame: its second; the most any frame came late over the earliest,
    /// ms; the newest second one came later than the starting cushion rides out.
    now: u64,
    worst: u32,
    stalled: Option<u64>,
}

impl Lateness {
    fn note(&mut self, late_ms: i32, at_ms: u64) {
        let sec = at_ms / 1000;
        match self.secs.back_mut() {
            Some((s, lo, hi)) if *s == sec => {
                *lo = (*lo).min(late_ms);
                *hi = (*hi).max(late_ms);
            }
            _ => self.secs.push_back((sec, late_ms, late_ms)),
        }
        while self
            .secs
            .front()
            .is_some_and(|(s, ..)| sec.saturating_sub(*s) >= LATE_FOR)
        {
            self.secs.pop_front();
        }
        let lo = self
            .secs
            .iter()
            .map(|(_, lo, _)| *lo)
            .min()
            .unwrap_or(late_ms);
        let over = |hi: i32| hi.saturating_sub(lo).max(0) as u32;
        let stall = (JITTER_PREFILL * 20) as u32;
        self.now = sec;
        self.worst = 0;
        for (s, _, hi) in &self.secs {
            let late = over(*hi);
            self.worst = self.worst.max(late);
            if late >= stall {
                self.stalled = Some(self.stalled.map_or(*s, |at| at.max(*s)));
            }
        }
    }
}

impl Jitter {
    pub(super) fn new() -> Jitter {
        Jitter::tuned(DRY_OFTEN, DRY_WITHIN, KEPT_UNTIL_CALM, CUSHION_MARGIN)
    }

    /// Keeping its depth from `often` times dry within `within` seconds until `calm`
    /// seconds without a stall, `margin` frames over a stall's need (the measurement's
    /// variants; [`Jitter::new`] ships).
    pub(super) fn tuned(often: usize, within: u64, calm: u64, margin: usize) -> Jitter {
        Jitter {
            frames: VecDeque::new(),
            playing: false,
            low: usize::MAX,
            ticks: 0,
            owed: false,
            late: Lateness {
                secs: VecDeque::new(),
                now: 0,
                worst: 0,
                stalled: None,
            },
            dry: VecDeque::new(),
            keeping: false,
            often,
            within,
            calm,
            margin,
            drained: 0,
            dried: 0,
            kept: 0,
        }
    }

    /// A frame decoded: to the back (the oldest goes if the queue is full). `late_ms`: how
    /// late it arrived (`arrival − nominal send time`, any fixed origin), at `at_ms` (this
    /// end's clock).
    pub(super) fn push(&mut self, frame: Pcm, late_ms: i32, at_ms: u64) {
        self.late.note(late_ms, at_ms);
        // Calm again: nothing came later than the starting cushion rides out for a while.
        let now = self.late.now;
        if self.keeping
            && self
                .late
                .stalled
                .is_none_or(|at| now.saturating_sub(at) >= self.calm)
        {
            self.keeping = false;
            self.dry.clear();
        }
        if self.frames.len() >= JITTER_FRAMES {
            self.frames.pop_front();
        }
        self.frames.push_back(frame);
    }

    /// What the worst stall of the last [`LATE_FOR`] needs the queue to hold, frames — if
    /// the queue can hold it with a frame to spare. Stalls longer than that are not ridden
    /// out at any depth the queue has: keeping its depth for them would only add delay (the
    /// most-watched sharer's voice on WebSocket with three shares: p90 at the queue's cap,
    /// 208–226 ms against 100–124, as many dropouts).
    fn stall_need(&self) -> Option<usize> {
        let need = ((self.late.worst as usize).div_ceil(20) + self.margin).max(JITTER_PREFILL);
        (need < JITTER_FRAMES).then_some(need)
    }

    /// Keeping its depth now: the link keeps stalling (see [`DRY_OFTEN`]) and the queue can
    /// hold what its stalls need.
    fn keeps(&self) -> bool {
        self.keeping && self.stall_need().is_some()
    }

    /// The depth the queue keeps, frames: all it has while it keeps its depth; otherwise
    /// the starting cushion (the first version of this queue exactly).
    pub(super) fn cushion(&self) -> usize {
        if self.keeps() {
            JITTER_FRAMES
        } else {
            JITTER_PREFILL
        }
    }

    /// What the queue must hold before it plays (at the start, and again after running
    /// dry): the starting cushion — or, while it keeps its depth, what its worst stall
    /// lately needed (a queue that ran dry then was short of a stall; it is not again).
    fn prefill(&self) -> usize {
        match self.stall_need().filter(|_| self.keeping) {
            Some(need) => need,
            None => JITTER_PREFILL,
        }
    }

    /// It ran dry while playing: counted, and if that keeps happening, the link is stalling
    /// again and again.
    fn ran_dry(&mut self) {
        let now = self.late.now;
        self.dried += 1;
        self.dry.push_back(now);
        while self
            .dry
            .front()
            .is_some_and(|at| now.saturating_sub(*at) >= self.within)
        {
            self.dry.pop_front();
        }
        if !self.keeping && self.dry.len() >= self.often {
            self.keeping = true;
            self.kept += 1;
        }
    }

    /// This tick's frame for the mix: none while the queue builds its cushion, and a new
    /// cushion once it runs dry (`run_group_call`'s rule); a frame given back where the
    /// queue has stood deeper than it needs (see the module docs).
    pub(in crate::media::group) fn pop(&mut self) -> Option<Pcm> {
        if !self.playing {
            self.playing = self.frames.len() >= self.prefill();
            self.low = usize::MAX;
            self.ticks = 0;
        }
        if !self.playing {
            return None;
        }
        if self.frames.is_empty() {
            self.playing = false;
            self.ran_dry();
        }
        self.low = self.low.min(self.frames.len());
        self.ticks += 1;
        let cushion = self.cushion();
        if self.ticks >= DRAIN_EVERY {
            self.owed |= self.low > cushion;
            self.low = usize::MAX;
            self.ticks = 0;
        }
        // (No longer over the cushion: nothing is owed.)
        self.owed &= self.frames.len() > cushion;
        if self.owed && smooth(&self.frames[0], &self.frames[1]) {
            self.owed = false;
            let first = self.frames.pop_front()?;
            let mut second = self.frames.pop_front()?;
            crossfade(&first, &mut second);
            self.drained += 1;
            return Some(second);
        }
        self.frames.pop_front()
    }
}

/// Are two consecutive frames alike enough to be played as one — neither much louder than
/// the other (no onset, no click between them)?
pub(super) fn smooth(a: &Pcm, b: &Pcm) -> bool {
    let peak = |f: &Pcm| f.iter().map(|s| s.unsigned_abs() as u32).max();
    let (a, b) = (peak(a).unwrap_or(0), peak(b).unwrap_or(0));
    a <= 2 * b + 256 && b <= 2 * a + 256
}

/// Two consecutive frames played as one: `from` fading out into `into` (in place).
pub(super) fn crossfade(from: &Pcm, into: &mut Pcm) {
    let n = SAMPLES_PER_FRAME as i32;
    for (i, (a, b)) in from.iter().zip(into.iter_mut()).enumerate() {
        let i = i as i32;
        *b = ((*a as i32 * (n - i) + *b as i32 * i) / n) as i16;
    }
}

#[cfg(test)]
mod measure;
