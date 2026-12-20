//! Where a group call's decoded media lands: each member's share on its own channel id
//! (3..=16, `call::group_streams`) through the same flow control and sizing as a 1:1
//! peer's, and the share sound of the member on the stage — only theirs — into the mixer at
//! that member's own level.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use client_core::groupshare::api::GroupMediaSink;
use client_core::media::{video, Track, SCREEN_AUDIO_SAMPLES};

use super::UiChannel;
use crate::call::group_stage::GroupStage;

/// The group media engine's sink in the shell. See the module doc.
pub(crate) struct GroupShellSink {
    ui: UiChannel,
    /// Into the playout mixer (summed with the members' voices).
    aux: crate::audio::AuxSink,
    stage: GroupStage,
    /// The call's member device → username map (`GroupCallCtl::connected`): share volumes
    /// are the page's, by name.
    connected: Arc<Mutex<HashMap<String, String>>>,
    /// Where the level of the share sound let through goes: the mixer's
    /// (`audio::set_group_share_gain`); a test's own elsewhere.
    level: fn(Option<u32>),
}

impl GroupShellSink {
    pub(crate) fn new(
        ui: UiChannel,
        aux: crate::audio::AuxSink,
        stage: GroupStage,
        connected: Arc<Mutex<HashMap<String, String>>>,
        level: fn(Option<u32>),
    ) -> GroupShellSink {
        GroupShellSink {
            ui,
            aux,
            stage,
            connected,
            level,
        }
    }
}

impl GroupMediaSink for GroupShellSink {
    fn video(&mut self, peer_key: &str, track: Track, frame: video::Frame) {
        // A frame for a stream not announced yet is bound here (the page holds it until the
        // announcement); one from a member who has left, or of anything but a share, goes
        // nowhere.
        if let Some(id) = self.stage.frame_id(peer_key, track) {
            super::peer_frame(&self.ui, id, frame);
        }
    }

    fn video_off(&mut self, peer_key: &str, track: Track) {
        if let Some(id) = self.stage.get(peer_key, track) {
            super::stream_off(&self.ui, id);
        }
    }

    fn screen_audio(&mut self, peer_key: &str, pcm: &[i16; SCREEN_AUDIO_SAMPLES]) {
        let username = self
            .connected
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(peer_key)
            .cloned();
        if let Some(level) = self.stage.audible(peer_key, username.as_deref()) {
            (self.level)(Some(level));
            self.aux.push(*pcm); // mixer full → the oldest frame goes, not this one
        }
    }
}
