//! The peer's shared audio on its way to the speaker: a jitter buffer of its own.
//!
//! Shared audio used to ride the voice path's buffer — one [`Jitter`], armed by
//! whichever of the two rings was deeper, popping one frame of each per step. That is
//! the wrong buffer for it twice over:
//!
//! * **Too shallow.** Voice is a conversation; 60 ms is right for it and 200 ms is
//!   already a walkie-talkie. A shared video's sound is a broadcast: nobody answers it,
//!   so it can afford the depth that actually rides out a bad connection.
//! * **Not a buffer at all, in practice.** With voice flowing the mixer was always
//!   armed, so a shared-audio frame that arrived one tick late simply was not there
//!   when its step came: 20 ms of silence cut into the music with a hard edge on each
//!   side. On a jittery link that is the crackle — not loss, just lateness the buffer
//!   never absorbed, because the buffer was voice's.
//!
//! So shared audio is stepped on its own here, and voice does not know it exists:
//! nothing in this file can lengthen, shorten or re-arm the voice queue.
//!
//! ## What it does with trouble
//!
//! * **Late packets** — depth. [`AuxJitter`] holds [`AuxJitter::rearm`] frames before
//!   it starts and keeps up to [`AuxJitter::allow`] of bunching. Automatic by default,
//!   or a depth the listener picks ([`SHARE_BUFFER_MS`]).
//! * **Lost packets** — never reach this file as gaps. The engine conceals them in
//!   sequence before decoding the next one
//!   ([`client_core::media::sharerx::ShareAudioRx`]), so the stream that arrives here
//!   has its full length and the buffer simply plays through.
//! * **Running dry** — a fade, never a hole. One frame is always held back, so when
//!   the ring empties the last frame is known to be the last and is faded out over its
//!   whole length; what comes back is faded in. A stretch of quiet with soft edges is
//!   barely noticed under a video. A stretch of quiet with hard edges is two clicks.
//! * **A backlog** — trimmed back to the allowance, counted as
//!   [`probe::PLAYOUT_TRIM`], by cross-fading across what is removed rather than
//!   cutting the waveform.
//!
//! Integer arithmetic and a few float multiplies per frame, called from an audio
//! callback: no allocation, no clock reads (time is counted in samples handed in by the
//! caller), no locks beyond the ring's own.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use client_core::call::{SAMPLES_PER_FRAME, SAMPLE_RATE};
use client_core::media::SCREEN_AUDIO_SAMPLES;

use super::{probe, FrameRing, Jitter};

pub(crate) type AuxFrame = [i16; SCREEN_AUDIO_SAMPLES];
pub(crate) type VoiceFrame = [i16; SAMPLES_PER_FRAME];

/// How deep the listener wants shared audio buffered, in milliseconds. Zero — the
/// default — is automatic: shallow on a clean link, deeper on one that proves it needs
/// the room. Persisted by the UI and applied to a live share at once.
pub static SHARE_BUFFER_MS: AtomicU32 = AtomicU32::new(0);

/// The depths offered. Anything else asked for is moved to the nearest of these.
pub const SHARE_BUFFER_CHOICES: [u32; 4] = [0, 150, 500, 1000];

/// Set the listener's buffer depth, snapping to an offered value.
pub fn set_share_buffer(ms: u32) -> u32 {
    let ms = SHARE_BUFFER_CHOICES
        .into_iter()
        .min_by_key(|c| c.abs_diff(ms))
        .unwrap_or(0);
    SHARE_BUFFER_MS.store(ms, Ordering::Relaxed);
    ms
}

/// Frames the aux ring can hold (1.6 s): the deepest setting, its slack, and room for
/// a burst to land in before the buffer decides how much of it to keep.
pub(crate) const AUX_RING_FRAMES: usize = AuxJitter::MAX + AuxJitter::SLACK + 25;

/// The two depths of the shared-audio queue. Same shape as voice's [`Jitter`] — a
/// re-arm cushion and a bunching allowance — with a deeper envelope and, when the
/// listener has chosen a depth, both pinned to it.
pub(crate) struct AuxJitter {
    /// The listener's depth in frames, or `None` for automatic.
    fixed: Option<usize>,
    /// The sound card's period in frames. See [`Jitter::cover_period`]: a cushion
    /// shallower than one device pull is drained by every pull.
    period: usize,
    /// Automatic only: bunching kept before the excess is trimmed. Grows when the link
    /// stalls, decays over clean stretches.
    allow: usize,
    /// Frames played since the last stall, for the decay.
    clean: u32,
}

impl AuxJitter {
    /// Automatic: 100 ms before playback (re)starts.
    ///
    /// Deeper than voice's 40, because here it is cheap, and not deeper, because this
    /// is silence the listener hears whenever the buffer does run dry.
    pub(crate) const AUTO_REARM: usize = 5;
    /// Automatic: 160 ms of bunching kept without question.
    pub(crate) const AUTO_ALLOW: usize = 8;
    /// One second. The deepest setting, and as far as automatic will go.
    pub(crate) const MAX: usize = 50;
    /// How far past the allowance a burst may sit before it is trimmed (100 ms), so an
    /// ordinary clump does not cost a splice.
    pub(crate) const SLACK: usize = 5;
    /// Frames played cleanly before automatic gives one frame of allowance back (10 s).
    /// Slow on purpose, as for voice: latency here is cheap and re-learning costs a
    /// glitch.
    const DECAY_FRAMES: u32 = 500;

    fn new() -> AuxJitter {
        AuxJitter {
            fixed: None,
            period: 0,
            allow: Self::AUTO_ALLOW,
            clean: 0,
        }
    }

    /// Frames required before playback (re)starts.
    pub(crate) fn rearm(&self) -> usize {
        self.fixed
            .unwrap_or(Self::AUTO_REARM)
            .max(self.period + 1)
            .clamp(2, Self::MAX)
    }

    /// Frames of depth kept; a queue past this by [`AuxJitter::SLACK`] is trimmed back
    /// to it.
    pub(crate) fn allow(&self) -> usize {
        match self.fixed {
            // A chosen depth is the depth: built before playing, and held to.
            Some(_) => self.rearm(),
            None => self.allow.max(self.rearm()),
        }
    }

    /// The link stalled for longer than the buffer was deep.
    ///
    /// Automatic keeps half as much again next time. Multiplicative, where voice adds
    /// one frame: voice must stay shallow and learns reluctantly; this may go to a
    /// second, and a stall of 300 ms should be covered after two or three of them
    /// rather than after fifteen.
    fn stalled(&mut self) {
        self.clean = 0;
        if self.fixed.is_none() {
            self.allow = (self.allow + 2).max(self.allow * 3 / 2).min(Self::MAX);
        }
    }

    fn released(&mut self) {
        self.clean = self.clean.saturating_add(1);
        if self.clean >= Self::DECAY_FRAMES {
            self.clean = 0;
            if self.allow > Self::AUTO_ALLOW {
                self.allow -= 1;
            }
        }
    }
}

/// Dry for longer than this and it was not a stall: the peer stopped sharing (3 s, in
/// 48 kHz samples). Stopping a share must not teach the buffer that the link is bad.
const STALL_MAX: u64 = 3 * SAMPLE_RATE as u64;

/// Queued, short of the cushion, and not growing for this long: leftovers (1 s).
const STALE: u64 = SAMPLE_RATE as u64;

/// Stereo sample pairs a resumed stream is faded in over (10 ms).
const FADE_IN: usize = 480;

/// The shared-audio playout: the ring's consumer, one frame per 20 ms step.
pub(crate) struct AuxPlayout {
    jit: AuxJitter,
    /// The next frame out. Held back one step so that the last frame before a dry
    /// spell is known to be the last while it can still be faded.
    held: Option<AuxFrame>,
    playing: bool,
    fade_in: bool,
    /// The listener changed the depth: stop, build the new one, start again.
    rebuffer: bool,
    /// Device time, in 48 kHz samples, and when the buffer last ran dry on that clock.
    now: u64,
    dry_at: Option<u64>,
    /// While waiting for the cushion: how much was queued when last looked at, and
    /// since when it has been exactly that.
    waiting: (usize, u64),
}

impl AuxPlayout {
    pub(crate) fn new() -> AuxPlayout {
        AuxPlayout {
            jit: AuxJitter::new(),
            held: None,
            playing: false,
            fade_in: false,
            rebuffer: false,
            now: 0,
            dry_at: None,
            waiting: (0, 0),
        }
    }

    /// Start of one device pass: `elapsed` 48 kHz samples have gone by since the last
    /// one, and the device pulls `period` 20 ms frames at a time.
    pub(crate) fn begin(&mut self, elapsed: u64, period: usize) {
        self.begin_with(elapsed, period, SHARE_BUFFER_MS.load(Ordering::Relaxed));
    }

    /// [`AuxPlayout::begin`] with the listener's depth passed in rather than read from
    /// the process-wide setting.
    pub(crate) fn begin_with(&mut self, elapsed: u64, period: usize, ms: u32) {
        self.now += elapsed;
        self.jit.period = period.min(AuxJitter::MAX - 1);
        let fixed = (ms > 0).then(|| (ms as usize).div_ceil(20).clamp(2, AuxJitter::MAX));
        if fixed != self.jit.fixed {
            self.jit.fixed = fixed;
            // Back to automatic starts from the default, not from wherever a fixed
            // depth happened to leave the allowance.
            self.jit.allow = AuxJitter::AUTO_ALLOW;
            self.jit.clean = 0;
            self.rebuffer = true;
        }
    }

    /// The next 20 ms of shared audio, or `None` while there is none to play.
    pub(crate) fn step(&mut self, ring: &FrameRing<AuxFrame>) -> Option<AuxFrame> {
        if !self.playing {
            let queued = ring.len();
            if queued < self.jit.rearm() {
                // Frames that are not being added to are not a cushion being built:
                // they are the tail of a share that ended before it filled. Left here
                // they would be the first thing heard of the *next* one.
                if queued != self.waiting.0 {
                    self.waiting = (queued, self.now);
                } else if queued > 0 && self.now.saturating_sub(self.waiting.1) > STALE {
                    ring.trim_to(0);
                    self.waiting = (0, self.now);
                }
                return None;
            }
            // Coming back. Whether what just ended was a stall or a stopped share is
            // only knowable now, by how long it lasted.
            if let Some(at) = self.dry_at.take() {
                if self.now.saturating_sub(at) <= STALL_MAX {
                    self.jit.stalled();
                    probe::AUX_UNDERRUN.bump();
                }
            }
            self.playing = true;
            self.fade_in = true;
            self.rebuffer = false;
            self.held = ring.pop();
        }
        let Some(mut out) = self.held.take() else {
            self.playing = false;
            return None;
        };

        // A new depth that what is queued does not reach: stop here, cleanly, and
        // start again once it has been built. (A shallower one needs no stop — the
        // trim below brings the queue down to it.)
        if std::mem::take(&mut self.rebuffer) && ring.len() + 1 < self.jit.rearm() {
            fade_out(&mut out);
            self.playing = false;
            return Some(out);
        }

        // A backlog: more queued than this link has shown it needs. Remove it by
        // fading from the frame in hand into the one that follows the removed stretch.
        if ring.len() > self.jit.allow() + AuxJitter::SLACK {
            let gone = ring.trim_to(self.jit.allow().max(2));
            probe::PLAYOUT_TRIM.add(gone as u64);
            if let Some(next) = ring.pop() {
                crossfade(&mut out, &next);
            }
        }

        match ring.pop() {
            Some(next) => {
                self.held = Some(next);
                self.jit.released();
            }
            None => {
                // Nothing behind this frame: it is the last, so it ends in a fade.
                fade_out(&mut out);
                self.playing = false;
                self.dry_at = Some(self.now);
            }
        }
        if std::mem::take(&mut self.fade_in) {
            for k in 0..FADE_IN {
                let w = raised(k as f32 / FADE_IN as f32);
                out[2 * k] = (out[2 * k] as f32 * w) as i16;
                out[2 * k + 1] = (out[2 * k + 1] as f32 * w) as i16;
            }
        }
        Some(out)
    }

    /// Publish the buffer's state for the periodic report: frames queued (the held one
    /// included), and its two depths.
    pub(crate) fn publish(&self, ring: &FrameRing<AuxFrame>) {
        probe::publish_share_buffer(
            ring.len() + self.held.is_some() as usize,
            self.jit.rearm(),
            self.jit.allow(),
        );
    }
}

/// A raised-cosine ramp from 0 to 1 as `t` goes 0 → 1. No corner at either end, which
/// is what makes a fade inaudible where a straight line is merely quiet.
fn raised(t: f32) -> f32 {
    0.5 - 0.5 * (std::f32::consts::PI * t.clamp(0.0, 1.0)).cos()
}

/// Fade a whole frame out.
fn fade_out(frame: &mut AuxFrame) {
    let pairs = SCREEN_AUDIO_SAMPLES / 2;
    for k in 0..pairs {
        let w = 1.0 - raised(k as f32 / pairs as f32);
        frame[2 * k] = (frame[2 * k] as f32 * w) as i16;
        frame[2 * k + 1] = (frame[2 * k + 1] as f32 * w) as i16;
    }
}

/// Fade `out` into `next` across the whole frame.
fn crossfade(out: &mut AuxFrame, next: &AuxFrame) {
    let pairs = SCREEN_AUDIO_SAMPLES / 2;
    for k in 0..pairs {
        let w = raised(k as f32 / pairs as f32);
        for c in 0..2 {
            let i = 2 * k + c;
            out[i] = (out[i] as f32 * (1.0 - w) + next[i] as f32 * w) as i16;
        }
    }
}

/// One 20 ms step of the playout mix: the peer's voice and the peer's shared audio,
/// each from its own queue under its own rules.
pub(crate) struct Mixed {
    pub voice: Option<VoiceFrame>,
    pub aux: Option<AuxFrame>,
}

/// Both playout queues' consumers, stepped together and deciding separately.
///
/// "Together" is only the clock: one step is 20 ms of device time for both. Whether
/// voice plays in a step is [`Jitter`]'s decision from the voice ring alone, and
/// whether shared audio does is [`AuxPlayout`]'s from the aux ring alone. They used to
/// share one decision — armed by the deeper ring, trimmed to the same depth — which is
/// how a share could hold a second of voice back, or voice's 60 ms could starve a
/// share.
pub(crate) struct Mixdown {
    pub(crate) jit: Jitter,
    pub(crate) aux: AuxPlayout,
    armed: bool,
}

impl Mixdown {
    pub(crate) fn new() -> Mixdown {
        Mixdown {
            jit: Jitter::new(),
            aux: AuxPlayout::new(),
            armed: false,
        }
    }

    /// Start of one device pass. `elapsed` is 48 kHz samples since the last pass and
    /// `period` the frames the device pulls at once (zero where that is not known).
    pub(crate) fn begin(
        &mut self,
        play: &FrameRing<VoiceFrame>,
        aux: &FrameRing<AuxFrame>,
        elapsed: u64,
        period: usize,
        starving: &AtomicBool,
    ) {
        if period > 0 {
            // The card names its own period, and the cushion has to cover it or it is
            // drained on every callback.
            self.jit.cover_period(period);
        }
        // A burst that arrived all at once after a stall on the far side is delay, not
        // audio: shed the front of it rather than carry it for the rest of the call.
        // Voice only — a backlog of shared audio is judged against its own allowance.
        let depth = play.len();
        if self.jit.overrun(depth) > 0 {
            probe::PLAYOUT_TRIM.add(play.trim_to(self.jit.keep()) as u64);
        }
        probe::publish_jitter(self.jit.rearm(), self.jit.allow());
        self.armed = self.jit.armed(play.len());
        // Published before the steps as well as during them: the engine may read this
        // between two passes, and a cushion that has just been built is playable now.
        starving.store(!self.armed, Ordering::Relaxed);
        self.aux.begin(elapsed, period);
        self.aux.publish(aux);
    }

    /// The next 20 ms, or `None` when neither queue has anything to play.
    ///
    /// `dry_is_underrun`: an armed voice queue found empty means the device is about
    /// to play silence where a frame belonged (true on the desktop, where this runs
    /// inside the device's own callback). False where the caller only feeds a device
    /// that keeps its own cushion and reports its own underruns (Android).
    pub(crate) fn step(
        &mut self,
        play: &FrameRing<VoiceFrame>,
        aux: &FrameRing<AuxFrame>,
        starving: &AtomicBool,
        dry_is_underrun: bool,
    ) -> Option<Mixed> {
        let voice = if self.armed { play.pop() } else { None };
        let shared = self.aux.step(aux);
        match voice {
            Some(_) => {
                self.jit.released();
                probe::PLAY_POP.bump();
            }
            None if self.armed && dry_is_underrun => {
                probe::PLAYOUT_UNDERRUN.bump();
                // Re-cushion, and hold a deeper queue next time — a link that ran dry
                // once will do it again at the same depth.
                self.jit.underran();
                self.armed = false;
                // The engine's concealer keys off this: while it is set, its 20 ms
                // tick synthesises audio into the ring instead of leaving the cushion
                // to be rebuilt out of silence.
                starving.store(true, Ordering::Relaxed);
            }
            None => {}
        }
        if shared.is_some() {
            probe::AUX_POP.bump();
        }
        (voice.is_some() || shared.is_some()).then_some(Mixed { voice, aux: shared })
    }

    /// Is the voice queue being played from (rather than rebuilding its cushion)?
    #[cfg_attr(not(target_os = "android"), allow(dead_code))]
    pub(crate) fn voice_armed(&self) -> bool {
        self.armed
    }
}

#[cfg(test)]
#[path = "aux_tests.rs"]
mod tests;
