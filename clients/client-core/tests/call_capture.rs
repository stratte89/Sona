//! The microphone's ring and a 1:1 call's voice.
//!
//! The shell's capture ring (desktop: 6 frames, the oldest dropped; `drop_stale_capture`
//! keeps 2 — `clients/desktop/src-tauri/src/audio/mod.rs`) fills whenever the engine does not
//! read it, and an engine that then reads one frame a tick reads it full for good: that end's
//! voice reaches the other a ring late (120 ms on desktop) for the rest of the call. The group
//! engine was caught at it on real app instances (`group_share/capture.rs`); these are the
//! three moments a 1:1 call can do the same:
//!
//! * the caller, alone in its room while it rings: its engine does not tick until the callee
//!   is there, finds its schedule far behind on the first tick and resyncs, which trims;
//! * the callee, whose microphone opened as it answered while its room join took longer than
//!   the ring holds (any real network; on a WebSocket fallback, always);
//! * an end that mutes and unmutes: a muted tick sends silence and reads nothing, while the
//!   shell's capture runs on (it knows nothing of mute) and fills the ring.
//!
//! Each end clicks once a second. One end's voice is a microphone that keeps time
//! ([`Voice::real_mic`]): frames are made on the clock into a ring, the click in the frame made
//! at the top of each second, so a click's lateness at the far ear includes what waited in the
//! ring. The other end's voice is made when the engine asks for it (nothing can wait in it):
//! the reference, the same call's other direction.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use client_core::call::{AudioIo, CallMedia, CallTicket, SAMPLES_PER_FRAME};
use client_core::media::{
    run_media_call, video, MediaIo, MediaSink, MediaToggles, NoScreenAudio, NoVideo, Track,
    SCREEN_AUDIO_SAMPLES,
};

mod common;
#[path = "liveness/harness.rs"]
mod harness;
#[path = "group_share/riglock.rs"]
mod riglock;
use harness::{Path, Relay, Via};

/// The desktop shell's capture ring and the cushion `drop_stale_capture` keeps
/// (`CAPTURE_RING_FRAMES`, `CAPTURE_CUSHION`).
const MIC_RING: usize = 6;
const MIC_CUSHION: usize = 2;

/// A frame of 1 kHz, loud: the click.
fn click() -> [i16; SAMPLES_PER_FRAME] {
    std::array::from_fn(|i| {
        ((i as f32 * 2.0 * std::f32::consts::PI * 1000.0 / 48_000.0).sin() * 20_000.0) as i16
    })
}

/// One end's microphone and ear.
struct Voice {
    epoch: Instant,
    /// A microphone that keeps time, or `None`: a voice made when the engine asks.
    mic: Option<MicRing>,
    /// (A voice made when asked) the second the last click was for.
    clicked: u64,
    /// This end's ear: `(ms heard, ms past the top of its second)`, one per click.
    heard: Arc<Mutex<Vec<(u32, u32)>>>,
    loud: bool,
}

/// Frames made on the clock whether or not anyone reads them, as a sound card's callback
/// fills the shell's capture ring.
struct MicRing {
    frames: VecDeque<[i16; SAMPLES_PER_FRAME]>,
    /// The next frame's number (frames since the epoch).
    made: u64,
}

impl Voice {
    fn on_demand(epoch: Instant) -> Voice {
        Voice {
            epoch,
            mic: None,
            clicked: epoch.elapsed().as_secs(),
            heard: Arc::default(),
            loud: false,
        }
    }

    /// A microphone opened now.
    fn real_mic(epoch: Instant) -> Voice {
        Voice {
            mic: Some(MicRing {
                frames: VecDeque::new(),
                made: epoch.elapsed().as_millis() as u64 / 20,
            }),
            ..Voice::on_demand(epoch)
        }
    }

    /// Make every frame whose 20 ms have passed (a real microphone's are ready at the end of
    /// their 20 ms).
    fn fill(&mut self) {
        let due = self.epoch.elapsed().as_millis() as u64 / 20;
        let Some(mic) = self.mic.as_mut() else {
            return;
        };
        while mic.made < due {
            mic.frames.push_back(if mic.made % 50 == 0 {
                click()
            } else {
                [0; SAMPLES_PER_FRAME]
            });
            if mic.frames.len() > MIC_RING {
                mic.frames.pop_front();
            }
            mic.made += 1;
        }
    }
}

impl AudioIo for Voice {
    fn read_frame(&mut self, buf: &mut [i16; SAMPLES_PER_FRAME]) -> bool {
        if self.mic.is_some() {
            self.fill();
            return match self.mic.as_mut().and_then(|m| m.frames.pop_front()) {
                Some(frame) => {
                    *buf = frame;
                    true
                }
                None => false,
            };
        }
        // In the first frame read after each second begins.
        let second = self.epoch.elapsed().as_secs();
        *buf = if second != std::mem::replace(&mut self.clicked, second) {
            click()
        } else {
            [0; SAMPLES_PER_FRAME]
        };
        true
    }

    fn write_frame(&mut self, frame: &[i16; SAMPLES_PER_FRAME]) {
        let energy: i64 = frame.iter().map(|s| (*s as i64).abs()).sum::<i64>() / 960;
        let loud = energy > 2_000;
        // Rising edges only: one entry per click.
        if loud && !self.loud {
            let ms = self.epoch.elapsed().as_millis() as u32;
            self.heard.lock().unwrap().push((ms, ms % 1000));
        }
        self.loud = loud;
    }

    fn drop_stale_capture(&mut self) {
        self.fill();
        if let Some(mic) = self.mic.as_mut() {
            while mic.frames.len() > MIC_CUSHION {
                mic.frames.pop_front();
            }
        }
    }
}

struct NullSink;
impl MediaSink for NullSink {
    fn video(&mut self, _t: Track, _f: video::Frame) {}
    fn video_off(&mut self, _t: Track) {}
    fn screen_audio(&mut self, _p: &[i16; SCREEN_AUDIO_SAMPLES]) {}
}

/// One end's media session.
struct End {
    toggles: MediaToggles,
    /// What this end heard of the other's clicks.
    heard: Arc<Mutex<Vec<(u32, u32)>>>,
    stop: tokio::sync::watch::Sender<bool>,
    task: tokio::task::JoinHandle<client_core::Result<()>>,
}

impl End {
    fn start(media: CallMedia, key: &str, caller: bool, voice: Voice) -> End {
        let (stop, stop_rx) = tokio::sync::watch::channel(false);
        let (ev_tx, ev_rx) = tokio::sync::mpsc::unbounded_channel();
        let toggles = MediaToggles::default();
        let heard = voice.heard.clone();
        let (key, tg) = (key.to_string(), toggles.clone());
        let task = tokio::spawn(async move {
            let _events = ev_rx;
            let io = MediaIo {
                audio: voice,
                camera: NoVideo,
                screen: NoVideo,
                screen_audio: NoScreenAudio,
                encoders: None,
                sink: NullSink,
            };
            run_media_call(
                media,
                &key,
                caller,
                Arc::new(AtomicBool::new(true)),
                io,
                stop_rx,
                tg,
                ev_tx,
            )
            .await
        });
        End {
            toggles,
            heard,
            stop,
            task,
        }
    }

    async fn hang_up(self) {
        let _ = self.stop.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(5), self.task).await;
    }
}

/// Median lateness (ms past the top of the second) of the clicks an ear heard between two
/// moments of the call.
fn lateness(heard: &Mutex<Vec<(u32, u32)>>, from_ms: u32, to_ms: u32) -> u32 {
    let mut late: Vec<u32> = heard
        .lock()
        .unwrap()
        .iter()
        .filter(|(at, _)| (from_ms..to_ms).contains(at))
        .map(|(_, late)| *late)
        .collect();
    late.sort_unstable();
    assert!(late.len() >= 3, "only {} clicks heard", late.len());
    late[late.len() / 2]
}

async fn until(epoch: Instant, ms: u64) {
    tokio::time::sleep_until((epoch + Duration::from_millis(ms)).into()).await;
}

/// How much later than the reference a microphone's voice may arrive: the cushion the ring
/// keeps (two frames) and a little — not the ring (six).
const ALLOWED: u32 = 70;

/// The callee answers 1.5 s into the ring: its microphone opens, and its room join takes
/// 400 ms — longer than the ring holds — before its session starts with the caller already in
/// the room.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_callee_whose_join_outlasted_the_microphone_ring_is_not_a_ring_late() {
    let _rig = riglock::take("call_capture callee").await;
    let relay = Relay::start().await;
    let ticket = CallTicket::mint();
    let epoch = Instant::now();
    let caller = End::start(
        relay.join(&ticket.call_id, Via::Quic, &Path::new()).await,
        &ticket.key_b64,
        true,
        Voice::on_demand(epoch),
    );
    until(epoch, 1_500).await;
    let mic = Voice::real_mic(epoch);
    tokio::time::sleep(Duration::from_millis(400)).await;
    let callee = End::start(
        relay.join(&ticket.call_id, Via::Quic, &Path::new()).await,
        &ticket.key_b64,
        false,
        mic,
    );
    until(epoch, 10_000).await;
    let (late, reference) = (
        lateness(&caller.heard, 4_000, 10_000),
        lateness(&callee.heard, 4_000, 10_000),
    );
    eprintln!("the callee's voice: {late} ms; the caller's (the reference): {reference} ms");
    caller.hang_up().await;
    callee.hang_up().await;
    assert!(
        late <= reference + ALLOWED,
        "the callee's voice is {late} ms late, the reference's {reference} ms"
    );
}

/// The caller rings for 2 s alone in its room, its microphone open (the shell opens it as the
/// call is placed); the callee joins then.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_caller_alone_in_its_room_while_it_rang_is_not_a_ring_late() {
    let _rig = riglock::take("call_capture caller").await;
    let relay = Relay::start().await;
    let ticket = CallTicket::mint();
    let epoch = Instant::now();
    let caller = End::start(
        relay.join(&ticket.call_id, Via::Quic, &Path::new()).await,
        &ticket.key_b64,
        true,
        Voice::real_mic(epoch),
    );
    until(epoch, 2_000).await;
    let callee = End::start(
        relay.join(&ticket.call_id, Via::Quic, &Path::new()).await,
        &ticket.key_b64,
        false,
        Voice::on_demand(epoch),
    );
    until(epoch, 10_000).await;
    let (late, reference) = (
        lateness(&callee.heard, 4_000, 10_000),
        lateness(&caller.heard, 4_000, 10_000),
    );
    eprintln!("the caller's voice: {late} ms; the callee's (the reference): {reference} ms");
    caller.hang_up().await;
    callee.hang_up().await;
    assert!(
        late <= reference + ALLOWED,
        "the caller's voice is {late} ms late, the reference's {reference} ms"
    );
}

/// The caller (a microphone that keeps time) mutes from 5 s to 7 s of a call that is up: after
/// the unmute its voice is as fresh as it was before the mute, not a ring later.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn voice_after_an_unmute_is_not_a_ring_late() {
    let _rig = riglock::take("call_capture unmute").await;
    let relay = Relay::start().await;
    let ticket = CallTicket::mint();
    let epoch = Instant::now();
    let caller = End::start(
        relay.join(&ticket.call_id, Via::Quic, &Path::new()).await,
        &ticket.key_b64,
        true,
        Voice::real_mic(epoch),
    );
    until(epoch, 500).await;
    let callee = End::start(
        relay.join(&ticket.call_id, Via::Quic, &Path::new()).await,
        &ticket.key_b64,
        false,
        Voice::on_demand(epoch),
    );
    until(epoch, 5_000).await;
    caller.toggles.muted.store(true, Ordering::Relaxed);
    until(epoch, 7_000).await;
    caller.toggles.muted.store(false, Ordering::Relaxed);
    until(epoch, 13_000).await;
    let before = lateness(&callee.heard, 2_000, 5_000);
    let (after, reference) = (
        lateness(&callee.heard, 8_000, 13_000),
        lateness(&caller.heard, 8_000, 13_000),
    );
    eprintln!(
        "the caller's voice: {before} ms before the mute, {after} ms after it; the callee's \
         (the reference): {reference} ms"
    );
    caller.hang_up().await;
    callee.hang_up().await;
    assert!(
        after <= reference + ALLOWED,
        "after the unmute the caller's voice is {after} ms late ({before} before the mute), the \
         reference's {reference} ms"
    );
}
