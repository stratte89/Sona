//! How loud the peer's shared audio plays: one level for a 1:1 call's peer, set by the
//! listener for the call; in a group call, the level of the sharer whose sound is playing
//! (each sharer has their own: `call::group_stage`).

use std::sync::atomic::{AtomicBool, Ordering};

/// How loud to play the **peer's shared system audio**, in percent, and whether the
/// listener has muted it outright.
///
/// Not the same thing as the peer's voice, and not persisted: a share is a thing that
/// happens during one call, so the control resets with it. The default is deliberately
/// half — shared audio is a whole desktop's output arriving next to one person talking,
/// and at unity it buries them. Mute is separate from the level so that un-muting
/// returns to where the slider was rather than to the default.
///
/// Same 0-200 % range and the same curve as a voice
/// ([`client_core::call::gain_factor`]): a share can be too quiet as easily as too
/// loud, and one scale for both is one thing to learn.
pub static SHARE_AUDIO_GAIN: std::sync::atomic::AtomicU32 =
    std::sync::atomic::AtomicU32::new(SHARE_AUDIO_DEFAULT);
pub static SHARE_AUDIO_MUTED: AtomicBool = AtomicBool::new(false);
/// Half. See [`SHARE_AUDIO_GAIN`].
pub const SHARE_AUDIO_DEFAULT: u32 = 50;

/// In a group call the share sound playing is one sharer's, at that sharer's own level
/// (`call::group_stage`), set with each frame of it the sink lets through. [`NO_GROUP_GAIN`]
/// — always, in a 1:1 call — leaves the level above in charge.
static SHARE_AUDIO_GROUP: std::sync::atomic::AtomicU32 =
    std::sync::atomic::AtomicU32::new(NO_GROUP_GAIN);
const NO_GROUP_GAIN: u32 = u32::MAX;

/// The level (percent, 0 when muted) of the group sharer whose sound is playing, or `None`
/// once no group call is.
pub(crate) fn set_group_share_gain(gain: Option<u32>) {
    SHARE_AUDIO_GROUP.store(gain.unwrap_or(NO_GROUP_GAIN), Ordering::Relaxed);
}

/// The gain the mixer should actually apply to shared audio right now.
pub fn share_audio_gain() -> u32 {
    let group = SHARE_AUDIO_GROUP.load(Ordering::Relaxed);
    if group != NO_GROUP_GAIN {
        group
    } else if SHARE_AUDIO_MUTED.load(Ordering::Relaxed) {
        0
    } else {
        SHARE_AUDIO_GAIN.load(Ordering::Relaxed)
    }
}

/// Reset the share controls to their defaults. Called when a call ends: these are
/// per-call by design, and a level left over from the last call would be a surprise.
pub fn reset_share_audio() {
    SHARE_AUDIO_GAIN.store(SHARE_AUDIO_DEFAULT, Ordering::Relaxed);
    SHARE_AUDIO_MUTED.store(false, Ordering::Relaxed);
    SHARE_AUDIO_GROUP.store(NO_GROUP_GAIN, Ordering::Relaxed);
}

/// An aux ring with no mixer behind it, for tests that watch what a sink lets through.
#[cfg(test)]
pub(crate) fn test_aux() -> super::AuxSink {
    super::FrameRing::new(
        super::aux_share::AUX_RING_FRAMES,
        &super::probe::AUX_PUSH,
        &super::probe::AUX_DROP,
    )
}

#[cfg(test)]
impl<T> super::FrameRing<T> {
    /// What is queued, for a test to take back.
    pub(crate) fn drain(&self) -> Vec<T> {
        self.q
            .lock()
            .map(|mut q| q.drain(..).collect())
            .unwrap_or_default()
    }
}
