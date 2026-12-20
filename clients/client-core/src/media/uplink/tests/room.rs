//! Several members sharing at once: a [`Mesh`] per share — its sharer's Fan,
//! encoder, pacers and one uplink — and every member's **one downlink**, carrying what
//! every share sends it (one full stream, thumbnails of the others) and every other
//! member's voice, in the order it arrives.
//!
//! Each member watches one share on its stage (the full stream, asked for with its `want`
//! logic and hysteresis, `mesh`'s page schedules) and the others as thumbnails. Members who
//! do not share still talk: their voice to everyone crosses each downlink too (their own
//! uplinks carry nothing else, and are not modelled).

use super::mesh::{Mesh, Packet};
use super::world::VOICE_BYTES;
use super::*;
use crate::media::fan::{Layer, Rules};

/// What waits on a member's downlink: the share it came from (`None`: a voice frame from
/// a member who does not share, measured nowhere), the pair in that share, the packet,
/// its bytes, and how much later it lands for having been lost on the way.
type Waiting = (Option<usize>, usize, Packet, usize, u64);

pub(super) struct Room {
    pub(super) members: usize,
    /// The member each share is from, in the order they started.
    pub(super) sharers: Vec<usize>,
    pub(super) shares: Vec<Mesh>,
    /// Each member's downlink: `(from ms, bits per second)`.
    pub(super) down: Vec<Vec<(u64, u64)>>,
    bucket: Vec<f64>,
    queue: Vec<VecDeque<Waiting>>,
    pub(super) ms: u64,
}

impl Room {
    /// `members` in the call; `sharers` (member indices) share, each on its own uplink of
    /// `up[k]` bits per second. Nobody has started sharing yet; every downlink is fast.
    pub(super) fn new(members: usize, sharers: &[usize], up: &[u64], rules: Rules) -> Room {
        assert_eq!(sharers.len(), up.len(), "an uplink for each sharer");
        let shares = up
            .iter()
            .map(|up| {
                let mut m = Mesh::new(*up, members - 1, rules);
                m.shared_down = true;
                m
            })
            .collect();
        Room {
            members,
            sharers: sharers.to_vec(),
            shares,
            down: vec![vec![(0, 1_000_000_000)]; members],
            bucket: vec![0.0; members],
            queue: vec![VecDeque::new(); members],
            ms: 0,
        }
    }

    /// The member a share's pair `i` goes to (every member but its sharer, in order).
    pub(super) fn member(&self, k: usize, i: usize) -> usize {
        let sharer = self.sharers[k];
        if i < sharer {
            i
        } else {
            i + 1
        }
    }

    /// The pair of share `k` that goes to `member`, if it is not the sharer.
    pub(super) fn pair(&self, k: usize, member: usize) -> Option<usize> {
        let sharer = self.sharers[k];
        match member.cmp(&sharer) {
            std::cmp::Ordering::Less => Some(member),
            std::cmp::Ordering::Equal => None,
            std::cmp::Ordering::Greater => Some(member - 1),
        }
    }

    /// From `from` ms, `member`'s page has share `staged` on its stage (none: a group card)
    /// and every other share as a thumbnail.
    pub(super) fn stage(&mut self, member: usize, staged: Option<usize>, from: u64) {
        for k in 0..self.shares.len() {
            let Some(i) = self.pair(k, member) else {
                continue;
            };
            let layer = if staged == Some(k) {
                Layer::Full
            } else {
                Layer::Thumb
            };
            let page = &mut self.shares[k].pairs[i].page;
            page.retain(|(at, _)| *at < from);
            page.push((from, layer));
        }
    }

    /// Share `k` begins.
    pub(super) fn share(&mut self, k: usize) {
        self.shares[k].share();
    }

    /// Re-seed every share's random streams (frame sizes, losses) from `seed`.
    pub(super) fn reseed(&mut self, seed: u32) {
        for (k, m) in self.shares.iter_mut().enumerate() {
            m.reseed(seed.rotate_left(3 * k as u32) ^ k as u32);
        }
    }

    pub(super) fn run(&mut self, until_ms: u64) {
        while self.ms < until_ms {
            self.step();
        }
    }

    fn step(&mut self) {
        for m in &mut self.shares {
            m.step_out();
        }
        for k in 0..self.shares.len() {
            let out = std::mem::take(&mut self.shares[k].outbox);
            for (i, packet, bytes, late) in out {
                let member = self.member(k, i);
                self.queue[member].push_back((Some(k), i, packet, bytes, late));
            }
        }
        // The voice of every member who is not sharing, to every other member.
        if self.ms.is_multiple_of(20) {
            for member in 0..self.members {
                let talkers = (0..self.members)
                    .filter(|t| *t != member && !self.sharers.contains(t))
                    .count();
                for _ in 0..talkers {
                    self.queue[member].push_back((None, 0, Packet::Sound, VOICE_BYTES, 0));
                }
            }
        }
        for member in 0..self.members {
            let bps = World::at(&self.down[member], self.ms);
            let cap = 3000.0_f64.max(bps as f64 / 8000.0);
            self.bucket[member] = (self.bucket[member] + bps as f64 / 8000.0).min(cap);
            while let Some((k, i, packet, bytes, late)) = self.queue[member].front().copied() {
                if self.bucket[member] < bytes as f64 {
                    break;
                }
                self.bucket[member] -= bytes as f64;
                self.queue[member].pop_front();
                if let Some(k) = k {
                    let pair = &mut self.shares[k].pairs[i];
                    if pair.down_at.is_none() {
                        pair.land(self.ms + late, packet);
                    }
                }
            }
        }
        for m in &mut self.shares {
            m.step_in();
        }
        self.ms += 1;
    }

    /// A member's voice from every sharer over `[from, to)`: the worst 90th percentile.
    pub(super) fn voice_p90(&self, member: usize, from: u64, to: u64) -> i64 {
        (0..self.shares.len())
            .filter_map(|k| {
                self.pair(k, member)
                    .map(|i| self.shares[k].voice(i, from, to).1)
            })
            .max()
            .unwrap_or(0)
    }
}
