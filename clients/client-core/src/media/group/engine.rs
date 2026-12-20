//! The group media engine: voice among every member, as `groupcall::run_group_call` has it,
//! and screen shares both ways (`run_group_media`).
//!
//! One session loop, as the voice-only engine's: legs arrive on `legs` (members join
//! mid-call; the channel closing does not end the call, only `stop` does), each leg's socket
//! is read by a pump task of its own into this loop, and a 20 ms tick captures and encodes
//! the microphone **once**, seals a copy per leg whose peer is in the room, sends our share's
//! sound to the viewers the Fan sends it to, mixes one frame from every leg's jitter queue
//! and plays it, and does each capable leg's control duties ([`super::leg`]). Biased, as the
//! 1:1 loop is: the tick is served the moment it is due, and inbound cells use what is left.
//!
//! Beside it, our share's encode task ([`super::share`]), told which legs can carry it; and
//! per leg that carries video, its reliable-send task (`media::send`, the 1:1 one) and its
//! decode task (`media::decode`, the 1:1 one, through [`super::peer::PeerSink`]).
//!
//! What a leg is: [`super::leg`] — and on a leg whose peer has not shown `gshare1`, exactly
//! `run_group_call`'s bytes.

use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};
use tokio::sync::watch;

use super::leg::{Ctx, Leg, LegIn, Peers};
use super::peer::SharedSink;
use super::share::{self, LinkMsg};
use super::voice;
use crate::call::{codec, AudioIo, VoicePacer, OPUS_BITRATE, SAMPLES_PER_FRAME, SAMPLE_RATE};
use crate::groupcall::GroupLeg;
use crate::groupshare::api::{GroupMediaEvent, GroupMediaIo, GroupMediaShared, GroupMediaSink};
use crate::media::{
    ScreenAudioSource, VideoSource, PEER_SILENCE_DROP, SCREEN_AUDIO_BITRATE, SCREEN_AUDIO_SAMPLES,
};
use crate::{ClientError, Result};

/// The engine for one call, until `stop`. See the module docs.
pub(crate) async fn run<A, S, SA, K>(
    mut legs_rx: UnboundedReceiver<GroupLeg>,
    io: GroupMediaIo<A, S, SA, K>,
    shared: GroupMediaShared,
    mut stop: watch::Receiver<bool>,
    events: UnboundedSender<GroupMediaEvent>,
) -> Result<()>
where
    A: AudioIo,
    S: VideoSource,
    SA: ScreenAudioSource,
    K: GroupMediaSink,
{
    let GroupMediaIo {
        audio,
        screen,
        screen_audio,
        sink,
        encoders,
    } = io;
    let sink: SharedSink = Arc::new(Mutex::new(sink));
    let (back_tx, mut back_rx) = unbounded_channel::<(u64, LegIn)>();
    let (links, links_rx) = unbounded_channel::<LinkMsg>();
    let encode = tokio::spawn(share::run(
        screen,
        encoders,
        shared.toggles.clone(),
        links_rx,
        stop.clone(),
        events.clone(),
    ));
    let mut session = Session {
        voice_enc: codec::Encoder::voip_mono_cbr(SAMPLE_RATE, OPUS_BITRATE)
            .map_err(ClientError::Crypto)?,
        sound_enc: None,
        audio,
        screen_audio,
        legs: HashMap::new(),
        peers: Peers::default(),
        next_leg: 0,
        shared,
        events,
        sink,
        links,
        back: back_tx,
        reading_mic: false,
    };
    // Absolute-deadline send clock, as in 1:1 and `run_group_call`: one slipped cadence
    // chops every leg of the mesh at once (see `call::VoicePacer`).
    let mut pacer = VoicePacer::new();
    let mut legs_open = true;
    let mut buffers = Buffers::new();
    let result = loop {
        tokio::select! {
            biased;

            _ = stop.changed() => break Ok(()),

            slot = pacer.tick() => {
                if let Err(e) = session.tick(slot.resync, &mut buffers) {
                    break Err(e);
                }
            }

            leg = legs_rx.recv(), if legs_open => match leg {
                Some(leg) => {
                    if let Err(e) = session.intake(leg) {
                        break Err(e);
                    }
                }
                None => legs_open = false, // the shell dropped the sender; the call runs on
            },

            Some((id, msg)) = back_rx.recv() => session.inbound(id, msg),
        }
    };
    encode.abort();
    // Dropping the legs closes every socket and ends every leg's tasks; keys zeroize on
    // drop.
    session.close();
    let _ = session.events.send(GroupMediaEvent::Ended);
    result
}

struct Session<A: AudioIo, SA: ScreenAudioSource> {
    voice_enc: codec::Encoder,
    /// Our share's sound, encoded once for every viewer it goes to (opened at its first
    /// frame).
    sound_enc: Option<codec::Encoder>,
    audio: A,
    screen_audio: SA,
    legs: HashMap<u64, Leg>,
    peers: Peers,
    next_leg: u64,
    shared: GroupMediaShared,
    events: UnboundedSender<GroupMediaEvent>,
    sink: SharedSink,
    links: UnboundedSender<LinkMsg>,
    back: UnboundedSender<(u64, LegIn)>,
    /// The last tick read the microphone (someone was in the room to send to, and we were
    /// not muted).
    reading_mic: bool,
}

/// The session's own buffers for one tick.
struct Buffers {
    capture: [i16; SAMPLES_PER_FRAME],
    opus: [u8; crate::call::PADDED_PLAINTEXT],
    playout: [i16; SAMPLES_PER_FRAME],
    sound: [i16; SCREEN_AUDIO_SAMPLES],
}

impl Buffers {
    fn new() -> Box<Buffers> {
        Box::new(Buffers {
            capture: [0; SAMPLES_PER_FRAME],
            opus: [0; crate::call::PADDED_PLAINTEXT],
            playout: [0; SAMPLES_PER_FRAME],
            sound: [0; SCREEN_AUDIO_SAMPLES],
        })
    }
}

impl<A: AudioIo, SA: ScreenAudioSource> Session<A, SA> {
    /// Split into the legs and what their handlers share.
    fn parts(&mut self) -> (&mut HashMap<u64, Leg>, Ctx<'_>) {
        (
            &mut self.legs,
            Ctx {
                shared: &self.shared,
                events: &self.events,
                sink: &self.sink,
                links: &self.links,
                back: &self.back,
                peers: &mut self.peers,
            },
        )
    }

    /// A leg handed over by the shell.
    fn intake(&mut self, leg: GroupLeg) -> Result<()> {
        // A newer room for a peer this engine already has a leg to: the pair is moving (the
        // shell moves a pair only while its peer has never been heard on the current room).
        // The old leg goes, its socket with it, and no `PeerLeft`: the pair is not gone, it
        // moved. A leg the peer has been heard on stays, and the newcomer is dropped
        // (`run_group_call`'s rule).
        if let Some((&old, current)) = self.legs.iter().find(|(_, l)| l.peer_key == leg.peer_key) {
            if current.voice.heard_at.is_some() {
                return Ok(());
            }
            let old = self.legs.remove(&old).expect("found above");
            let (_, mut cx) = self.parts();
            old.end(&mut cx);
        }
        let fan_id = self.peers.fan_id(&leg.peer_key);
        self.peers.restarted(&leg.peer_key);
        let id = self.next_leg;
        self.next_leg += 1;
        let leg = Leg::new(leg, id, fan_id, &self.back, &self.shared.toggles)?;
        self.legs.insert(id, leg);
        Ok(())
    }

    /// Something from a leg's socket or decode task.
    fn inbound(&mut self, id: u64, msg: LegIn) {
        let (legs, mut cx) = self.parts();
        let Some(leg) = legs.get_mut(&id) else {
            return; // a leg already let go
        };
        match msg {
            LegIn::Wire(ev) => {
                if !leg.wire(ev, &mut cx) {
                    let leg = legs.remove(&id).expect("found above");
                    let _ = cx.events.send(GroupMediaEvent::PeerLeft {
                        peer_key: leg.peer_key.clone(),
                    });
                    leg.end(&mut cx);
                }
            }
            LegIn::Opened(opened) => leg.opened(opened),
            LegIn::KeyReq(track) => leg.key_req(track),
        }
    }

    /// The 20 ms tick.
    fn tick(&mut self, resync: bool, b: &mut Buffers) -> Result<()> {
        // Tiles whose `video_off` found the sink busy (`leg::Ctx::video_off`).
        self.peers.deliver_offs(&self.sink);
        // ── Legs whose path died silently: gone, as if the relay had said so (the shell's
        //    pair owner re-offers a fresh room for a leg that drops). ──
        let silent: Vec<u64> = self
            .legs
            .iter()
            .filter(|(_, l)| {
                l.voice
                    .heard_at
                    .is_some_and(|at| at.elapsed() >= PEER_SILENCE_DROP)
            })
            .map(|(id, _)| *id)
            .collect();
        for id in silent {
            let (legs, mut cx) = self.parts();
            if let Some(leg) = legs.remove(&id) {
                // Said here because the leg's socket cannot: it is let go open.
                crate::media::note_process_wide(format!(
                    "group leg to {} let go: nothing heard from the peer for {} s",
                    leg.peer_key.get(..8).unwrap_or(&leg.peer_key),
                    PEER_SILENCE_DROP.as_secs()
                ));
                let _ = cx.events.send(GroupMediaEvent::PeerLeft {
                    peer_key: leg.peer_key.clone(),
                });
                leg.end(&mut cx);
            }
        }
        // ── Capture → encode once → seal per leg whose peer is in the room. ──
        let here = self.legs.values().any(|l| l.peer_here);
        let muted = self.shared.toggles.muted.load(Ordering::Relaxed);
        let reading = here && !muted;
        let was_reading = std::mem::replace(&mut self.reading_mic, reading);
        if here {
            if resync {
                for leg in self.legs.values() {
                    leg.voice_restarted();
                }
            }
            // Queued from before the gap the resync just closed, or from while the
            // microphone was not read — nobody here to send to (the ring before the first
            // answer; every leg of ours dropped), or muted (the shell's capture runs on):
            // latency, not audio. The 1:1 loop does not tick until its peer is here, so its
            // pacer resyncs and drops it; this loop ticks throughout (it mixes), and without
            // this the microphone's full ring (120 ms on desktop) rode every frame of the
            // starter's voice — and of anyone who had muted — for the rest of the call
            // (seen on real app instances, 2026-12-12).
            if resync || (reading && !was_reading) {
                self.audio.drop_stale_capture();
            }
            if muted || !self.audio.read_frame(&mut b.capture) {
                b.capture = [0; SAMPLES_PER_FRAME];
            }
            let n = self
                .voice_enc
                .encode(&b.capture, &mut b.opus)
                .map_err(ClientError::Crypto)?;
            for leg in self.legs.values_mut().filter(|l| l.peer_here) {
                leg.send_voice(&b.opus[..n])?;
            }
        }
        // ── Our share's sound: encoded once, to each viewer told it is on. ──
        if self.legs.values().any(|l| l.peer_here && l.sounding()) {
            if !self.screen_audio.read_frame(&mut b.sound) {
                b.sound = [0; SCREEN_AUDIO_SAMPLES];
            }
            if self.sound_enc.is_none() {
                self.sound_enc = Some(
                    codec::Encoder::audio_stereo_cbr(SAMPLE_RATE, SCREEN_AUDIO_BITRATE)
                        .map_err(ClientError::Crypto)?,
                );
            }
            let enc = self.sound_enc.as_mut().expect("opened above");
            let n = enc
                .encode(&b.sound, &mut b.opus)
                .map_err(ClientError::Crypto)?;
            for leg in self
                .legs
                .values_mut()
                .filter(|l| l.peer_here && l.sounding())
            {
                leg.send_sound(&b.opus[..n])?;
            }
        }
        // ── Mix one playout frame per leg with buffered audio. ──
        let legs = self
            .legs
            .values_mut()
            .map(|l| (l.peer_key.as_str(), &mut l.voice));
        if voice::mix(legs, &self.shared.gains, &mut b.playout) {
            self.audio.write_frame(&b.playout);
        }
        // ── Each capable leg's control. ──
        let (legs, mut cx) = self.parts();
        for leg in legs.values_mut().filter(|l| l.peer_here) {
            leg.duties(&mut cx);
        }
        Ok(())
    }

    /// The call is over here: every leg let go (no `PeerLeft`, as `run_group_call`).
    fn close(&mut self) {
        let ids: Vec<u64> = self.legs.keys().copied().collect();
        for id in ids {
            let (legs, mut cx) = self.parts();
            if let Some(leg) = legs.remove(&id) {
                leg.end(&mut cx);
            }
        }
        self.peers.deliver_offs_now(&self.sink);
    }
}
