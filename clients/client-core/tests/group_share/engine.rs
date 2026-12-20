//! The group media engine (`run_group_media`) as a mesh member: the seam `mesh.rs`'s module
//! doc sketches. One [`GroupMedia`] may serve every member of a call; each member's page
//! focus is its own [`ShareFocus`] ([`GroupMedia::focus`]), moved by a test with an
//! [`super::mesh::Action::Call`].

// Parts of it serve only some of the tests.
#![allow(dead_code)]

use std::sync::Arc;

use client_core::groupshare::api::{
    GroupMediaEvent, GroupMediaIo, GroupMediaShared, GroupMediaSink, Layer, ShareFocus,
};
use client_core::groupshare::run::run_group_media;
use client_core::groupshare::{PeerCaps, GROUP_SHARE_CAP};
use client_core::media::{video, EncoderFactory, NoScreenAudio, Track, SCREEN_AUDIO_SAMPLES};
use tokio::sync::mpsc::unbounded_channel;

use super::mesh::{Engine, EngineFuture, MemberEvent, MemberRun};
use super::video::FrameLog;
use super::voice::MAX_MEMBERS;

impl GroupMediaSink for FrameLog {
    fn video(&mut self, peer_key: &str, track: Track, frame: video::Frame) {
        FrameLog::video(self, peer_key, track, frame);
    }

    fn video_off(&mut self, peer_key: &str, track: Track) {
        FrameLog::video_off(self, peer_key, track);
    }

    fn screen_audio(&mut self, peer_key: &str, _pcm: &[i16; SCREEN_AUDIO_SAMPLES]) {
        FrameLog::screen_audio(self, peer_key);
    }
}

/// The group media engine, for any member of a call.
pub struct GroupMedia {
    /// Member `i`'s page: how it shows each sharer's share (`Full` unless a test says).
    pub focus: Vec<ShareFocus>,
    /// Members whose shell never learnt anyone's caps from an offer (a join that raced its
    /// offers): only a peer's control cells can show it capable (`Capable`).
    pub deaf: Vec<usize>,
    /// The encoders every member's share is made with, as a shell's hardware ones are
    /// handed in (`None`: the software encoder).
    pub encoders: Option<EncoderFactory>,
}

impl GroupMedia {
    pub fn new() -> Arc<GroupMedia> {
        Arc::new(GroupMedia {
            focus: (0..MAX_MEMBERS).map(|_| ShareFocus::default()).collect(),
            deaf: Vec::new(),
            encoders: None,
        })
    }

    /// As [`GroupMedia::new`], with `deaf` members learning no caps from offers.
    pub fn deaf(deaf: Vec<usize>) -> Arc<GroupMedia> {
        Arc::new(GroupMedia {
            focus: (0..MAX_MEMBERS).map(|_| ShareFocus::default()).collect(),
            deaf,
            encoders: None,
        })
    }

    /// As [`GroupMedia::new`], every share made with `encoders`.
    pub fn with_encoders(encoders: EncoderFactory) -> Arc<GroupMedia> {
        Arc::new(GroupMedia {
            focus: (0..MAX_MEMBERS).map(|_| ShareFocus::default()).collect(),
            deaf: Vec::new(),
            encoders: Some(encoders),
        })
    }

    /// Member `viewer`'s page shows member `owner`'s share as `layer`.
    pub fn show(&self, viewer: usize, owner: usize, layer: Layer) {
        self.focus[viewer].set(&format!("m{owner}"), layer);
    }
}

impl Engine for GroupMedia {
    fn label(&self) -> &'static str {
        "gshare"
    }

    fn caps(&self) -> Vec<String> {
        vec![GROUP_SHARE_CAP.to_string()]
    }

    fn run(&self, m: MemberRun) -> EngineFuture {
        let focus = self.focus[m.index].clone();
        let deaf = self.deaf.contains(&m.index);
        let encoders = self.encoders.clone();
        Box::pin(async move {
            // What each peer's offer said, learnt before its leg is handed over (as the
            // shell learns it from the offer), and what a leg proves later (`Capable`).
            let caps = PeerCaps::default();
            let (leg_tx, leg_rx) = unbounded_channel();
            let mut legs = m.legs;
            let learn = caps.clone();
            tokio::spawn(async move {
                while let Some(l) = legs.recv().await {
                    if !deaf {
                        learn.learn(&l.leg.peer_key, &l.peer_caps);
                    }
                    if leg_tx.send(l.leg).is_err() {
                        break;
                    }
                }
            });
            let (ev_tx, mut ev_rx) = unbounded_channel();
            let events = m.events;
            let proved = caps.clone();
            tokio::spawn(async move {
                while let Some(e) = ev_rx.recv().await {
                    let e = match e {
                        GroupMediaEvent::PeerConnected { peer_key } => {
                            MemberEvent::Connected(peer_key)
                        }
                        GroupMediaEvent::PeerLeft { peer_key } => MemberEvent::Left(peer_key),
                        GroupMediaEvent::Ended => MemberEvent::Ended,
                        GroupMediaEvent::Capable { peer_key } => {
                            let mut known = proved.get(&peer_key).unwrap_or_default();
                            known.push(GROUP_SHARE_CAP.to_string());
                            proved.learn(&peer_key, &known);
                            MemberEvent::Note(format!("Capable {peer_key}"))
                        }
                        other => MemberEvent::Note(format!("{other:?}")),
                    };
                    let _ = events.send(e);
                }
            });
            run_group_media(
                leg_rx,
                GroupMediaIo {
                    audio: m.audio,
                    screen: m.screen,
                    screen_audio: NoScreenAudio,
                    sink: m.sink,
                    encoders,
                },
                GroupMediaShared {
                    toggles: m.toggles,
                    gains: m.gains,
                    caps,
                    focus,
                },
                m.stop,
                ev_tx,
            )
            .await
        })
    }
}
