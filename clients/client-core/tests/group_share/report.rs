//! What a call measured, per pair and direction, per leg, per member.

// Harness surface for the group media engine's tests: not every test uses every part of it.
#![allow(dead_code)]

use super::mesh::{MemberEvent, MeshOutcome, Via};
use super::voice::{percentile, tick_lateness};

/// One direction of one pair's voice over a window.
#[derive(Clone, Debug)]
pub struct PairVoice {
    pub from: usize,
    pub to: usize,
    /// Frames the sender's engine read (one per tick, sent on every live leg).
    pub sent: usize,
    /// Frames the receiver played that carried the sender's voice.
    pub heard: usize,
    /// `sent − heard`, never below 0: lost on the way, dropped by the jitter queue, or
    /// played as silence while it re-cushioned.
    pub lost: usize,
    /// Times the receiver played a tick without the sender (whose voice runs on every
    /// tick) after hearing it on the one before: its jitter queue ran dry, or
    /// re-cushioned. A dropout delays frames rather than losing them, so `lost` does not
    /// see one.
    pub dropouts: usize,
    /// Clicks heard, and how late: p50, p90, worst (ms past the top of the second, as in
    /// `share_uplink.rs`).
    pub clicks: usize,
    pub p50: u32,
    pub p90: u32,
    pub worst: u32,
}

impl PairVoice {
    pub fn loss(&self) -> f64 {
        self.lost as f64 / self.sent.max(1) as f64
    }
}

/// A member's voice tick over a window (`share_uplink.rs`'s `tick_lateness`).
#[derive(Clone, Copy, Debug)]
pub struct Tick {
    pub p50: f64,
    pub p99: f64,
    pub worst: f64,
    /// Share of ticks more than 5 ms late.
    pub over5: f64,
    pub restarts: u32,
}

impl MeshOutcome {
    pub fn n(&self) -> usize {
        self.members.len()
    }

    /// Member `m` was in the call for all of `[from, to)`.
    pub fn present(&self, m: usize, from: u32, to: u32) -> bool {
        self.members[m]
            .stints
            .iter()
            .any(|&(a, b)| a <= from && b >= to)
    }

    /// One direction of a pair's voice between two moments.
    pub fn voice(&self, from: usize, to: usize, w: (u32, u32)) -> PairVoice {
        let (a, b) = (w.0 as u64 * 1000, w.1 as u64 * 1000);
        let sent = self.members[from]
            .rec
            .ticks
            .lock()
            .unwrap()
            .iter()
            .filter(|t| (a..b).contains(t))
            .count();
        let mut late: Vec<u32> = self.members[to].rec.clicks.lock().unwrap()[from]
            .iter()
            .filter(|(at, _)| (w.0..w.1).contains(at))
            .map(|(_, l)| *l)
            .collect();
        late.sort_unstable();
        // What was sent in the window is heard one path later: count the window shifted
        // by the pair's median lateness, so its edges do not count as loss.
        let shift = if late.is_empty() {
            0
        } else {
            percentile(&late, 0.5)
        };
        let heard: Vec<u32> = self.members[to].rec.heard.lock().unwrap()[from]
            .iter()
            .copied()
            .filter(|at| (w.0 + shift..w.1 + shift).contains(at))
            .collect();
        // (Ticks are 20 ms apart, give or take the tick's own lateness.)
        let dropouts = heard.windows(2).filter(|p| p[1] - p[0] > 30).count();
        let heard = heard.len();
        PairVoice {
            from,
            to,
            sent,
            heard,
            lost: sent.saturating_sub(heard),
            dropouts,
            clicks: late.len(),
            p50: percentile(&late, 0.5),
            p90: percentile(&late, 0.9),
            worst: late.last().copied().unwrap_or(u32::MAX),
        }
    }

    /// Every direction of every pair whose two members were in the call for the whole
    /// window.
    pub fn voices(&self, w: (u32, u32)) -> Vec<PairVoice> {
        let mut out = Vec::new();
        for from in 0..self.n() {
            for to in 0..self.n() {
                if from != to && self.present(from, w.0, w.1) && self.present(to, w.0, w.1) {
                    out.push(self.voice(from, to, w));
                }
            }
        }
        out
    }

    /// Dropouts on every pair direction over the window (see [`PairVoice::dropouts`]).
    pub fn dropouts(&self, w: (u32, u32)) -> usize {
        self.voices(w).iter().map(|v| v.dropouts).sum()
    }

    pub fn tick(&self, m: usize, w: (u32, u32)) -> Option<Tick> {
        let ticks = self.members[m].rec.ticks.lock().unwrap();
        tick_lateness(&ticks, w.0, w.1).map(|(p50, p99, worst, over5, restarts)| Tick {
            p50,
            p99,
            worst,
            over5,
            restarts,
        })
    }

    /// Bits a second member `m`'s leg to `peer` put on `m`'s uplink, and got back.
    pub fn leg_bps(&self, m: usize, peer: usize, w: (u32, u32)) -> (f64, f64) {
        let label = format!("{}>{}", self.members[m].key, self.members[peer].key);
        let mut up = 0.0;
        let mut down = 0.0;
        for flow in self.members[m].shaper.flows() {
            if flow.label() == label {
                up += flow.up.bps(w.0, w.1);
                down += flow.down.bps(w.0, w.1);
            }
        }
        (up, down)
    }

    /// Bits a second through member `m`'s uplink, all legs.
    pub fn uplink_bps(&self, m: usize, w: (u32, u32)) -> f64 {
        self.members[m].shaper.up.carried.bps(w.0, w.1)
    }

    /// Member `m`'s uplink queue, ms: (p95, worst) over the samples in the window.
    pub fn up_queue(&self, m: usize, w: (u32, u32)) -> (f64, f64) {
        let mut q: Vec<f64> = self.members[m]
            .queue
            .iter()
            .filter(|(at, ..)| (w.0..w.1).contains(at))
            .map(|(_, up, _)| *up)
            .collect();
        if q.is_empty() {
            return (0.0, 0.0);
        }
        q.sort_by(|a, b| a.partial_cmp(b).expect("not NaN"));
        (q[((q.len() - 1) as f64 * 0.95) as usize], q[q.len() - 1])
    }

    /// When member `at` first reported `peer` connected after `after` ms.
    pub fn connected_at(&self, at: usize, peer: usize, after: u32) -> Option<u32> {
        let key = &self.members[peer].key;
        self.members[at]
            .events
            .iter()
            .find(|(t, e)| *t >= after && *e == MemberEvent::Connected(key.clone()))
            .map(|(t, _)| *t)
    }

    /// When member `at` first reported `peer` gone after `after` ms.
    pub fn left_at(&self, at: usize, peer: usize, after: u32) -> Option<u32> {
        let key = &self.members[peer].key;
        self.members[at]
            .events
            .iter()
            .find(|(t, e)| *t >= after && *e == MemberEvent::Left(key.clone()))
            .map(|(t, _)| *t)
    }

    /// The moment every member present from the start had every other connected.
    pub fn mesh_up_at(&self) -> Option<u32> {
        let mut latest = 0;
        for a in 0..self.n() {
            for b in 0..self.n() {
                if a != b && self.members[a].initial && self.members[b].initial {
                    latest = latest.max(self.connected_at(a, b, 0)?);
                }
            }
        }
        Some(latest)
    }

    /// A readable account of the window: every pair direction, every member.
    pub fn table(&self, w: (u32, u32)) -> String {
        let via = match self.via {
            Via::Quic => "QUIC",
            Via::WebSocket => "WS",
        };
        let mut s = format!(
            "{} members, {via}, window {}–{} s\n  pair   sent heard lost% drops  clicks p50 p90 max   leg kb/s up/down\n",
            self.n(),
            w.0 / 1000,
            w.1 / 1000
        );
        for v in self.voices(w) {
            let (up, down) = self.leg_bps(v.from, v.to, w);
            s += &format!(
                "  m{}>m{} {:>5} {:>5} {:>5.1} {:>5} {:>4} {:>5} {:>3} {:>4}   {:>4.0}/{:<4.0}\n",
                v.from,
                v.to,
                v.sent,
                v.heard,
                v.loss() * 100.0,
                v.dropouts,
                v.clicks,
                v.p50,
                v.p90,
                v.worst,
                up / 1000.0,
                down / 1000.0,
            );
        }
        s +=
            "  member engine  uplink kb/s  queue p95/max ms  tick p50/p99/max ms  >5ms  restarts\n";
        for m in 0..self.n() {
            if !self.present(m, w.0, w.1) {
                continue;
            }
            let (q95, qmax) = self.up_queue(m, w);
            let t = self.tick(m, w);
            s += &format!(
                "  m{m}     {:<7} {:>10.0}  {:>7.1}/{:<7.1}  {}\n",
                self.members[m].engine,
                self.uplink_bps(m, w) / 1000.0,
                q95,
                qmax,
                t.map(|t| format!(
                    "{:>5.1}/{:>5.1}/{:>6.1}   {:>4.1}%  {}",
                    t.p50,
                    t.p99,
                    t.worst,
                    t.over5 * 100.0,
                    t.restarts
                ))
                .unwrap_or_else(|| "-".into()),
            );
        }
        s
    }
}
