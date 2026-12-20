//! A capable leg's control: what arrives on the peer's control track, and what this end
//! says on its own every voice tick — the 1:1 socket loop's (track on/off edges, probes and
//! their answers, reports), and a group leg's own (`want` for the peer's share as our page
//! shows it, `serving` of ours as the Fan decides it).

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Instant;

use super::{Ctx, Leg, LinkHandle};
use crate::groupshare::api::GroupMediaEvent;
use crate::media::decode::DecodeMsg;
use crate::media::group::share::{Link, LinkMsg, LinkShared};
use crate::media::group::want::Asked;
use crate::media::send::{self, Outbound, Pacing, Released};
use crate::media::{
    peer_slot, uplink, ControlMsg, Track, PEER_OFF_GUARD, PEER_TRACK_TIMEOUT, PROBE_ANSWER_EVERY,
    PROBE_ATTEMPTS, REPORT_EVERY, REPORT_SPACING, VOICE_OVERDUE,
};

/// Frames a pair's send queue holds. The 1:1 queue's is 8: its one viewer gates the encoder,
/// which never lets more than `uplink::GATE` wait. A group viewer still opening is outside
/// the gate (the encoder runs at the counted viewers' rate) and is given two seconds of
/// frames to catch up before the Fan throws its copy away (`fan::BEHIND`); at 8, the queue
/// was full within 400 ms of a joiner's opening — its cold pacer still carrying the first
/// keyframe — and a full queue is an abandon, which failed every healthy joiner's opening
/// and moved it to thumbnails for a minute (smoke test, 3 and 10 Mb/s). Enough for two
/// seconds at thirty frames a second.
const LINK_QUEUE: usize = 64;

impl Leg {
    /// Every voice tick, while the peer is in the room.
    pub(in crate::media::group) fn duties(&mut self, cx: &mut Ctx) {
        // ── What the peer can do: its offers (read live, now and then) or its proof. ──
        if self.caps_in == 0 {
            self.caps_in = super::CAPS_EVERY;
            self.caps
                .offered(cx.shared.caps.group_share(&self.peer_key));
        }
        self.caps_in -= 1;
        let v2 = self.v2();
        if v2 && self.link.is_none() && !self.link_spent {
            self.start_link(cx);
        } else if !v2 && self.link.is_some() {
            // (No longer capable — a later offer of its device said otherwise. Rare: the
            // leg goes back to voice for good.)
            self.link = None;
            self.sent_on = [false; 3];
            let _ = cx.links.send(LinkMsg::Remove { leg: self.id });
        }
        let Some(shared) = self.link.as_ref().map(|l| l.shared.clone()) else {
            return; // a voice leg: nothing to say
        };
        let toggles = cx.toggles();
        let feedback_on = toggles.video_feedback.load(Ordering::Relaxed)
            && toggles.video_adaptive.load(Ordering::Relaxed);
        let now = Instant::now();
        // ── Our tracks, edge-triggered (camera: never, in a group call). The share's own
        //    sound only to a viewer the Fan sends it to. ──
        let sharing = toggles.screen_on.load(Ordering::Relaxed);
        let want = [
            false,
            sharing,
            sharing
                && toggles.screen_audio_on.load(Ordering::Relaxed)
                && shared.sound.load(Ordering::Relaxed),
        ];
        if feedback_on != self.steering_was {
            self.steering_was = feedback_on;
            if feedback_on && self.sent_on[1] {
                self.probe.left = PROBE_ATTEMPTS;
                self.probe.due = Some(now);
            } else if !feedback_on {
                self.probe.left = 0;
                self.probe.due = None;
            }
        }
        for (i, track) in [Track::Camera, Track::Screen, Track::ScreenAudio]
            .into_iter()
            .enumerate()
        {
            if want[i] == self.sent_on[i] {
                continue;
            }
            self.sent_on[i] = want[i];
            let msg = if want[i] {
                ControlMsg::TrackOn { track: track as u8 }
            } else {
                ControlMsg::TrackOff { track: track as u8 }
            };
            self.control(&msg);
            if track == Track::Screen {
                // A new share says what it serves afresh.
                self.served.restarted();
                if !want[i] {
                    // (And is opened on what is asked of it, not of the last one: a viewer
                    // that had the last on its stage was told `serving: full` at the next
                    // share's start, then thumbnail, then full — its page's focus starts
                    // again at our track-on, and asks the thumbnail first.)
                    if let Some(asked) = cx.peers.asked.get_mut(&self.peer_key) {
                        asked.share_over();
                    }
                }
                // Asked at every start of our share: the round trip in the answer is only
                // as fresh as the question.
                if want[i] && feedback_on {
                    self.probe.left = PROBE_ATTEMPTS;
                    self.probe.due = Some(now);
                }
            }
        }
        self.probes();
        self.report();
        // ── The peer's share, as our page shows it: `want`. ──
        let declared = self.peer_declared[peer_slot(Track::Screen)];
        if declared {
            let page = cx.shared.focus.get(&self.peer_key);
            let asked = cx
                .peers
                .focus
                .get_mut(&self.peer_key)
                .and_then(|f| f.poll(page, now));
            if let Some(layer) = asked {
                self.control(&ControlMsg::Want {
                    track: Track::Screen as u8,
                    layer,
                });
            }
        }
        // ── Ours, as the Fan serves it to the peer: `serving`. ──
        if sharing {
            if let Some((layer, reduced)) = shared.serving() {
                if let Some((layer, reduced)) = self.served.update(layer, reduced) {
                    self.control(&ControlMsg::Serving {
                        track: Track::Screen as u8,
                        layer,
                        reduced,
                    });
                }
            }
        }
        // ── A share of the peer's whose cells came without its `track_on`, and stopped:
        //    off. (A declared one ends with its `track_off`, or the leg.) ──
        let i = peer_slot(Track::Screen);
        let live = self.peer_declared[i]
            || self.peer_seen[i].is_some_and(|t| t.elapsed() < PEER_TRACK_TIMEOUT);
        if live != self.peer_on[i] {
            self.peer_on[i] = live;
            let _ = cx.events.send(GroupMediaEvent::PeerTrack {
                peer_key: self.peer_key.clone(),
                track: Track::Screen,
                on: live,
            });
            if !live {
                self.reset_screen(cx);
            }
        }
    }

    /// The leg can carry the share: its reliable-send task, and the encode task told.
    fn start_link(&mut self, cx: &mut Ctx) {
        let Some(seal) = self.keys.scr_seal.take() else {
            return;
        };
        self.link_spent = true;
        let pacing = Arc::new(Pacing::default());
        pacing.split.store(self.relay_media >= 3, Ordering::Relaxed);
        let (cells_tx, cells_rx) = tokio::sync::mpsc::channel::<Outbound>(LINK_QUEUE);
        let (ctrl_tx, ctrl_rx) = tokio::sync::mpsc::unbounded_channel();
        let (out_tx, out_rx) = tokio::sync::mpsc::unbounded_channel::<Released>();
        let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
        let task = tokio::spawn(send::run(
            self.cells.clone(),
            stop_rx,
            pacing.clone(),
            ctrl_rx,
            cells_rx,
            out_tx,
        ));
        let shared = Arc::new(LinkShared::default());
        let asked = cx
            .peers
            .asked
            .get(&self.peer_key)
            .map_or(Asked::new().layer(), Asked::layer);
        let link = Link::new(
            self.id,
            self.fan_id,
            self.peer_key.clone(),
            pacing,
            cells_tx,
            out_rx,
            self.feedback.clone(),
            seal,
            shared.clone(),
            asked,
        );
        let _ = cx.links.send(LinkMsg::Add(Box::new(link)));
        self.link = Some(LinkHandle {
            ctrl_tx,
            shared,
            _stop: stop_tx,
            task,
        });
    }

    /// Ask the peer whether it reports on our video, a second apart, and conclude it does
    /// not if nothing comes back (the 1:1 loop's); answer its own, spaced.
    fn probes(&mut self) {
        let now = Instant::now();
        if self.probe.due.is_some_and(|at| at <= now) {
            if self.probe.left == 0 {
                self.probe.due = None;
                if let Ok(mut fb) = self.feedback.lock() {
                    fb.unanswered = !fb.peer_reports;
                }
            } else {
                self.probe.left -= 1;
                self.probe.seq = self.probe.seq.wrapping_add(1);
                self.probe.sent = Some((self.probe.seq, now));
                self.probe.due = Some(now + std::time::Duration::from_secs(1));
                let n = self.probe.seq;
                self.control(&ControlMsg::Probe { n });
            }
        }
        if let Some(n) = self.probe.owed.filter(|_| {
            self.probe
                .answered
                .is_none_or(|at| at.elapsed() >= PROBE_ANSWER_EVERY)
        }) {
            self.probe.owed = None;
            self.probe.answered = Some(now);
            self.control(&ControlMsg::ProbeAck { n });
        }
    }

    /// Tell the peer what has arrived of its share and how its voice arrives, where due
    /// (the 1:1 loop's `report!`).
    pub(super) fn report(&mut self) {
        let now = Instant::now();
        let overdue = self
            .voice
            .at
            .is_some_and(|at| now.duration_since(at) >= VOICE_OVERDUE);
        let willing = self.peer_speaks_feedback && self.link.is_some();
        let mut sent = false;
        for (slot, track) in [Track::Camera, Track::Screen].into_iter().enumerate() {
            let live = self.peer_declared[slot]
                || self.peer_seen[slot]
                    .is_some_and(|at| at.elapsed() < std::time::Duration::from_secs(2));
            let due = self.reported_at[slot].is_none_or(|at| {
                let since = now.duration_since(at);
                since >= REPORT_EVERY || ((self.report_now || overdue) && since >= REPORT_SPACING)
            });
            if !(willing && live && due) {
                continue;
            }
            self.reported_at[slot] = Some(now);
            let age = |at: Instant| now.duration_since(at).as_millis().min(60_000) as u32;
            let msg = ControlMsg::VideoAck {
                track: track as u8,
                seq: self.opened[slot].map(|(seq, _)| seq),
                held_ms: self.opened[slot].map_or(0, |(_, at)| age(at)),
                voice: self.voice.heard,
                lo: self.voice.lo,
                gap_ms: self.voice.at.map_or(0, age),
                decode_queue: self
                    .dec
                    .as_ref()
                    .map_or(0, |d| d.queued.load(Ordering::Relaxed))
                    .min(64 << 20) as u32,
            };
            sent |= self.control(&msg);
        }
        if sent {
            self.voice.lo = None;
            self.report_now = false;
        }
    }

    /// The decode task opened a cell of the peer's video.
    pub(in crate::media::group) fn opened(
        &mut self,
        (track, seq, at, whole): crate::media::decode::Opened,
    ) {
        let slot = peer_slot(track);
        // (Not a straggler from a share the peer has just said is over.)
        if self.peer_off_at[slot].is_none_or(|off| off.elapsed() >= PEER_OFF_GUARD) {
            self.peer_seen[slot] = Some(at);
        }
        self.opened[slot] = Some((seq, at));
        if whole {
            self.report_now = true;
            self.report();
        }
    }

    /// Our decoder of the peer's video lost its place.
    pub(in crate::media::group) fn key_req(&mut self, track: Track) {
        self.control(&ControlMsg::KeyframeReq { track: track as u8 });
    }

    /// The peer's share is over here: its decoder reset and its tile down.
    fn reset_screen(&mut self, cx: &mut Ctx) {
        match self.dec.as_ref() {
            // (The decode task says `video_off` once what it holds is dropped.)
            Some(dec) => {
                let _ = dec.tx.send(DecodeMsg::Reset(Track::Screen));
            }
            None => cx.video_off(&self.peer_key),
        }
    }

    /// A control cell from the peer (any leg: one that opens proves the peer capable).
    pub(super) fn control_in(&mut self, wire: &[u8], cx: &mut Ctx) {
        // The cell's own sequence, read before opening and trusted only once it has.
        let cseq = wire
            .get(1..9)
            .and_then(|b| b.try_into().ok())
            .map(u64::from_be_bytes)
            .unwrap_or(0);
        let Ok(msg) = ControlMsg::open(&mut self.keys.ctl_open, wire) else {
            return;
        };
        if self.caps.proved() {
            let _ = cx.events.send(GroupMediaEvent::Capable {
                peer_key: self.peer_key.clone(),
            });
        }
        let feedback_on = cx.toggles().video_feedback.load(Ordering::Relaxed);
        let now = Instant::now();
        let slot3 = |track: u8| match Track::from_byte(track) {
            Some(Track::Camera) => Some(0),
            Some(Track::Screen) => Some(1),
            Some(Track::ScreenAudio) => Some(2),
            _ => None,
        };
        match msg {
            ControlMsg::TrackOn { track } | ControlMsg::TrackOff { track }
                if slot3(track).is_none_or(|s| !self.track_seq[s].take(cseq)) => {}
            ControlMsg::TrackOn { track } => match Track::from_byte(track) {
                Some(Track::ScreenAudio) => self.sa_waiting.clear(), // a new share's sound
                Some(Track::Screen) => {
                    let i = peer_slot(Track::Screen);
                    cx.peers.owes_no_off(&self.peer_key);
                    self.peer_declared[i] = true;
                    self.peer_off_at[i] = None;
                    self.peer_on[i] = true;
                    cx.peers.focus.entry(self.peer_key.clone()).or_default();
                    let _ = cx.events.send(GroupMediaEvent::PeerTrack {
                        peer_key: self.peer_key.clone(),
                        track: Track::Screen,
                        on: true,
                    });
                }
                _ => {}
            },
            ControlMsg::TrackOff { track } => match Track::from_byte(track) {
                Some(Track::ScreenAudio) => self.sa_waiting.clear(), // that share's sound is over
                Some(Track::Screen) => {
                    let i = peer_slot(Track::Screen);
                    let _ = cx.events.send(GroupMediaEvent::PeerTrack {
                        peer_key: self.peer_key.clone(),
                        track: Track::Screen,
                        on: false,
                    });
                    self.peer_declared[i] = false;
                    self.opened[i] = None;
                    self.peer_on[i] = false;
                    self.peer_seen[i] = None;
                    self.peer_off_at[i] = Some(now);
                    self.told.clear();
                    cx.peers.focus.remove(&self.peer_key);
                    self.reset_screen(cx);
                }
                _ => {}
            },
            ControlMsg::KeyframeReq { track } => {
                if Track::from_byte(track) == Some(Track::Screen) {
                    let _ = cx.links.send(LinkMsg::KeyReq {
                        fan_id: self.fan_id,
                    });
                }
            }
            ControlMsg::Probe { .. } if !feedback_on => {}
            ControlMsg::Probe { n } => {
                self.peer_speaks_feedback = true;
                if self
                    .probe
                    .answered
                    .is_none_or(|at| at.elapsed() >= PROBE_ANSWER_EVERY)
                {
                    self.probe.owed = None;
                    self.probe.answered = Some(now);
                    self.control(&ControlMsg::ProbeAck { n });
                } else {
                    self.probe.owed = Some(n);
                }
            }
            ControlMsg::ProbeAck { .. } | ControlMsg::VideoAck { .. } if !feedback_on => {}
            ControlMsg::ProbeAck { n } => {
                let rtt = self
                    .probe
                    .sent
                    .take_if(|(sent, _)| *sent == n)
                    .map(|(_, at)| at.elapsed())
                    .filter(|rtt| *rtt <= std::time::Duration::from_secs(2));
                self.probe.left = 0;
                self.probe.due = None;
                self.peer_speaks_feedback = true;
                if let Ok(mut fb) = self.feedback.lock() {
                    fb.peer_reports = true;
                    fb.unanswered = false;
                    if rtt.is_some() {
                        fb.rtt = rtt;
                    }
                }
            }
            ControlMsg::VideoAck {
                track,
                seq,
                held_ms,
                voice,
                lo,
                gap_ms,
                decode_queue,
            } => {
                if let Some(t @ (Track::Camera | Track::Screen)) = Track::from_byte(track) {
                    if let Ok(mut fb) = self.feedback.lock() {
                        // The encode task drains this every 10 ms; a peer cannot make it
                        // grow.
                        if fb.reports.len() < 16 {
                            fb.reports.push((
                                uplink::Report {
                                    slot: peer_slot(t),
                                    seq,
                                    held_ms,
                                    voice,
                                    lo,
                                    gap_ms,
                                    decode_queue,
                                },
                                now,
                            ));
                        }
                    }
                }
            }
            ControlMsg::Want { track, layer } => {
                if Track::from_byte(track) == Some(Track::Screen) {
                    let asked = cx.peers.asked.entry(self.peer_key.clone()).or_default();
                    if asked.apply(cseq, layer) {
                        let _ = cx.links.send(LinkMsg::Asked {
                            fan_id: self.fan_id,
                            layer,
                        });
                    }
                }
            }
            ControlMsg::Serving {
                track,
                layer,
                reduced,
            } => {
                if Track::from_byte(track) == Some(Track::Screen) {
                    if let Some((layer, reduced)) = self.told.apply(cseq, layer, reduced) {
                        let _ = cx.events.send(GroupMediaEvent::Serving {
                            peer_key: self.peer_key.clone(),
                            track: Track::Screen,
                            layer,
                            reduced,
                        });
                    }
                }
            }
        }
    }
}
