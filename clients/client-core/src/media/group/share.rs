//! Our own share, encoded once for every member who receives it: the group engine's encode
//! task, steered by the Fan of `media::fan`.
//!
//! Every 10 ms, as the 1:1 encode task: what each pair's far end reported goes to that
//! pair's `Path`, and what its pacer let go; then, while we share, the Fan is ticked, a
//! pair whose copy fell behind is abandoned, each pacer is given its pair's pace and hold;
//! the full stream's encoder (`media::encode::pump`, the 1:1 encoder exactly) is pumped
//! through the Fan ([`fanout`]) — encoding only while some viewer is on the full stream —
//! and thumbnails go to whoever is due one ([`thumbs`]). What each viewer is served, and
//! whether the share's sound goes to it, is left for the session loop to say on the pair's
//! control track ([`LinkShared`]); who watches goes to the shell (`Viewers`).
//!
//! A pair is here only while its leg is up, its peer has shown `gshare1` and the relay
//! takes video ([`LinkMsg`]). The Fan exists only while we share to at least one such
//! pair; between shares each pair keeps its `Path` (what a link was learned to carry
//! outlives a share, as in a 1:1 call).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};
use tokio::sync::watch;

use super::thumb::ThumbMaker;
use crate::groupshare::api::GroupMediaEvent;
use crate::media::encode::{self, Leg};
use crate::media::fan::{Fan, Rules};
use crate::media::offload::Offload;
use crate::media::uplink::{Path, SCREEN};
use crate::media::{
    peer_slot, video, EncoderFactory, MediaToggles, Track, VideoSource, VideoStats,
};

mod account;
mod changes;
mod fanout;
pub(super) mod link;
mod thumbs;

use fanout::{FanEmit, FanSteer, Spread};
pub(super) use link::{Link, LinkMsg, LinkShared};

/// What a viewer's transport may hold of its copy unsent, as time at its pace
/// (`send::Pacing::unsent_ms`): two cells (a cell is about 20 ms of the pace), so a link
/// that takes the pace never makes a cell wait. On one that suddenly takes a tenth of it, a
/// voice frame on that WebSocket leg has at most the bound and the rest of the cell being
/// written in front of it — three cells, 60 ms of the old pace (48 kB at the most) — instead
/// of everything the pacer let go before the first hold: it waits for the sink while that
/// cell goes in, then behind what the kernel holds. (The leg's reader never waits for the
/// sink.) Not while the viewer is opening: its pace is still climbing to the share's, it is
/// behind by construction, and a transport that refused it on an uplink the others fill
/// would read as a ceiling on its own link — its own-pace throw-aways (`Rules::own_pace`)
/// would count as failed openings.
const UNSENT_MS: u32 = 40;

/// Run until `stop`: see the module docs. `msgs` says which pairs can carry the share.
pub(super) async fn run<S: VideoSource>(
    screen: S,
    encoders: Option<EncoderFactory>,
    toggles: MediaToggles,
    mut msgs: UnboundedReceiver<LinkMsg>,
    mut stop: watch::Receiver<bool>,
    events: UnboundedSender<GroupMediaEvent>,
) {
    let mut share = Share::new(screen, encoders, toggles, events);
    let mut tick = tokio::time::interval(Duration::from_millis(10));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = stop.changed() => break,
            _ = tick.tick() => {}
        }
        share.step(&mut msgs).await;
    }
}

/// The software encoder wherever the platform has none, or its own declines a track — as
/// in a 1:1 call.
fn factory(encoders: Option<EncoderFactory>) -> EncoderFactory {
    let soft = |content| {
        video::Encoder::realtime(content)
            .ok()
            .map(|e| Box::new(e) as Box<dyn video::H264Encode>)
    };
    match encoders {
        Some(f) => Arc::new(move |content| f(content).or_else(|| soft(content))),
        None => Arc::new(soft),
    }
}

/// How long the Fan must have said the uplink starves before the log says so.
const STARVED_AFTER: Duration = Duration::from_secs(5);

/// Who receives our share, by member device key, as last told to the shell.
type Told = (Vec<String>, Vec<String>, Vec<String>);

struct Share<S: VideoSource> {
    toggles: MediaToggles,
    events: UnboundedSender<GroupMediaEvent>,
    /// The full stream's encoder: our screen, the governor, the capture ask.
    hleg: Leg<S>,
    codec: Offload,
    thumbs: Option<ThumbMaker>,
    links: Vec<Link>,
    fan: Option<Fan>,
    /// Our video was steered at the last look (see `MediaToggles::video_adaptive`).
    steering: bool,
    told: Option<Told>,
    /// Starved (`Fan::starved`) since then, and said so.
    starved_at: Option<Instant>,
    starved: bool,
    accounted: Instant,
    /// When the share began (what its account line times holds from).
    opened: Instant,
    spread: Spread,
    stats: VideoStats,
    /// The Fan's state at the last look, for a log line when it changes.
    changes: changes::Changes,
}

impl<S: VideoSource> Share<S> {
    fn new(
        screen: S,
        encoders: Option<EncoderFactory>,
        toggles: MediaToggles,
        events: UnboundedSender<GroupMediaEvent>,
    ) -> Share<S> {
        let hleg = Leg::new(
            screen,
            video::Content::Screen,
            peer_slot(Track::Screen),
            toggles.screen_on.clone(),
            // (Keyframes are the Fan's to force: `Fan::take_key`.)
            Arc::new(AtomicBool::new(false)),
            factory(encoders),
            Some(toggles.screen_width.clone()),
            Duration::from_secs_f32(1.0 / video::SCREEN_MAX_FPS),
            Instant::now(),
            toggles.video_stats.clone(),
        );
        Share {
            stats: toggles.video_stats.clone(),
            steering: toggles.video_adaptive.load(Ordering::Relaxed),
            toggles,
            events,
            hleg,
            codec: Offload::spawn("sona-encode"),
            thumbs: None,
            links: Vec::new(),
            fan: None,
            told: None,
            starved_at: None,
            starved: false,
            accounted: Instant::now(),
            opened: Instant::now(),
            spread: Spread::default(),
            changes: changes::Changes::default(),
        }
    }

    fn adaptive(&self) -> bool {
        self.toggles.video_feedback.load(Ordering::Relaxed)
            && self.toggles.video_adaptive.load(Ordering::Relaxed)
    }

    async fn step(&mut self, msgs: &mut UnboundedReceiver<LinkMsg>) {
        let now = Instant::now();
        while let Ok(msg) = msgs.try_recv() {
            self.apply(msg, now);
        }
        // ── What each far end said, and what each pacer let go. ──
        let adaptive = self.adaptive();
        let mut undecided = false;
        for link in &mut self.links {
            let mut idle = link.path.take();
            let path = match self.fan.as_mut().and_then(|f| f.path_mut(link.fan_id)) {
                Some(path) => path,
                None => idle.get_or_insert_with(Path::new),
            };
            undecided |= link.drain(path, adaptive, self.steering, now);
            link.path = idle;
        }
        self.steering = adaptive;
        let screen_on = self.toggles.screen_on.load(Ordering::Relaxed);
        let sharing = screen_on && !self.links.is_empty();
        if sharing && self.fan.is_none() {
            self.open(now);
        }
        if self.fan.is_some() {
            self.share(screen_on, undecided, now).await;
        } else {
            for link in &mut self.links {
                let (backlog, blocked) = (link.backlog(), link.blocked());
                if let Some(path) = link.path.as_mut() {
                    path.tick(backlog, blocked, now);
                }
                link.pacing.hold.store(false, Ordering::Relaxed);
            }
        }
        if !sharing && self.fan.is_some() {
            self.close(now);
        }
    }

    fn apply(&mut self, msg: LinkMsg, now: Instant) {
        match msg {
            LinkMsg::Add(link) => {
                let mut link = *link;
                // (A pair moved to a new leg: the old one went first; never two for one
                // viewer.)
                if let Some(k) = self.links.iter().position(|l| l.fan_id == link.fan_id) {
                    let old = self.links.remove(k);
                    if let Some(fan) = self.fan.as_mut() {
                        fan.leave(old.fan_id, now);
                    }
                }
                if let Some(fan) = self.fan.as_mut() {
                    let mut path = link.path.take().unwrap_or_default();
                    path.track(SCREEN, true, now);
                    fan.join(link.fan_id, path, link.asked, now);
                }
                self.links.push(link);
            }
            LinkMsg::Remove { leg } => {
                if let Some(k) = self.links.iter().position(|l| l.leg == leg) {
                    let link = self.links.remove(k);
                    link.shared.set(None, false);
                    if let Some(fan) = self.fan.as_mut() {
                        fan.leave(link.fan_id, now);
                    }
                }
            }
            LinkMsg::Asked { fan_id, layer } => {
                if let Some(link) = self.links.iter_mut().find(|l| l.fan_id == fan_id) {
                    link.asked = layer;
                }
                if let Some(fan) = self.fan.as_mut() {
                    fan.want(fan_id, layer, now);
                }
            }
            LinkMsg::KeyReq { fan_id } => {
                if let Some(fan) = self.fan.as_mut() {
                    fan.key_request(fan_id);
                }
            }
        }
    }

    /// The share begins: every pair able to carry it a viewer, on what it has asked for.
    fn open(&mut self, now: Instant) {
        let mut fan = Fan::new(Rules::default());
        let viewers = self
            .links
            .iter_mut()
            .map(|l| {
                let mut path = l.path.take().unwrap_or_default();
                path.track(SCREEN, true, now);
                (l.fan_id, path, l.asked)
            })
            .collect();
        fan.open(viewers, now);
        self.fan = Some(fan);
        self.thumbs
            .get_or_insert_with(|| ThumbMaker::software(Arc::new(crate::media::scale::scale_i420)));
        self.told = None;
        self.starved = false;
        self.starved_at = None;
        self.accounted = now;
        self.opened = now;
        self.spread = Spread::default();
        self.changes.reset();
        self.stats.note(format!(
            "group share: started, {} member(s) able to see it",
            self.links.len()
        ));
    }

    /// The share stopped (or nobody able to see it is left): each pair keeps its `Path`.
    fn close(&mut self, now: Instant) {
        let Some(fan) = self.fan.take() else {
            return;
        };
        for (id, mut path) in fan.close() {
            path.track(SCREEN, false, now);
            if let Some(link) = self.links.iter_mut().find(|l| l.fan_id == id) {
                link.path = Some(path);
            }
        }
        for link in &mut self.links {
            link.shared.set(None, false);
            link.pacing.hold.store(false, Ordering::Relaxed);
            link.path.get_or_insert_with(Path::new);
            // What it asked was of this share (see `want::Asked::share_over`).
            link.asked = crate::groupshare::api::Layer::Thumb;
        }
        if let Some(thumbs) = self.thumbs.as_mut() {
            thumbs.stop();
        }
        // Nor the encoder's last picture (`Leg::off`): a share that lost its last viewer is
        // pumped no more, so its leg would keep the frame waiting and the last one sent —
        // the next share's first thumbnail and first keyframe, maybe of another window —
        // and, never seeing the track go off, never tell the source a new share begins.
        self.hleg.off();
        let _ = self.events.send(GroupMediaEvent::Viewers {
            full: Vec::new(),
            thumb: Vec::new(),
            limited: Vec::new(),
        });
        self.told = None;
        self.stats.note("group share: stopped".to_string());
    }

    /// One look while we share.
    async fn share(&mut self, screen_on: bool, undecided: bool, now: Instant) {
        let Share {
            fan,
            links,
            hleg,
            codec,
            thumbs,
            spread,
            opened,
            stats,
            ..
        } = self;
        let Some(fan) = fan.as_mut() else { return };
        {
            let l: &[Link] = links;
            fan.tick(
                |id| l.iter().find(|x| x.fan_id == id).map_or(0, Link::backlog),
                |id| l.iter().find(|x| x.fan_id == id).map_or(0.0, Link::blocked),
                now,
            );
        }
        for link in links.iter_mut() {
            let (backlog, oldest) = (link.backlog(), link.oldest());
            if !link.abandon_pending() && fan.should_abandon(link.fan_id, backlog, oldest, now) {
                // A link that collapsed under what waits, or a copy nothing else bounds
                // that has fallen two seconds behind: thrown away, a keyframe next.
                if let Some(v) = fan.viewer(link.fan_id) {
                    stats.note(format!(
                        "group share: {}'s copy thrown away at {} ms ({}; {} kB waiting, oldest \
                         {} ms, pace {} kbit/s, shown {} kbit/s, {})",
                        link.fan_id,
                        now.saturating_duration_since(*opened).as_millis(),
                        if v.path.should_abandon(backlog, now) {
                            "its link collapsed under it"
                        } else {
                            "two seconds behind"
                        },
                        backlog / 1000,
                        oldest.map_or(0, |at| now.saturating_duration_since(at).as_millis()),
                        v.path.pace(now) / 1000,
                        (v.path.verified() / 1000.0) as u32,
                        if v.opening() { "opening" } else { "counted" },
                    ));
                }
                link.abandon();
                fan.abandoned(link.fan_id, now);
            }
            let Some(v) = fan.viewer(link.fan_id) else {
                continue;
            };
            link.pacing.pace.store(v.path.pace(now), Ordering::Relaxed);
            let unsent = if v.opening() { 0 } else { UNSENT_MS };
            link.pacing.unsent_ms.store(unsent, Ordering::Relaxed);
            let holding = v.path.holding();
            link.pacing.hold.store(holding, Ordering::Relaxed);
            if holding && !link.held && link.holds.len() < 32 {
                link.holds
                    .push(now.saturating_duration_since(*opened).as_millis() as u32);
            }
            link.held = holding;
        }
        // ── The full stream: the 1:1 encoder, through the Fan. (Also once the share is
        //    switched off, for the encoder to see it.) ──
        if screen_on || hleg.was_on {
            let ready = FanEmit::ready(fan, links);
            let pacing = links.iter().map(|l| (l.fan_id, l.pacing.clone())).collect();
            let mut steer = FanSteer {
                fan,
                pacing,
                sent_to: Vec::new(),
            };
            let mut emit = FanEmit {
                links,
                ready,
                spread,
            };
            encode::pump(hleg, &mut steer, &mut emit, undecided, codec).await;
        }
        if screen_on {
            if let Some(maker) = thumbs.as_mut() {
                if let Some(newest) = thumbs::due(fan, links, maker, hleg, now) {
                    thumbs::send(fan, links, maker, newest, now).await;
                }
            }
        }
        self.publish();
        if let Some(line) = self
            .fan
            .as_ref()
            .and_then(|fan| self.changes.look(fan, self.opened, now))
        {
            self.stats.note(line);
        }
        if now.duration_since(self.accounted) >= Duration::from_secs(1) {
            self.account(now);
        }
    }

    /// What each viewer is served and whether the share's sound goes to it, for the
    /// session loop; who watches, for the shell, when that changed.
    fn publish(&mut self) {
        let Some(fan) = self.fan.as_ref() else { return };
        let sound_on = self.toggles.screen_audio_on.load(Ordering::Relaxed);
        for link in &self.links {
            let serving = fan.serving(link.fan_id);
            link.shared.set(serving, sound_on && fan.sound(link.fan_id));
        }
        let key = |ids: Vec<u32>| -> Vec<String> {
            ids.into_iter()
                .filter_map(|id| {
                    self.links
                        .iter()
                        .find(|l| l.fan_id == id)
                        .map(|l| l.peer_key.clone())
                })
                .collect()
        };
        let a = fan.audience();
        let now_told = (key(a.full), key(a.thumb), key(a.limited));
        if self.told.as_ref() != Some(&now_told) {
            let (full, thumb, limited) = now_told.clone();
            let _ = self.events.send(GroupMediaEvent::Viewers {
                full,
                thumb,
                limited,
            });
            self.told = Some(now_told);
        }
        // (Said once it has lasted: a share opening on several viewers starts each below
        // the bottom rung for a moment, which the Fan reads as "every viewer under the
        // floor" until their first reports.)
        let now = Instant::now();
        let starved = match (fan.starved(), self.starved_at) {
            (true, None) => {
                self.starved_at = Some(now);
                false
            }
            (true, Some(at)) => now.saturating_duration_since(at) >= STARVED_AFTER,
            (false, _) => {
                self.starved_at = None;
                false
            }
        };
        if starved != self.starved {
            self.starved = starved;
            self.stats.note(if starved {
                format!(
                    "group share: this uplink cannot carry the share to {} member(s) — \
                     thumbnails only",
                    self.links.len()
                )
            } else {
                "group share: the full stream is offered again".to_string()
            });
        }
    }
}
