//! The playout jitter buffer: how many decoded frames to hold in front of the sound
//! card, and what to do when that runs out.
//!
//! Voice arrives from the network in whatever clumps the internet felt like, and leaves
//! for the speaker at a rate set by a crystal. Something has to absorb the difference,
//! and the only thing that can is a queue. Too shallow and every hiccup is an underrun;
//! too deep and the call is a walkie-talkie.
//!
//! There are **two** depths, and conflating them is a trap worth naming because the
//! first version of this file fell in it:
//!
//! * [`Jitter::rearm`] — how much must be queued before playback resumes. Small and
//!   fixed (one device period, floor 40 ms). Every frame of it is **silence the listener
//!   hears**, paid on every underrun.
//! * [`Jitter::allow`] — how much bunching may be *kept* before the excess is trimmed as
//!   latency. Adaptive: grows a frame per underrun up to [`Jitter::MAX_ALLOW`], decays
//!   back over clean stretches. Costs nothing but delay, and only on a link that has
//!   already proved it needs the room.
//!
//! Making the *re-arm* adaptive is what shipped in v0.1.55 and it was backwards. A deep
//! buffer only helps if it is built **before** the underrun; built after one it is just a
//! longer mute. Seven underruns in the first five seconds took the cushion to its 200 ms
//! cap, so every subsequent glitch cost 200 ms of silence where the old fixed cushion
//! cost 40 — the glitch rate was unchanged and the call got audibly worse. The concealer
//! cannot cover that refill either: `client_core::call::Conceal` stands down on any tick
//! where a frame arrived, and during a refill frames arrive on every tick.
//!
//! Everything here is integer arithmetic on `usize` counters, called from an audio
//! callback: no allocation, no clock reads, no locks beyond the ring's own.

/// The two depths of one playout queue. One per stream direction.
pub(crate) struct Jitter {
    /// Frames required before playback resumes. Fixed; see the module docs.
    rearm: usize,
    /// Frames of bunching that may be kept before the excess is trimmed. Adaptive.
    allow: usize,
    /// False until the queue holds [`Jitter::rearm`], and again from the moment it runs
    /// dry. While false the device is fed silence.
    armed: bool,
    /// Frames released since the last underrun, for the decay below.
    clean: u32,
}

impl Jitter {
    /// 40 ms of cushion before playback resumes.
    ///
    /// The floor, not a target — a device period raises it ([`Jitter::cover_period`]).
    /// Not lower: without a cushion the callback drains the queue to empty on its first
    /// pull and then alternates one-frame-then-silence forever, which is a chop on every
    /// word. Not higher: this is silence the listener hears on every single underrun.
    pub(crate) const REARM: usize = 2;
    /// 60 ms of bunching kept without question.
    pub(crate) const MIN_ALLOW: usize = 3;
    /// 200 ms. Past here the delay is worse than the gap it is hiding.
    pub(crate) const MAX_ALLOW: usize = 10;
    /// Frames released without an underrun before `allow` gives one back (10 s). Slow on
    /// purpose: latency is cheap and re-learning costs a glitch, so the buffer should be
    /// reluctant to bet that the link got better.
    const DECAY_FRAMES: u32 = 500;
    /// How far past `allow` a burst may sit before the excess is discarded (100 ms).
    pub(crate) const TRIM_SLACK: usize = 5;

    pub(crate) fn new() -> Jitter {
        Jitter {
            rearm: Self::REARM,
            allow: Self::MIN_ALLOW,
            armed: false,
            clean: 0,
        }
    }

    /// The current bunching allowance, for diagnostics.
    pub(crate) fn allow(&self) -> usize {
        self.allow
    }

    /// The current re-arm cushion, for diagnostics.
    pub(crate) fn rearm(&self) -> usize {
        self.rearm
    }

    /// Raise the cushion to cover a sound card that pulls `frames` 20 ms frames at a time.
    ///
    /// Depth is counted in frames because that is what the network delivers, but the
    /// device asks in periods of its own choosing and nobody consults us about the size.
    /// A period deeper than the cushion drains it on *every single callback* — a host
    /// that hands out 10 ms periods and one that hands out 85 ms are the same code and a
    /// different call. One period plus a frame is the least that can be served without a
    /// gap; the allowance is held at least as high so a trim can never cut into it.
    pub(crate) fn cover_period(&mut self, frames: usize) {
        let want = frames.saturating_add(1).clamp(Self::REARM, Self::MAX_ALLOW);
        if want > self.rearm {
            self.rearm = want;
        }
        if self.allow < self.rearm {
            self.allow = self.rearm;
        }
    }

    /// May the device be fed from a queue this deep? Arms once the cushion is built.
    pub(crate) fn armed(&mut self, depth: usize) -> bool {
        if !self.armed && depth >= self.rearm {
            self.armed = true;
        }
        self.armed
    }

    /// One frame handed to the device.
    pub(crate) fn released(&mut self) {
        self.clean = self.clean.saturating_add(1);
        if self.clean >= Self::DECAY_FRAMES && self.allow > self.rearm.max(Self::MIN_ALLOW) {
            self.allow -= 1;
            self.clean = 0;
        }
    }

    /// The queue ran dry with the device still asking.
    ///
    /// Re-cushion — at the **same** small depth as always, because that silence is heard
    /// — and let the queue keep one frame more of bunching next time, because that is
    /// what might stop the next one.
    pub(crate) fn underran(&mut self) {
        self.armed = false;
        self.clean = 0;
        if self.allow < Self::MAX_ALLOW {
            self.allow += 1;
        }
    }

    /// How many frames to discard from a queue this deep to bring it back inside the
    /// allowance.
    ///
    /// Zero in every ordinary case. Non-zero only after a stall on the far side ended
    /// with its backlog arriving at once, where the choice is between one discarded
    /// stretch now and that much extra delay on every word afterwards.
    pub(crate) fn overrun(&self, depth: usize) -> usize {
        depth.saturating_sub(self.allow + Self::TRIM_SLACK)
    }

    /// The depth a trim should leave behind.
    pub(crate) fn keep(&self) -> usize {
        self.allow + Self::TRIM_SLACK
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_arms_at_the_cushion_and_not_before() {
        let mut j = Jitter::new();
        assert!(!j.armed(0));
        assert!(!j.armed(Jitter::REARM - 1));
        assert!(j.armed(Jitter::REARM));
        // Once armed it stays armed as the queue drains — the whole point is to play
        // through the dip, not to re-gate on every frame.
        assert!(j.armed(1));
        assert!(j.armed(0));
    }

    /// The v0.1.55 regression, guarded.
    ///
    /// A bad link must buy *latency tolerance*, never a longer mute. Making the re-arm
    /// cushion adaptive took every glitch from 40 ms of silence to 200 ms while leaving
    /// the glitch rate untouched — the call measurably got worse. If this ever fails
    /// because the two depths were merged back into one "target", read the module docs
    /// before changing it back.
    #[test]
    fn underruns_buy_latency_tolerance_and_never_a_longer_mute() {
        let mut j = Jitter::new();
        let cushion = j.rearm();
        for _ in 0..Jitter::MAX_ALLOW * 3 {
            j.underran();
            assert_eq!(
                j.rearm(),
                cushion,
                "the silence paid per underrun must not grow with the underruns"
            );
            assert!(
                j.armed(cushion),
                "and the cushion still re-arms at that depth"
            );
        }
        assert_eq!(j.allow(), Jitter::MAX_ALLOW, "the allowance is what grew");
    }

    #[test]
    fn a_bad_link_grows_the_allowance_and_a_good_one_gives_it_back() {
        let mut j = Jitter::new();
        assert_eq!(j.allow(), Jitter::MIN_ALLOW);
        for _ in 0..3 {
            j.underran();
        }
        assert_eq!(j.allow(), Jitter::MIN_ALLOW + 3);
        // Growth is capped: past MAX_ALLOW the delay is worse than the gap.
        for _ in 0..50 {
            j.underran();
        }
        assert_eq!(j.allow(), Jitter::MAX_ALLOW);

        // And it decays, one frame per clean stretch, never below the floor.
        for _ in 0..(Jitter::DECAY_FRAMES as usize * (Jitter::MAX_ALLOW + 2)) {
            j.released();
        }
        assert_eq!(j.allow(), Jitter::MIN_ALLOW);
    }

    #[test]
    fn one_underrun_does_not_undo_a_whole_clean_stretch_of_decay() {
        let mut j = Jitter::new();
        j.underran();
        j.underran();
        assert_eq!(j.allow(), Jitter::MIN_ALLOW + 2);
        // Just short of a decay step, then a glitch: the counter restarts, the allowance
        // does not jump back down on the next handful of frames.
        for _ in 0..(Jitter::DECAY_FRAMES - 1) {
            j.released();
        }
        j.underran();
        for _ in 0..(Jitter::DECAY_FRAMES - 1) {
            j.released();
        }
        assert_eq!(j.allow(), Jitter::MIN_ALLOW + 3);
    }

    /// A device that pulls more than the cushion in one go would otherwise underrun on
    /// every callback and learn the number the hard way, one glitch at a time.
    #[test]
    fn a_deep_device_period_raises_the_cushion_instead_of_being_discovered_by_glitching() {
        let mut j = Jitter::new();
        j.cover_period(5); // 100 ms of device period
        assert_eq!(j.rearm(), 6);
        assert!(!j.armed(5), "five frames cannot serve a five-frame pull");
        assert!(j.armed(6));
        // A trim must never cut into the cushion the device needs.
        assert!(j.allow() >= j.rearm());

        // A shallow period afterwards (device swap) must not lower a cushion already
        // proved necessary — the deep device may come back, and being wrong downward
        // costs an audible glitch.
        j.cover_period(1);
        assert_eq!(j.rearm(), 6);

        // Still bounded by the ceiling.
        let mut deep = Jitter::new();
        deep.cover_period(1000);
        assert_eq!(deep.rearm(), Jitter::MAX_ALLOW);
    }

    #[test]
    fn a_late_burst_is_trimmed_back_toward_the_allowance_but_clumping_is_not() {
        let j = Jitter::new();
        assert_eq!(j.overrun(0), 0);
        assert_eq!(
            j.overrun(j.keep()),
            0,
            "ordinary clumping rides in the slack"
        );
        assert_eq!(j.overrun(j.keep() + 4), 4);
    }
}
