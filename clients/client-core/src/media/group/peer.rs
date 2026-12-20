//! A pair leg's received video, on the 1:1 decode task.
//!
//! `media::decode::run` is the 1:1 call's decode task, moved out of `run_media_call`
//! unchanged: it opens one peer's camera and screen cells, decodes them on a codec thread
//! of its own, paces what it shows and hands it to a [`MediaSink`]. A group call runs one
//! per leg that carries video, with a [`PeerSink`] that names the member every frame came
//! from — the group's [`GroupMediaSink`] is one for the whole call.

use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, Mutex};

use tokio::sync::mpsc::{unbounded_channel, UnboundedSender};
use tokio::task::JoinHandle;

use super::super::decode::{self, DecodeMsg};
use super::super::{video, MediaSink, Track, TrackOpen, SCREEN_AUDIO_SAMPLES};
use super::leg::LegIn;
use crate::groupshare::api::GroupMediaSink;

/// The call's sink, shared by every leg's decode task and the session loop.
pub(crate) type SharedSink = Arc<Mutex<dyn GroupMediaSink>>;

/// One member's media into the call's sink.
pub(super) struct PeerSink {
    peer_key: String,
    sink: SharedSink,
}

impl MediaSink for PeerSink {
    fn video(&mut self, track: Track, frame: video::Frame) {
        if let Ok(mut s) = self.sink.lock() {
            s.video(&self.peer_key, track, frame);
        }
    }

    fn video_off(&mut self, track: Track) {
        if let Ok(mut s) = self.sink.lock() {
            s.video_off(&self.peer_key, track);
        }
    }

    fn screen_audio(&mut self, pcm: &[i16; SCREEN_AUDIO_SAMPLES]) {
        if let Ok(mut s) = self.sink.lock() {
            s.screen_audio(&self.peer_key, pcm);
        }
    }
}

/// A leg's decode task and what feeds it.
pub(super) struct Decoding {
    pub(super) tx: UnboundedSender<DecodeMsg>,
    /// Bytes of cells queued for it (`decode::DECODE_BACKLOG_MAX` reads it), and what a
    /// report says of this end's decoder.
    pub(super) queued: Arc<AtomicUsize>,
    tasks: [JoinHandle<()>; 3],
}

impl Decoding {
    /// Start one for leg `leg` (whose events go back on `back`), opening with `opens`
    /// (the peer's camera and screen tracks).
    pub(super) fn start(
        leg: u64,
        peer_key: &str,
        sink: &SharedSink,
        opens: (TrackOpen, TrackOpen),
        back: &UnboundedSender<(u64, LegIn)>,
    ) -> Decoding {
        let (tx, rx) = unbounded_channel::<DecodeMsg>();
        let (ack_tx, mut ack_rx) = unbounded_channel::<decode::Opened>();
        let (kf_tx, mut kf_rx) = unbounded_channel::<Track>();
        let queued = Arc::new(AtomicUsize::new(0));
        let peer = Arc::new(Mutex::new(PeerSink {
            peer_key: peer_key.to_string(),
            sink: sink.clone(),
        }));
        let task = tokio::spawn(decode::run(
            rx,
            queued.clone(),
            opens.0,
            opens.1,
            peer,
            ack_tx,
            kf_tx,
        ));
        // What it opens and when it lost its place, tagged with the leg, into the
        // session loop: the same two channels the 1:1 socket loop reads.
        let acks = {
            let back = back.clone();
            tokio::spawn(async move {
                while let Some(opened) = ack_rx.recv().await {
                    if back.send((leg, LegIn::Opened(opened))).is_err() {
                        break;
                    }
                }
            })
        };
        let keys = {
            let back = back.clone();
            tokio::spawn(async move {
                while let Some(track) = kf_rx.recv().await {
                    if back.send((leg, LegIn::KeyReq(track))).is_err() {
                        break;
                    }
                }
            })
        };
        Decoding {
            tx,
            queued,
            tasks: [task, acks, keys],
        }
    }
}

impl Drop for Decoding {
    fn drop(&mut self) {
        // The decode task ends by itself once `tx` is gone; the leg is over, so nothing
        // it still holds is worth waiting for.
        for task in &self.tasks {
            task.abort();
        }
    }
}
