//! The seam between the group media engine and the shell that drives it: the types both
//! sides are built against. Types only: nothing here runs a call.
//!
//! The engine (`run_group_call`'s successor, flag on) takes the shell's capture and output
//! as a [`GroupMediaIo`], reads the call's live state through a [`GroupMediaShared`], and
//! reports through [`GroupMediaEvent`]s. Decoded media from the other members lands in a
//! [`GroupMediaSink`], every call naming the member device it came from — the shell maps
//! that to a username and a stream id for the page.
//!
//! Keys: a *member device key* (`peer_key`) is the ratchet identity key of the device on
//! the other end of a pair leg — the key `GroupLeg::peer_key`, [`super::PeerCaps`] and
//! [`crate::groupcall::PeerGains`] use. Never a username: a leg exists before its name is
//! resolved, and a member's devices are different legs.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use crate::call::AudioIo;
use crate::groupcall::PeerGains;
use crate::media::{
    video, EncoderFactory, MediaToggles, ScreenAudioSource, Track, VideoSource,
    SCREEN_AUDIO_SAMPLES,
};

use super::PeerCaps;

/// One share as a viewer receives it: what the viewer asks the sharer for (the new
/// control message `Want{k, l}`), and what the sharer says it is sending (`Serving{k, l}`).
/// How these are numbered on the wire is the engine's to fix.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Layer {
    /// Nothing at all (the thumbnail layer paused for someone not watching — degradation
    /// step 6).
    None,
    /// The thumbnail layer, T: 480 px wide, about a frame a second, every frame a keyframe.
    Thumb,
    /// The full layer, H: the share's own ladder. What a viewer gets when the page has said
    /// nothing — a page that never reports focus still sees shares at full quality.
    #[default]
    Full,
}

/// Shell → engine: how the page is showing each member's share right now, keyed by the
/// sharer's member device key — `Full` on the stage, `Thumb` anywhere else (the strip, the
/// "+N" picker, parked, the corner bubble).
///
/// Written by the shell from the `thumb` flag of `call_tile_room` / `call_frame_ack` for a
/// group stream id, as the page says it, with no smoothing. The engine turns it into `Want`
/// with the hysteresis (ask for H after ≥0.5 s on stage, let it go ≥20 s after), so the
/// page and the shell never have to. Unlike a 1:1 call, where `thumb` only sizes what the
/// webview is sent, in a group call it decides what the sharer sends.
#[derive(Clone, Default, Debug)]
pub struct ShareFocus(Arc<Mutex<HashMap<String, Layer>>>);

impl ShareFocus {
    /// The page now shows `owner`'s share as `layer`.
    pub fn set(&self, owner: &str, layer: Layer) {
        let mut focus = self.0.lock().unwrap_or_else(|p| p.into_inner());
        focus.insert(owner.to_string(), layer);
    }

    /// How the page shows `owner`'s share; `Full` if it has not said.
    pub fn get(&self, owner: &str) -> Layer {
        let focus = self.0.lock().unwrap_or_else(|p| p.into_inner());
        focus.get(owner).copied().unwrap_or_default()
    }

    /// `owner`'s share ended or `owner` left: forget what the page said about it (the
    /// page says it again when the share comes back).
    pub fn forget(&self, owner: &str) {
        let mut focus = self.0.lock().unwrap_or_else(|p| p.into_inner());
        focus.remove(owner);
    }
}

/// Where decoded media from the other members lands. Must not block: it is called from
/// engine tasks, one per pair leg.
pub trait GroupMediaSink: Send + 'static {
    /// A decoded video frame of `peer_key`'s `track` (`Track::Screen` in group calls).
    /// Thumbnail-layer frames come through here too, at their own size.
    fn video(&mut self, peer_key: &str, track: Track, frame: video::Frame);
    /// `peer_key` stopped `track`, or its leg ended: the stream's tile comes down.
    fn video_off(&mut self, peer_key: &str, track: Track);
    /// 20 ms of `peer_key`'s share audio (48 kHz stereo, interleaved). Only a share this
    /// device receives at full quality carries its audio, so normally one member's — two
    /// while the stage changes hands. The shell plays the one on stage, at that owner's gain.
    fn screen_audio(&mut self, peer_key: &str, pcm: &[i16; SCREEN_AUDIO_SAMPLES]);
}

/// Everything the platform shell plugs into the group media engine: the 1:1 engine's
/// `MediaIo` without a camera (out of scope in group calls) and with a sink that names the
/// member every frame came from.
pub struct GroupMediaIo<A, S, SA, K>
where
    A: AudioIo,
    S: VideoSource,
    SA: ScreenAudioSource,
    K: GroupMediaSink,
{
    /// The microphone and the speaker, mixed: one capture and one encode per tick for
    /// every leg, every member's voice into one playout.
    pub audio: A,
    /// Our own screen, encoded once for every member who receives it.
    pub screen: S,
    /// Our share's audio, encoded once.
    pub screen_audio: SA,
    pub sink: K,
    /// Hardware encoders where the platform has them; `None` = software only.
    pub encoders: Option<EncoderFactory>,
}

/// What the shell and the engine share for the whole call, read live by the engine.
#[derive(Clone)]
pub struct GroupMediaShared {
    /// The call's switches (`GroupCallCtl::media.toggles` in the shell): the microphone
    /// mute, our share and its audio, and the capture size the encoder asks for.
    pub toggles: MediaToggles,
    /// How loud this device plays each member's voice.
    pub gains: PeerGains,
    /// What each member device advertised (`gshare1`): only a leg whose peer did may carry
    /// anything beyond v1 voice frames.
    pub caps: PeerCaps,
    /// How the page shows each member's share — the source of every `Want`.
    pub focus: ShareFocus,
}

/// Engine → shell, per member device. The first three are `GroupCallEvent`'s, unchanged in
/// meaning.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GroupMediaEvent {
    /// This member's leg is up and voice flows both ways.
    PeerConnected { peer_key: String },
    /// This member's leg ended (a leave, or a drop the pair's owner will re-offer). Its
    /// streams end with it: the engine also says `video_off` to the sink for each.
    PeerLeft { peer_key: String },
    /// The engine exited.
    Ended,
    /// `peer_key` proved `gshare1` on its leg with an authenticated control cell, though no
    /// offer of its said so (the shell learns it into [`PeerCaps`] as if one had).
    Capable { peer_key: String },
    /// `peer_key` announced (`on`) or withdrew one of its tracks (`TrackOn`/`TrackOff`,
    /// applied in control-sequence order). The shell binds a stream id on the first `on`.
    PeerTrack {
        peer_key: String,
        track: Track,
        on: bool,
    },
    /// What `peer_key` says it is sending us of `track`. `reduced`: the thumbnail layer
    /// although we asked for the full one — the sharer's link moved us down (degradation
    /// step 5); the page labels it.
    Serving {
        peer_key: String,
        track: Track,
        layer: Layer,
        reduced: bool,
    },
    /// Who receives our own share now, by member device: at full quality, as a thumbnail,
    /// and those our uplink holds on the thumbnail although they asked for full. Sent when
    /// our share starts and whenever one of the lists changes; empty when it stops.
    Viewers {
        full: Vec<String>,
        thumb: Vec<String>,
        limited: Vec<String>,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_page_that_says_nothing_gets_full_quality() {
        assert_eq!(Layer::default(), Layer::Full);
        let focus = ShareFocus::default();
        assert_eq!(focus.get("bob"), Layer::Full);
        focus.set("bob", Layer::Thumb);
        let engine = focus.clone();
        assert_eq!(engine.get("bob"), Layer::Thumb, "shared with the engine");
        assert_eq!(engine.get("carol"), Layer::Full);
        focus.forget("bob");
        assert_eq!(engine.get("bob"), Layer::Full);
    }
}
