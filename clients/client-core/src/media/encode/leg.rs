//! One outbound video track of ours, on the encoder side: its source, its encoder, the
//! CPU governor, the rate it asks of the encoder, refinement of a still picture, and its
//! account. What it is steered by is a [`Steer`]: in a 1:1 call the pair's
//! [`uplink::Path`]; in a group share, the Fan over every viewer's.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;

use super::super::{
    offload, qp, uplink, video, CaptureAsk, EncoderFactory, VideoSource, VideoStats, ENCODE_BUDGET,
    SCREEN_WIDTHS,
};
use super::Steer;

pub(crate) struct Leg<V: VideoSource> {
    pub(super) source: V,
    pub(super) content: video::Content,
    /// Index into the controller's tracks ([`peer_slot`]).
    pub(super) slot: usize,
    pub(super) on: Arc<AtomicBool>,
    pub(crate) kf: Arc<AtomicBool>,
    /// Destroyed on the codec thread, wherever it is let go (see [`offload::Owned`]).
    pub(crate) enc: Option<offload::Owned<Box<dyn video::H264Encode>>>,
    /// Where a replacement comes from; see [`EncoderFactory`].
    pub(super) make: EncoderFactory,
    /// Size of the last frame the encoder was given. An encoder's first
    /// frame at a size is its *opening* keyframe — coded at a fixed
    /// quality, so its cost depends on the picture and not on the bitrate
    /// — and that is the number the controller wants when it weighs a
    /// change of resolution.
    pub(super) dims: Option<(usize, usize)>,
    /// The bitrate and frame rate the live encoder was last told to aim for,
    /// and — for an encoder that restarts to change rate — since when the
    /// controller has wanted a different one of its few.
    pub(super) applied: Option<(u32, f32)>,
    pub(super) band_since: Option<std::time::Instant>,
    /// The freshest captured frame not yet encoded. Capture is polled even
    /// while nothing may be sent — that is what keeps the capture thread
    /// (and the self-view) alive through a long hold — and when sending
    /// resumes, this is the frame worth sending: the newest, not the one
    /// that happened to be waiting.
    pub(super) latest: Option<video::Frame>,
    /// Whether the track was on at the last look, and since when.
    pub(crate) was_on: bool,
    pub(super) on_since: Option<std::time::Instant>,
    /// Smoothed encode cost, seconds per frame.
    pub(super) cost: f32,
    /// Whether that cost leaves room for the screen's rungs at thirty frames a
    /// second (see [`Leg::govern`]).
    pub(super) keeps_up: bool,
    /// Earliest the next frame may be encoded — the governor's throttle.
    pub(super) next_at: Option<std::time::Instant>,
    /// Index into [`SCREEN_WIDTHS`] the CPU governor has settled on; when
    /// it last moved, whether that was up, and how long it must now stay.
    pub(super) level: usize,
    pub(super) level_moved: Option<(std::time::Instant, bool)>,
    pub(super) level_rest: std::time::Duration,
    /// Extra steps down that ladder forced by a frame too large to send.
    pub(super) shrink: usize,
    pub(super) width: Option<Arc<AtomicU32>>,
    /// When the capture was last asked for a different width.
    pub(super) resized: Option<std::time::Instant>,
    /// Frame interval this leg is nominally aiming for (the rung's).
    pub(super) interval: std::time::Duration,
    /// Since when the next frame has been the source's to produce — the
    /// last one sent, or the last time the controller would not have let
    /// one go. What a frame on trial is padded over: see `pad`.
    pub(super) pad_from: Option<std::time::Instant>,
    pub(super) epoch: std::time::Instant,
    pub(super) last_key: Option<std::time::Instant>,
    /// Since the last report: frames sent, bytes sent, frames held back, and new
    /// frames the source handed over.
    pub(super) tally: (u32, u64, u32, u32),
    /// The screen's quantiser, read from what its encoder writes (one reader
    /// per encoder: the parameter sets are that encoder's), and what the last
    /// frame sent was coded at. `None` for the camera, which is not sized.
    pub(super) quantiser: Option<qp::SliceQp>,
    pub(super) last_qp: Option<u8>,
    /// The last screen frame sent, kept to be sent again while the picture
    /// is not moving (see [`Leg::refine_due`]); when the source last handed
    /// over a new one; how many times since then it has been sent again; and
    /// whether the frame waiting to be encoded is one of those.
    pub(super) last_sent: Option<video::Frame>,
    pub(super) fresh_at: Option<std::time::Instant>,
    pub(super) refined: u32,
    pub(super) refining: bool,
    /// How this share's size is being chosen, as last announced.
    pub(super) announced: Option<bool>,
    /// Where this session's account is kept.
    pub(super) stats: VideoStats,
}

/// How long the governor leaves a resolution alone after giving it back.
const LEVEL_REST: std::time::Duration = std::time::Duration::from_secs(10);
/// How long the rung must stay in another band before an encoder that
/// restarts to change rate is restarted for it. See [`Leg::rate`].
const BAND_SETTLE: std::time::Duration = std::time::Duration::from_millis(1000);
/// A still picture is sent again (see [`Leg::refine_due`]) once the source has
/// handed over nothing new for this long, or three frame intervals if longer —
/// longer than a capture capped under the rung's frame rate leaves between
/// two frames (Android's, at about ten a second);
const REFINE_AFTER: std::time::Duration = std::time::Duration::from_millis(300);
/// ... until the last one sent was coded at this or finer ...
const REFINE_QP: u8 = 24;
/// ... or it has been sent again for this long, at the rung's frame rate: an
/// encoder whose quantiser never comes down is not given the same picture for
/// ever. Generous on purpose. A still game menu at 1920 wide takes about 60 kB in
/// all to reach the floor quantiser (measured), and the bottom rung gives a
/// frame 3.5 kB of it: seventeen frames, three seconds at six a second. This is
/// four — twenty-four frames there, eighty at twenty a second — and a capture
/// that grabs at a steady rate (X11) hands the encoder the same picture at the
/// rung's rate for as long as it stays still, so this is never more than that
/// has always carried.
const REFINE_FOR: std::time::Duration = std::time::Duration::from_secs(4);
/// The capture is asked for the rung's frame rate, but never fewer than this a
/// second: grabbed at the bottom rung's six, a frame would be up to a sixth of
/// a second old before it was even encoded — on the link that is already the
/// slowest. Four grabs a second more is next to nothing.
const CAPTURE_LEAST: f32 = 10.0;

impl<V: VideoSource> Leg<V> {
    /// A track that is off, with nothing learned yet: `slot` is its index into the
    /// controller's tracks ([`super::super::peer_slot`]); `width` is where the capture is
    /// told its size and rate — `None` for the camera, which is not sized; `epoch` is
    /// what capture times are stamped against; `stats` where its account goes.
    #[allow(clippy::too_many_arguments)] // one of each, as the two call sites spell them
    pub(crate) fn new(
        source: V,
        content: video::Content,
        slot: usize,
        on: Arc<AtomicBool>,
        kf: Arc<AtomicBool>,
        make: EncoderFactory,
        width: Option<Arc<AtomicU32>>,
        interval: std::time::Duration,
        epoch: std::time::Instant,
        stats: VideoStats,
    ) -> Leg<V> {
        Leg {
            source,
            content,
            slot,
            on,
            kf,
            enc: None,
            make,
            dims: None,
            applied: None,
            band_since: None,
            latest: None,
            was_on: false,
            on_since: None,
            cost: 0.0,
            keeps_up: true,
            next_at: None,
            level: 0,
            level_moved: None,
            level_rest: LEVEL_REST,
            shrink: 0,
            width,
            resized: None,
            interval,
            pad_from: None,
            epoch,
            last_key: None,
            tally: (0, 0, 0, 0),
            quantiser: None,
            last_qp: None,
            last_sent: None,
            fresh_at: None,
            refined: 0,
            refining: false,
            announced: None,
            stats,
        }
    }
}

impl<V: VideoSource> Leg<V> {
    /// Keep the encoder inside its share of the machine.
    ///
    /// Software H.264 on a full-resolution screen can cost more than the
    /// frame interval it is trying to hit, and when it does, the thing that
    /// breaks first is not the video — it is the 20 ms voice tick, which now
    /// has to fight the encoder for a core. That is the "their voice broke up
    /// while I was sharing" report, and it is a scheduling problem, not a
    /// bandwidth one: the fix is to spend less CPU, not fewer bits.
    ///
    /// So measure what a frame actually costs and hold the leg to
    /// [`ENCODE_BUDGET`] of one core, first by pacing frames further apart,
    /// and — because cost is roughly linear in pixels — by stepping the
    /// capture down through [`SCREEN_WIDTHS`] when pacing alone is not
    /// enough. Both recover when the load does, but resolution only after
    /// a rest: every change of size costs a keyframe, and a screen that
    /// alternates between busy and still would otherwise pay one each way,
    /// every few seconds, for as long as it did.
    ///
    /// The *network's* limit is a separate thing with a separate owner
    /// ([`uplink`]); the two meet in [`Leg::capture_width`], which gives the
    /// capture the smaller of what the CPU and the link will each stand.
    ///
    /// What is measured must be the machine, and two things that are not
    /// look just like it. An encoder starting up — new, or restarted for a
    /// new size or rate — takes a hundred milliseconds or more over its
    /// first frame on a hardware backend whose every other frame takes
    /// one: `starting` frames are not counted at all. And any single frame
    /// can be slow for reasons that are nobody's fault (the scheduler, a
    /// driver), so one sample moves the estimate only so far; a machine
    /// that really is slow says so on every frame, and is believed within
    /// half a dozen. Counted as they came, one restart read as a machine
    /// three sizes too slow, and — the encoder being restarted for each
    /// new size — went on reading that way.
    pub(super) fn govern<S: Steer + ?Sized>(
        &mut self,
        took: std::time::Duration,
        starting: bool,
        steer: &mut S,
        due: std::time::Instant,
    ) {
        let nominal = self.interval.as_secs_f32();
        let now = std::time::Instant::now();
        if starting {
            let paced = (self.cost / ENCODE_BUDGET).max(nominal);
            self.next_at = Some(due + std::time::Duration::from_secs_f32(paced));
            return;
        }
        let took = took.as_secs_f32().min(self.cost * 2.0 + 0.004);
        // Fast to rise, slow to fall: react to a machine getting busy within
        // a few frames, give back resolution only once it has really eased.
        self.cost = if took > self.cost {
            0.5 * self.cost + 0.5 * took
        } else {
            0.95 * self.cost + 0.05 * took
        };
        let paced = (self.cost / ENCODE_BUDGET).max(nominal);
        self.next_at = Some(due + std::time::Duration::from_secs_f32(paced));
        // The rungs at thirty frames a second are only for an encoder that can
        // take that many within its budget at this size — thirty a second to be
        // offered them, twenty to keep them: the gap is what keeps a machine
        // near the line from being offered them and losing them by turns (seen
        // at 24/20, 1440 wide, a second each way). One that cannot stays at the
        // rungs it always had, so that a rung at thirty — more bits a frame,
        // and more frames — is never what costs it a size.
        self.keeps_up = self.cost <= ENCODE_BUDGET / if self.keeps_up { 20.0 } else { 30.0 };
        steer.encoder_keeps_up(self.slot, self.keeps_up);

        if self.width.is_none() {
            return; // camera: VGA-ish, never the problem — pacing is enough
        }
        let before = self.capture_width(steer);
        let rested = self
            .level_moved
            .is_none_or(|(at, _)| now.duration_since(at) >= self.level_rest);
        // What the size is judged against: the rung's interval — but never one
        // shorter than twenty frames a second's. A rung at thirty is for motion,
        // and on a machine that cannot encode thirty of this size the frame rate
        // is what gives: it is paced down to twenty (above) before any size is
        // given up, and the size is given up — or taken back — exactly where a
        // twenty-frame rung would have it. The complaint was resolution; the
        // rungs at thirty cannot make a picture smaller than it was.
        let sizing = nominal.max(1.0 / video::SCREEN_MAX_FPS);
        // Pacing is already at half rate and still over budget: fewer pixels.
        if paced > sizing * 1.8 && self.level + 1 < SCREEN_WIDTHS.len() {
            // Straight back down from a size just given back: this machine
            // cannot hold it for now. Be slower to offer it again.
            self.level_rest = match self.level_moved {
                Some((at, true)) if now.duration_since(at) < std::time::Duration::from_secs(5) => {
                    (self.level_rest * 2).min(LEVEL_REST * 8)
                }
                _ => self.level_rest,
            };
            self.level += 1;
            self.level_moved = Some((now, false));
        } else if paced < sizing * 1.05 && self.level > 0 && self.cost > 0.0 && rested {
            self.level -= 1;
            self.level_moved = Some((now, true));
        } else {
            return;
        }
        self.follow(steer);
        // The next frame arrives at a new size; the encoder reinitialises
        // and emits a keyframe on its own, but drop it so the change is
        // clean — if the size the capture is asked for changed at all.
        if self.capture_width(steer) != before {
            self.enc = None;
            self.applied = None;
        }
    }

    /// The bitrate and frame rate to ask of the encoder now.
    ///
    /// The rung's — for an encoder that can change its aim as it goes. One
    /// that restarts to do it (`coarse`) pays a stall and a keyframe each
    /// time, and a controller that finds its way by trying a rung and
    /// stepping back would have it restarting every few seconds: a picture
    /// that hitches at exactly the moments the link is being asked for
    /// more. So such an encoder is given the *band* the rung is in — one of
    /// three operating points ([`uplink::Path::band`]), each within half
    /// again of every rung it stands for — and moved only when the rung has
    /// stayed in another band for [`BAND_SETTLE`]. Between the two, the
    /// pacer does what it does anyway: what the link will not take is not
    /// encoded.
    pub(super) fn rate<S: Steer + ?Sized>(
        &mut self,
        steer: &S,
        coarse: bool,
        now: std::time::Instant,
    ) -> (u32, f32) {
        if !coarse {
            let rung = steer.rung(self.slot);
            return (rung.bitrate, rung.fps);
        }
        let band = steer.band(self.slot);
        let wanted = (band.bitrate, band.fps);
        match self.applied {
            Some(applied) if applied != wanted => {
                let since = *self.band_since.get_or_insert(now);
                if now.duration_since(since) < BAND_SETTLE {
                    return applied;
                }
            }
            _ => {}
        }
        self.band_since = None;
        wanted
    }

    /// Should the last frame be sent again?
    ///
    /// A capture that hands over a frame only when something on the screen
    /// changed (a Windows monitor; Android) hands over nothing once it stops
    /// changing — and the last frame sent may have been coded coarse, the
    /// moment of a window opening or a page turning, when the encoder had a
    /// whole new picture to fit into one frame's bits. A capture that grabs
    /// at a steady rate (X11) gives the encoder the same picture again and
    /// again, and it refines it to sharp within a second; this one never
    /// would, and the far end would look at the blur until the next change.
    /// So the same picture is given to the encoder again, at the rung's frame
    /// rate, through the same gate and pacer as any frame — never while the
    /// link is held — until the encoder's quantiser says it is sharp
    /// ([`REFINE_QP`]), and not once anything new comes in. And while the
    /// size is waiting on the quantiser (`uplink::Why::Measuring`): a picture
    /// that went sharp in three frames has not said enough for the size to be
    /// chosen by (`uplink::quant` believes a size after eight), and without
    /// those frames a still picture on this kind of capture could never earn a
    /// larger one. Never for longer than [`REFINE_FOR`]. (Only on a steered
    /// share whose quantiser can be read: one to a peer that does not report
    /// goes out as it always did.)
    pub(super) fn refine_due<S: Steer + ?Sized>(&self, steer: &S, now: std::time::Instant) -> bool {
        // Coarse by the last frame, or by the smoothed quantiser the size is
        // chosen by: an encoder that has just paid off a large keyframe codes a
        // few frames at 40 and more before one comes out sharp, and a picture
        // left there would be judged by those for good — no larger size is
        // ever earned by a smoothed 32 (measured, a page appearing on a 2
        // Mbit/s link).
        let coarse = self.last_qp.is_some_and(|qp| qp > REFINE_QP)
            || steer.qp().is_some_and(|qp| qp > f64::from(REFINE_QP));
        let measuring = self.last_qp.is_some() && steer.width_why() == uplink::Why::Measuring;
        let most = REFINE_FOR.as_secs_f32() * steer.rung(self.slot).fps;
        self.quantiser.is_some()
            && steer.steered()
            && self.latest.is_none()
            && self.last_sent.is_some()
            && self.enc.is_some()
            && (self.refined as f32) < most
            && (coarse || measuring)
            && self
                .fresh_at
                .is_some_and(|at| now.duration_since(at) >= REFINE_AFTER.max(self.interval * 3))
    }

    /// Say, once a share, how its size is being chosen: by the encoder's
    /// quantiser, or — if what this encoder writes cannot be read — by the
    /// link's rung, as before there was a quantiser to read.
    pub(super) fn announce<S: Steer + ?Sized>(&mut self, steer: &S) {
        let Some(by_qp) = steer.sized_by_qp() else {
            return;
        };
        if self.announced.replace(by_qp) == Some(by_qp) {
            return;
        }
        let note = if by_qp {
            "screen share: sized by the encoder's quantiser".to_string()
        } else {
            "screen share: the encoder's quantiser cannot be read from what it \
             writes — sized by the link's rung"
                .to_string()
        };
        self.stats.note(note);
    }

    /// The width the capture should produce: the narrowest of what the CPU
    /// governor, the link, and the far end's frame-size limit each allow.
    pub(super) fn capture_width<S: Steer + ?Sized>(&self, steer: &S) -> u32 {
        let cpu = SCREEN_WIDTHS[(self.level + self.shrink).min(SCREEN_WIDTHS.len() - 1)];
        match steer.width() {
            0 => cpu,
            link => cpu.min(link),
        }
    }

    /// Take the controller's current rung as this leg's frame rate, and its
    /// width — and the frame rate it wants handed over (`uplink::Path::cadence`)
    /// — as the capture's. The bitrate is applied where the encoder is in hand.
    pub(super) fn follow<S: Steer + ?Sized>(&mut self, steer: &S) {
        self.interval = std::time::Duration::from_secs_f32(1.0 / steer.rung(self.slot).fps);
        if let Some(ask) = self.width.as_ref() {
            // No encoder reset here: a frame of the new size reaching the
            // encoder is what restarts it, and until one does there is
            // nothing to restart *for* — dropping the encoder now would
            // spend a keyframe on the old size and another on the new.
            let wanted = self.capture_width(steer);
            let word = CaptureAsk {
                width: wanted,
                fps: steer.cadence(self.slot).max(CAPTURE_LEAST).round() as u32,
            }
            .pack();
            let was = CaptureAsk::unpack(ask.swap(word, Ordering::Relaxed));
            if was.width != wanted {
                self.resized = Some(std::time::Instant::now());
            }
        }
    }

    /// The track is off: nothing of this share is kept for the next — no encoder (the next
    /// opens with a fresh keyframe), no picture (neither the frame waiting nor the last one
    /// sent: the next share may be of another window, to other people), no schedule or
    /// account of this one's. What the governor learned of the machine (`level`) stays.
    /// [`super::pump`] does this at every look while the track is off; a group share also
    /// when its last viewer goes (`media::group::share`), when nothing pumps it any more.
    /// The next look with the track on is an off→on: the source is told a share begins.
    pub(crate) fn off(&mut self) {
        self.was_on = false;
        self.on_since = None;
        self.enc = None;
        self.dims = None;
        self.applied = None;
        self.band_since = None;
        self.latest = None;
        self.next_at = None;
        self.pad_from = None;
        self.cost = 0.0;
        self.keeps_up = true;
        self.last_qp = None;
        self.last_sent = None;
        self.fresh_at = None;
        self.refined = 0;
        self.refining = false;
        self.announced = None;
    }

    /// The newest picture the source has handed over: the one waiting to be encoded, or
    /// else the last one sent. (A group share's thumbnails are made from it, encoded or
    /// not; nothing in a 1:1 call asks.)
    pub(crate) fn newest(&self) -> Option<&video::Frame> {
        self.latest.as_ref().or(self.last_sent.as_ref())
    }

    /// This leg's one-line account since the last one.
    pub(crate) fn account<S: Steer + ?Sized>(
        &mut self,
        steer: &S,
        (waiting, busy): (usize, u32),
        secs: f32,
    ) -> String {
        let now = std::time::Instant::now();
        let (frames, bytes, held, handed) = std::mem::take(&mut self.tally);
        let rung = steer.rung(self.slot);
        // Every limit, so a small picture says whose doing it is — and the
        // encoder's quantiser, which is what decides it when it can be read.
        let size = match self.width {
            None => "source size".to_string(),
            Some(_) => {
                let machine =
                    SCREEN_WIDTHS[(self.level + self.shrink).min(SCREEN_WIDTHS.len() - 1)];
                let why = if machine < steer.width() {
                    "this machine"
                } else {
                    steer.width_why().as_str()
                };
                format!(
                    "{}px for {why} (allowed {}, this machine {}; encoder QP {}, {})",
                    self.capture_width(steer),
                    steer.width(),
                    machine,
                    steer
                        .qp()
                        .map_or("unread".to_string(), |qp| format!("{qp:.0}")),
                    match steer.sized_by_qp() {
                        Some(true) => "sized by QP",
                        Some(false) => "QP unreadable, sized by rung",
                        None => "no frame yet",
                    },
                )
            }
        };
        let steering = steer.describe(now);
        format!(
            "{} uplink: {steering}; rung {} ({} kbit/s, {size}, {:.0} fps); last \
             {secs:.1} s: {handed} new from the source (asked for {:.0}/s), {frames} \
             frames / {} kbit sent, {held} held back, {} kB waiting to leave, \
             transport busy {} %",
            match self.content {
                video::Content::Camera => "camera",
                video::Content::Screen => "screen",
            },
            steer.rung_index(self.slot),
            rung.bitrate / 1000,
            rung.fps,
            steer.cadence(self.slot).max(CAPTURE_LEAST),
            bytes * 8 / 1000,
            waiting / 1000,
            busy / 10,
        )
    }
}
