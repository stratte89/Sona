//! Keeping outbound video inside what the path can actually carry.
//!
//! The encoder used to aim at one fixed bitrate — 3 Mb/s for a screen — whatever was
//! between the two ends. On a link that could carry it, fine. On one that could not,
//! nothing *failed*: video travels on a reliable transport, so every byte the link could
//! not take was accepted by a buffer instead (the kernel's TCP send buffer on the
//! WebSocket path, quinn's send window on the QUIC path, the relay's forwarding queue
//! behind either) and delivered when its turn came. Nothing was dropped, so nothing ever
//! caught up. Measured through an 800 kbit/s uplink, the picture was nine seconds old
//! within fifteen seconds of sharing and still falling behind, and the voice — which
//! shares that bottleneck whatever the transport — went with it. That is the whole of
//! "the share gets really laggy when his connection is bad".
//!
//! No amount of buffering at the receiver fixes that, because the delay is not jitter —
//! it is a queue with more going in than coming out. The only fix is to stop putting in
//! more than comes out, and that takes two things the sender never had.
//!
//! **A measurement of the queue that is not made of video.** The obvious one — how long
//! a frame takes to be acknowledged — is useless on exactly the links that matter: a
//! keyframe through a slow link takes seconds *with nothing queued at all*, because it
//! is large, and any rule that reads that as congestion gives up quality every time one
//! passes, while any rule that forgives it forgives the queue too. But every call
//! already carries a perfect probe: the voice, one small frame every 20 ms, numbered,
//! through the same bottleneck. The far end knows when each should have arrived, so how
//! late they are *is* the queue — and it is also precisely the harm to be prevented,
//! since a share that delays speech has failed whatever its picture looks like. The far
//! end reports it ([`Report`], carried by [`super::ControlMsg::VideoAck`]).
//!
//! **A rate that has been shown to arrive.** Each frame is released at a steady pace and
//! acknowledged as its cells are opened, so a known number of bytes took a known time
//! to cross: a capacity sample, taken by the traffic itself. The highest rate a large
//! enough stretch of video has been seen to arrive at *while the voice stayed on time*
//! is what this module calls verified, and everything is derived from it:
//!
//! 1. **The pace** ([`Path::pace`]). Video leaves through one pacer for the whole call,
//!    a little above the verified rate (twice it for the opening frame, when nothing is
//!    known and each part that arrives clean verifies the pace it travelled at). What
//!    the link cannot take therefore waits *here*, in this process, where voice never
//!    queues behind it and where the next decision can still be changed — not in a
//!    buffer between here and the far end.
//! 2. **The gate** ([`Path::may_send`]). No new frame is encoded while the pacer still
//!    holds more than a moment's worth, while a queue is draining, or while the far end
//!    reports nothing at all. A frame that would arrive a second late is not worth
//!    sending, and not sending it is what lets the next one arrive on time.
//! 3. **The rung** ([`Path::rung`]) and **the width** ([`Path::width`]). A gate with a
//!    fixed bitrate is a slideshow. The verified rate picks a step on a ladder of
//!    bitrate and frame rate the link can carry *continuously*. Frames at a low rung
//!    are too small to show that a link has more, so the next rung up is *tried* — one
//!    at a time, kept if the voice stays on time, and tried less often each time it
//!    does not (see `climb`). Resolution follows more reluctantly, because changing it
//!    costs a keyframe and a keyframe is the single most expensive thing a constrained
//!    link can be asked to carry — and it follows the *picture* as much as the link:
//!    what the screen encoder's quantiser shows it needs (see `quant`, and
//!    [`Path::coded`]), within what the link can afford a keyframe of.
//!
//! When the voice does arrive late, nothing new is started — and that is all, at first
//! (see `judge`). Late voice says there is a queue; it does not say whose, or whether
//! the path has merely stopped for a moment and will deliver everything at once when
//! it starts again. What the voice does next says which. Back on time within a
//! listening window: a stall, and the rate is as it was. Still late after one, with
//! video of ours out there to account for it — or the link *measured*, through the
//! queue, to carry less than is being asked of it: ours, and the rate is cut, once, to
//! a little under what was measured. Still late with nothing of ours left on the path:
//! the path is late by itself — jitter, a route that just got longer — which no amount
//! of sending less will cure, so any cut is undone and that much lateness is expected
//! from then on. A link that collapses under a frame already half sent has the rest of
//! the frame abandoned ([`Path::should_abandon`]) rather than finished at the new rate.
//!
//! Two promises come out of that, and the tests hold every link to them (`tests/events`):
//! **what one passing event costs is bounded** — a stall costs the frames it kept from
//! being sent, not the rate — and **there is always a way back**: from any rate, however
//! low, the next step up can be tried and can pass.
//!
//! Everything in here is plain arithmetic on timestamps handed in by the caller. There
//! is no clock, no socket and no task, which is what lets the tests run a link model —
//! with the voice in the same queue — against it for simulated minutes in milliseconds,
//! on several hundred links.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// Index of the camera track in [`Path`]'s per-track state.
pub const CAMERA: usize = 0;
/// Index of the screen track.
pub const SCREEN: usize = 1;

/// The rate assumed before anything has been measured. Deliberately small: the first
/// frame of a share is a keyframe, the pace is twice this, and an unknown link might be
/// a phone on one bar — what leaves before the first report says otherwise is all that
/// can land in its queue. A fast link pays almost nothing for the caution: every clean
/// report doubles the rate, so the opening frame is across in about half a second
/// having verified twenty times this.
const START: f64 = 200_000.0;
/// The verified rate never goes below this; under it the gate is all that is left.
const FLOOR: f64 = 20_000.0;
/// ... nor above this. More than the best rungs of both tracks can use, with room for a
/// keyframe to pass quickly.
const CEILING: f64 = 8_000_000.0;
/// Share of the verified rate the encoders may ask for. The rest is headroom for an
/// encoder overshooting its target and a link not being perfectly steady.
const USE: f64 = 0.85;
/// Pace, as a multiple of the verified rate. Enough above it that an ordinary frame is
/// not held for its own spacing and that a large one shows whether the link has more;
/// little enough that a large one cannot put much more than its own excess in a queue.
const REACH: f64 = 1.15;
/// The same for the very first frame of a call's video. See [`Path::pace`].
const REACH_OPENING: f64 = 2.0;
/// How long the voice must have been on time, with the current rung in real use, before
/// the next rung up is tried — and how long that trial must then survive. Doubled, up
/// to [`TRIAL_WAIT_MAX`], each time a trial ends with the voice late; back to this when
/// one succeeds.
const TRIAL_WAIT: Duration = Duration::from_secs(3);
const TRIAL_WAIT_MAX: Duration = Duration::from_secs(30);
const TRIAL: Duration = Duration::from_millis(2000);
/// The same while nothing has ever shown the link a ceiling: there is no reason yet to
/// expect one near, and a share that crept up a rung every five seconds would spend its
/// first half minute looking worse than the link allows.
const TRIAL_WAIT_OPENING: Duration = Duration::from_millis(100);
const TRIAL_OPENING: Duration = Duration::from_millis(700);
/// Share of a rung's bitrate the content must actually be sending for a trial of the
/// next one to mean anything.
const IN_USE: f64 = 0.6;
/// How close to a known ceiling the pace and the verified rate may go.
const UNDER_LIMIT: f64 = 0.95;
/// Voice arriving this much later than its best is the path beginning to fill.
const LATE_LOW: i32 = 40;
/// ... and this much is a queue. Two reports in a row, or one far beyond it.
const LATE_HIGH: i32 = 100;
/// Pacer backlog, as time at the current pace, past which no new frame is encoded.
pub(crate) const GATE: Duration = Duration::from_millis(120);
/// Without a report for this long the path is not known to be carrying anything.
const STALE: Duration = Duration::from_millis(800);
/// Grace for the first report of a share, which waits on a round trip and a track-on.
const FIRST_REPORT: Duration = Duration::from_millis(3000);
/// While reports are missing, one frame this often still goes — so that a far end which
/// stopped reporting because it stopped *seeing* video has something to see.
const HEARTBEAT: Duration = Duration::from_millis(2000);
/// Voice frames stopped arriving while reports still do: the uplink is not moving.
const VOICE_GAP: Duration = Duration::from_millis(300);
/// How far back "lately" goes, for what has been sent.
pub(super) const RECENT: Duration = Duration::from_millis(1500);
/// After our own voice cadence restarts, how long frames from before and after it may
/// still be arriving together (plus a round trip). See [`Path::voice_restarted`].
const REBASE: Duration = Duration::from_millis(1000);
/// After a cut, how long before the next. The queue that prompted the first is still
/// draining, and reading it twice would cut twice for one event.
const SETTLE: Duration = Duration::from_millis(600);
/// Window the voice's best arrival is a minimum over. A standing queue cannot hide in
/// it: lateness short of a cut is eased off within a second (see [`Path::judge`]).
const BASE_WINDOW: Duration = Duration::from_secs(30);
/// See [`Path::should_abandon`].
const ABANDON: Duration = Duration::from_millis(1500);
/// Nothing moving on the path for this long, with video owed, is an outage.
const OUTAGE: Duration = Duration::from_millis(2000);
/// A link cut while already at the floor cannot carry video and voice together at all.
/// Each such cut is followed by this long with no video — doubling up to [`REST_MAX`]
/// while it keeps happening — so that what the link does have goes to the voice, and
/// the picture is something that updates now and then rather than something that
/// breaks up speech every few seconds trying to do better.
const REST: Duration = Duration::from_secs(8);
const REST_MAX: Duration = Duration::from_secs(32);
/// What the voice costs on the wire, bits per second: 50 frames a second of constant
/// size, sealed and padded.
const VOICE_RATE: f64 = 112_000.0;
/// After a cut, sending stays held until nothing of ours has been on the path for this
/// long — a listening window. See [`Path::judge`]: what the voice does while we are
/// silent is what says whose queue it was.
const LISTEN: Duration = Duration::from_millis(300);
/// A ceiling is trusted for this long after it was hit, doubling each time the same
/// ceiling is hit again, up to [`LIMIT_TTL_MAX`].
const LIMIT_TTL: Duration = Duration::from_secs(10);
const LIMIT_TTL_MAX: Duration = Duration::from_secs(40);
/// The same for a step that was refused while the rungs under it were not even in use
/// — a screen that is not moving, tried with padding. Nothing on the screen is waiting
/// for that step, and every time it is asked for and refused the voice pays a late
/// moment: asked much more rarely. (Once the picture moves and uses what it has, the
/// shorter limit above applies again.)
const IDLE_TTL_MAX: Duration = Duration::from_secs(320);
/// A trial that ended with nothing shown either way — what it allowed was never sent,
/// because the source hands over too few frames to carry it — is not begun again for
/// this long, doubling each time up to the limit.
const UNUSED_WAIT: Duration = Duration::from_secs(4);
const UNUSED_WAIT_MAX: Duration = Duration::from_secs(120);
/// Fewer bytes than this say nothing useful about the link's rate.
const SAMPLE_BYTES: u32 = 3_000;
/// Only a sample over at least this many bytes and this long may raise the verified
/// rate; smaller ones still count toward what a congested link is measured to carry.
const SOLID_BYTES: u32 = 12_000;
const SOLID_TIME: Duration = Duration::from_millis(40);
/// How fast the allowance for a path's own lateness fades once the path calms down
/// (per report: about a minute to halve). Slowly, on purpose: a path that jitters
/// keeps jittering, and every time the allowance has faded it is re-learned by cutting
/// the video for a moment to listen. See [`Path::quiet`].
const QUIET_FADE: f64 = 0.9988;
/// ... and the most it may ever excuse, ms.
const QUIET_MAX: f64 = 400.0;
/// Shortest crossing time a capacity sample is computed over. Timestamps here are good
/// to a few milliseconds; a frame that crossed faster than this is evidence of *at
/// least* the rate this floor gives, and is marked as such.
const SAMPLE_FLOOR: Duration = Duration::from_millis(10);
/// How long capacity samples stay relevant.
const SAMPLE_WINDOW: Duration = Duration::from_millis(2500);
/// A resolution worth switching to *now*: its keyframe passes in this long at the pace.
const KEY_CHEAP: f64 = 0.35;
/// ... and one worth switching to eventually.
const KEY_AFFORDABLE: f64 = 1.2;
/// Least time between two changes of resolution, unless the new one is [`KEY_CHEAP`].
const WIDTH_HOLD: Duration = Duration::from_secs(15);
/// The link must have afforded a larger picture for this long before it gets one —
/// again unless it is [`KEY_CHEAP`].
const WIDTH_UP_AFTER: Duration = Duration::from_secs(5);
/// Both of those, while the link has never yet shown a ceiling.
const WIDTH_UP_OPENING: Duration = Duration::from_secs(2);
/// The link must have asked for a smaller picture for this long before it gets one.
const WIDTH_DOWN_AFTER: Duration = Duration::from_secs(3);
/// A larger picture is worth its keyframe when the screen encoder's quantiser, carried
/// over to that size, comes out at or under this: sharp enough to be worth the pixels.
/// (Measured on game footage through the screen encoder: a still menu sits at the floor,
/// 18, at every size; fast motion at 3 Mb/s at 32 / 35 / 37 / 42 at 960 / 1280 / 1440 /
/// 1920 wide — where the 1920 picture is the *worse* one, by a dB.)
const QP_ROOMY: f64 = 36.0;
/// ... and a picture whose quantiser sits at or over this, frame after frame, is a
/// picture of blocks: the encoder is drowning in pixels it has no bits for.
const QP_DROWNING: f64 = 42.0;
/// How long it must sit there — in frames actually sent, not in time on the clock — before
/// the picture is made smaller.
const DROWNING_FOR: Duration = Duration::from_millis(2500);
/// The quantiser's rise per doubling of the pixels at the same bitrate (same footage:
/// about five, from 960 to 1920 wide). The gap between [`QP_ROOMY`] and [`QP_DROWNING`]
/// is a little over one such doubling, which is what keeps a size just left for drowning
/// from looking roomy the moment it is left, and the reverse.
const QP_PER_DOUBLING: f64 = 5.0;
/// A rung must have fitted for this long before it is taken (down is immediate).
const RUNG_UP_AFTER: Duration = Duration::from_millis(1500);
/// Acknowledged short of what was sent, with nothing waiting and reports arriving, for
/// this long — or three times as long as what is outstanding should take, if that is
/// longer: the tail was lost beyond the transport's reach and is sent again whole.
const TAIL_LOST: Duration = Duration::from_secs(3);
/// Bytes waiting for the far end's decoder past which it is the bottleneck.
const DECODE_QUEUE_HIGH: u32 = 256 * 1024;
/// Verified rate under which the share's own sound is given up for the picture and the
/// voice, and over which it comes back.
const AUDIO_SHED_BELOW: f64 = 180_000.0;
const AUDIO_BACK_ABOVE: f64 = 420_000.0;

/// What the far end measured, as carried by [`super::ControlMsg::VideoAck`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Report {
    /// Which video track `seq` is about ([`CAMERA`] or [`SCREEN`]).
    pub slot: usize,
    /// Every cell of that track up to and including this one has been opened; `None`
    /// if none has yet.
    pub seq: Option<u64>,
    /// How long ago the far end opened it, when the report was not sent at once.
    pub held_ms: u32,
    /// Voice frames opened so far (wrapping).
    pub voice: u32,
    /// Least `arrival − nominal send time` among the voice frames opened since the
    /// previous report, ms on the far end's clock. `None`: there were none.
    pub lo: Option<i32>,
    /// How long since the far end last opened a voice frame, ms. A queue shows here
    /// first: a frame held up cannot report how late it is until it arrives, but the
    /// silence it leaves behind is visible at once.
    pub gap_ms: u32,
    /// Bytes of video waiting for the far end's decoder.
    pub decode_queue: u32,
}

/// A screen frame the encoder made and the caller sent, as [`Path::coded`] is told of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Coded {
    /// Size it was encoded at: its longer side, which is what the capture is asked to
    /// bound (its width, for a landscape screen).
    pub width: u32,
    /// The quantiser of its first slice, read from the bitstream (`super::qp`); `None`
    /// if it could not be.
    pub qp: Option<u8>,
    /// A keyframe: coded to its own rules, and no evidence about the size.
    pub key: bool,
    /// The first frame through an encoder that has just started — new, or restarted for
    /// a new size or rate. Its next few frames are still settling.
    pub opening: bool,
    /// The last frame sent again, unchanged, to sharpen a picture that has stopped moving
    /// (a capture that only hands over frames when something changes). Evidence that the
    /// picture is still; none that the size is too large for it.
    pub refine: bool,
}

/// A hold on sending while it is found out what late voice means, and what is learned
/// during it. It begins with nothing cut; see `judge` for what turns it into a cut.
#[derive(Clone, Copy)]
pub(super) struct Drain {
    /// The verified rate, ceiling and its lifetime as they were when this began — put
    /// back if anything is cut and the lateness turns out not to have been ours.
    pub(super) before: (f64, Option<(f64, Instant)>, Duration),
    /// Since when nothing of ours has been on the path and how long the voice's own
    /// backlog then needs to clear, and the worst the voice has been reported after
    /// that.
    pub(super) silent_since: Option<(Instant, Duration)>,
    pub(super) worst: i32,
    /// The first lateness heard in the current listening window, and when the window
    /// began. A voice that is steadily getting *better* is a backlog still clearing,
    /// and says nothing yet about where it will settle.
    pub(super) window: Option<(Instant, i32)>,
    /// The path carried nothing at all for part of this hold: an outage, which no cut
    /// should be blamed for.
    pub(super) dead: bool,
    /// The rate has been cut for this (and it is not merely a pause to listen) — and
    /// to a figure the link was measured at, rather than by a step for want of one.
    pub(super) cut: bool,
    pub(super) measured: bool,
    /// The lateness that began this was no more than our own video on the path could
    /// account for.
    pub(super) ours: bool,
    /// A rung was on trial when it began — and the rate from before the trial had
    /// really been in use, so that the voice being on time at it meant something.
    pub(super) trial: bool,
    pub(super) proven: bool,
    /// Since when every report has shown the voice late and no less late than the one
    /// before — and how late the last one had it.
    pub(super) late_since: Option<Instant>,
    pub(super) late_last: i32,
    /// Since when, with nothing of ours on the path, the voice has been reported on
    /// time without a break.
    pub(super) on_time_since: Option<Instant>,
    /// It began with the voice *arriving* late, report after report — a queue filling —
    /// rather than with the voice gone missing, which is what a path that stops for a
    /// moment looks like.
    pub(super) began_late: bool,
}

/// A stretch of video timed across the path: so many bytes in so long.
///
/// What that says about the link depends on what the link was doing. With a queue in
/// front of it the whole time, the bytes crossed as fast as the link could carry them,
/// and the figure is the link's capacity. With no queue, they crossed as fast as they
/// were sent, and the figure is only something the link is *at least* capable of. And
/// the two are told apart by the voice: late when the sample was taken *and still late
/// at the next report*, there was a queue throughout. On time at either, there was not —
/// which is the case of a path that stopped for a moment and started again: everything
/// held up arrives at once, the voice with it, and a sample timed across the stop
/// measures the stop.
///
/// That last case is also kept from being sampled in the first place: nothing is timed
/// across a report that showed the voice *missing* ([`Path::gap_at`]). With one
/// exception — once lateness has lasted long enough to be a queue beyond doubt, the
/// gaps in the voice are that queue's own (the voice waiting its turn behind our
/// video), and what crosses between them is the link's rate if anything is.
#[derive(Clone, Copy)]
pub(super) struct Sample {
    pub(super) at: Instant,
    /// Bits per second.
    pub(super) rate: f64,
    /// Crossed faster than timestamps can resolve: a lower bound by construction.
    pub(super) floored: bool,
    /// The voice was on time when this was taken, or at a report since: no queue, so a
    /// lower bound as far as the voice can tell.
    pub(super) calm: bool,
}

/// One frame handed to the pacer and not yet acknowledged in full.
struct Flight {
    first: u64,
    last: u64,
    bytes: u32,
    /// When the pacer released its first cell, and its last; `None` until it has.
    out_first: Option<Instant>,
    out_last: Option<Instant>,
    /// Bytes already counted in a capacity sample, and where the next one starts from.
    credited: u32,
    mark: Option<Instant>,
    /// Bytes already entered in [`Path::credits`].
    counted: u32,
}

/// A stretch of one track's video that has been timed, and is waiting for the other
/// track's account of the same stretch before it says anything about the link.
///
/// The two tracks cross the link together, and each is reported on separately. Timed
/// alone, each would measure *its own part* of the link — and after a stall, when
/// what both had in flight arrives at once, a link carrying 5 Mbit/s between them
/// reads as 2 from one side and 3 from the other. So a sample is of everything that
/// crossed in its stretch, both tracks', and is made once the other's report is in.
#[derive(Clone, Copy)]
pub(super) struct Pending {
    pub(super) start: Instant,
    pub(super) arrived: Instant,
    pub(super) bytes: u32,
    pub(super) solid: bool,
    pub(super) calm: bool,
    pub(super) clean: bool,
    pub(super) at: Instant,
}

struct TrackState {
    ladder: &'static [Rung],
    /// Where on it a track nobody steers sits (see [`SCREEN_UNSTEERED`]).
    blind: usize,
    on: bool,
    rung: usize,
    /// Since when a better rung than the current one has fitted.
    fits_since: Option<Instant>,
    flight: VecDeque<Flight>,
    /// Highest sequence handed to the pacer, and highest acknowledged.
    queued: Option<u64>,
    acked: Option<u64>,
    /// Since when the acknowledged sequence has trailed the sent one with nothing in
    /// flight being worked on. See [`TAIL_LOST`].
    tail_since: Option<Instant>,
    resync: bool,
    last_queued_at: Option<Instant>,
    /// A report about this track has arrived since it was switched on.
    heard: bool,
    /// Highest sequence the pacer has released.
    released: Option<u64>,
}

impl TrackState {
    fn new(ladder: &'static [Rung]) -> TrackState {
        TrackState {
            ladder,
            blind: ladder::unsteered(ladder),
            on: false,
            rung: ladder.len() - 1,
            fits_since: None,
            flight: VecDeque::new(),
            queued: None,
            acked: None,
            tail_since: None,
            resync: false,
            last_queued_at: None,
            heard: false,
            released: None,
        }
    }
}

/// The sender's picture of the path its video takes. One per call, shared by both video
/// tracks — they share the link, so they share what is known about it. See the module
/// docs.
pub struct Path {
    /// The far end reports. False until it says so: an older client never will, and
    /// steering by reports that are not coming would freeze the picture.
    steered: bool,
    /// A report has arrived in this call. A peer that has reported is never treated as
    /// one that cannot, whatever goes quiet later.
    reported: bool,
    /// The rate shown to arrive with the voice on time, bits per second.
    verified: f64,
    /// The rate at which the voice was last made late, when, and for how long that is
    /// to be believed.
    limit: Option<(f64, Instant)>,
    limit_ttl: Duration,
    /// That ceiling was met out of the blue, at a rate that had been fine until then,
    /// and has not been tried against since. See [`Path::try_more`].
    retest: bool,
    /// The link has shown a ceiling at some point in this call.
    met_ceiling: bool,
    /// The rate last tried and refused, when, and for how long the same is not to be
    /// tried again: doubled each time the same trial fails, up to [`LIMIT_TTL_MAX`].
    /// Kept apart from the ceiling above, which is a rate the link was *measured* or
    /// seen at and is in different units from what a trial offers (a trial of a rung
    /// offers the rung and its margin, and sends the rung) — a rung just under a
    /// measured ceiling passing its trial must not make the step above it look untried.
    refused: Option<(f64, Instant)>,
    refused_ttl: Duration,
    /// ... and that step was past the most a share ever had (see `climb::try_more`): it
    /// is not to be reached by the rate rising by itself either (see `judge::raise`).
    refused_extra: bool,
    /// Voice: `(when reported, least arrival offset)` for the baseline, the baseline
    /// itself, and the latest lateness against it with when it was reported.
    lows: VecDeque<(Instant, i32)>,
    base: Option<i32>,
    late: Option<(i32, Instant)>,
    /// How late each of the last few seconds' reports had the voice. What a queue and
    /// what a path's own jitter do to this are different things: a queue is in front
    /// of every frame, so it lifts the *least* of them; jitter comes and goes, and
    /// leaves the least where it was.
    lates: VecDeque<(Instant, i32)>,
    /// Consecutive reports over [`LATE_HIGH`] — and those of them in which the voice
    /// was *arriving* that late, rather than missing.
    over: u8,
    flowing_late: u8,
    /// How long overdue the voice was by the far end's own account in the last report,
    /// ms: frames that have not arrived at all, as against ones arriving late — and
    /// how late the ones that did arrive in it were, if any did.
    overdue: i32,
    arrived_late: Option<i32>,
    /// Reports in a row in which the voice that arrived was not on time (ones in
    /// which none arrived say nothing either way, and leave this as it was).
    arriving_late: u8,
    /// When the voice counter last moved, and its value.
    voice: Option<(u32, Instant)>,
    /// How long the voice had gone without arriving, as of the last report.
    stuck: Duration,
    /// The voice half of the last report taken: its counter, when, and which track's
    /// report it came in. The far end reports once per video track, and says the same
    /// thing about the voice in each.
    voice_read: Option<(u32, Instant, usize)>,
    /// Until when the voice's arrival offsets are not comparable with one another: our
    /// own cadence was restarted, and frames from before and after are still arriving
    /// side by side.
    rebase_until: Option<Instant>,
    /// When a report last showed the voice late.
    late_at: Option<Instant>,
    last_report: Option<Instant>,
    /// When reports were first owed (a frame was queued with none received yet).
    expecting_since: Option<Instant>,
    /// No further cut before this.
    settle_until: Option<Instant>,
    /// Sending is held for a queue to drain. See [`Drain`].
    draining: Option<Drain>,
    /// Since when the voice has been between [`LATE_LOW`] and [`LATE_HIGH`].
    warn_since: Option<Instant>,
    /// Capacity samples. See [`Sample`].
    samples: VecDeque<Sample>,
    /// Per track, a sample still waiting for the other track's report. See [`Pending`].
    pending: [Option<Pending>; 2],
    /// What each report found to have newly arrived: `(when, bytes, track)`.
    credits: VecDeque<(Instant, u32, usize)>,
    /// When each track was last reported on.
    reported_at: [Option<Instant>; 2],
    /// Least time between a frame's last cell leaving and its acknowledgement arriving:
    /// the round trip with nothing queued. `(when, delay)`, minimum over a window.
    echoes: VecDeque<(Instant, Duration)>,
    /// A round trip measured on the control path, until video has measured its own.
    rtt: Option<Duration>,
    /// When the last frame acknowledged in full finished arriving. A frame whose first
    /// cell could have arrived before that was queued behind it, and was delivered
    /// from that moment — not from when it left.
    chain: Option<Instant>,
    /// How late the voice runs on this path with nothing of ours on it, ms. Thresholds
    /// are raised by it: a path that jitters by itself cannot be cured by sending less.
    quiet: f64,
    /// Since when nothing of ours has been on the path.
    unloaded_since: Option<Instant>,
    /// When the path was last seen carrying nothing at all, and since when nothing
    /// has been seen to move on it.
    dead_at: Option<Instant>,
    still_since: Option<Instant>,
    /// When the path was last seen to have stopped for a moment: the voice reported
    /// *missing* — frames not arriving at all — outside a hold already found to be for
    /// a queue, or a report that was itself held up on its way back. Nothing in flight
    /// across it is timed. See [`Sample`].
    gap_at: Option<Instant>,
    /// The lateness in the previous report, if next to nothing of ours was on the path
    /// then.
    idle_late: Option<i32>,
    /// Reports in a row with the voice not on time.
    unclean: u8,
    /// A frame has been acknowledged in full in this call.
    crossed: bool,
    /// The next rung up is being tried: the rate being offered for it, and since when.
    offer: Option<(f64, Instant)>,
    /// When that trial began, what the rungs then in force allowed was actually being
    /// sent. (On a screen that is not moving it is not, and the rate "in force" is a
    /// figure from some earlier time that nothing has put to the link since.)
    offer_proven: bool,
    /// ... and it is of a step past the most a share ever had (see `climb::try_more`).
    offer_extra: bool,
    /// Holds this trial has been left standing through. See `judge`.
    stood: u8,
    /// No new trial before this, and how long that is made next time: the last one
    /// could not be put to use. See [`UNUSED_WAIT`].
    unused_until: Option<Instant>,
    unused_wait: Duration,
    /// How long the voice must have been on time before the next trial, and how long
    /// it has been — in all, since the last time the rate was found wanting, not in
    /// one unbroken stretch: a late moment that passes with nothing cut is no evidence
    /// about the rate, and stops the clock without turning it back. (Turned back, a
    /// path that stalls for a moment more often than this wait is long — and the wait
    /// doubles with every refusal — would never be tried for more at all.)
    trial_wait: Duration,
    waited: Duration,
    /// When that clock was last seen running.
    waiting_at: Option<Instant>,
    /// When a hold last ended with nothing cut and the voice back on time.
    passed_at: Option<Instant>,
    /// Trials passed in a row.
    streak: u32,
    /// No video before this: the link was cut at its floor, where even the least this
    /// can send was too much for it. See [`REST`].
    resting_until: Option<Instant>,
    rest: Duration,
    /// Bytes handed to the pacer lately, and for which track: for telling a rung in
    /// use from an idle one, and how much one track sends alongside the other.
    sent: VecDeque<(Instant, u32, usize)>,
    decode_queue: u32,
    decode_over: u8,
    tracks: [TrackState; 2],
    /// Capture width the link currently allows the screen, when it last changed, and
    /// since when the ladder has wanted a smaller one, or a larger.
    width: u32,
    width_changed: Option<Instant>,
    narrower_since: Option<Instant>,
    wider_since: Option<Instant>,
    /// The last screen keyframe seen: `(width, bytes)`.
    key_seen: Option<(u32, u32)>,
    /// What the screen encoder's quantiser says about the size. See `quant`.
    quant: quant::Quant,
    why: Why,
    /// When the picture was last made smaller for its encoder drowning.
    drowned_at: Option<Instant>,
    /// How fast the screen's source hands over frames. See `source`.
    source: source::Source,
    audio_shed: bool,
    /// The share's own sound is given up until then, whatever the rate: the voice was
    /// late with none of our *video* on the path to account for it — and the share's
    /// sound is the one other thing of ours that is. How long, doubled each time it
    /// has to be done again before a trial has passed.
    audio_rest_until: Option<Instant>,
    audio_rest: Duration,
    /// When a hold that began with the voice arriving late last ended with nothing
    /// cut. (Not [`Path::passed_at`], which every hold sets: a path that stops for a
    /// moment every few seconds is not short of room for the sound.)
    sound_passed_at: Option<Instant>,
}

impl Default for Path {
    fn default() -> Self {
        Path::new()
    }
}

impl Path {
    pub fn new() -> Path {
        Path {
            steered: false,
            reported: false,
            verified: START,
            limit: None,
            limit_ttl: LIMIT_TTL,
            retest: false,
            met_ceiling: false,
            refused: None,
            refused_ttl: LIMIT_TTL,
            refused_extra: false,
            lows: VecDeque::new(),
            base: None,
            late: None,
            lates: VecDeque::new(),
            over: 0,
            flowing_late: 0,
            overdue: 0,
            arrived_late: None,
            arriving_late: 0,
            voice: None,
            stuck: Duration::ZERO,
            voice_read: None,
            rebase_until: None,
            late_at: None,
            last_report: None,
            expecting_since: None,
            settle_until: None,
            draining: None,
            warn_since: None,
            samples: VecDeque::new(),
            pending: [None, None],
            credits: VecDeque::new(),
            reported_at: [None, None],
            echoes: VecDeque::new(),
            rtt: None,
            chain: None,
            quiet: 0.0,
            unloaded_since: None,
            dead_at: None,
            still_since: None,
            gap_at: None,
            idle_late: None,
            unclean: 0,
            crossed: false,
            offer: None,
            offer_proven: false,
            offer_extra: false,
            stood: 0,
            unused_until: None,
            unused_wait: UNUSED_WAIT,
            trial_wait: TRIAL_WAIT,
            waited: Duration::ZERO,
            waiting_at: None,
            passed_at: None,
            streak: 0,
            resting_until: None,
            rest: REST,
            sent: VecDeque::new(),
            decode_queue: 0,
            decode_over: 0,
            tracks: [
                TrackState::new(&CAMERA_LADDER),
                TrackState::new(&SCREEN_LADDER),
            ],
            width: SCREEN_LADDER[SCREEN_LADDER.len() - 1].width,
            width_changed: None,
            narrower_since: None,
            wider_since: None,
            key_seen: None,
            quant: quant::Quant::new(),
            why: Why::Link,
            drowned_at: None,
            source: source::Source::new(None),
            audio_shed: false,
            audio_rest_until: None,
            audio_rest: REST,
            sound_passed_at: None,
        }
    }

    // ── What the caller reads ───────────────────────────────────────────────────────

    /// Is this call's video being steered by the far end's reports at all?
    pub fn steered(&self) -> bool {
        self.steered
    }

    /// The rate shown to arrive with the voice on time, bits per second.
    pub fn verified(&self) -> f64 {
        self.verified
    }

    /// How late the far end last reported the voice, if that is recent.
    pub fn late(&self, now: Instant) -> Option<Duration> {
        self.late
            .filter(|(_, at)| now.saturating_duration_since(*at) < STALE)
            .map(|(ms, _)| Duration::from_millis(ms.max(0) as u64))
    }

    /// How late the voice runs on this path by itself, as far as that has been learned.
    pub fn quiet(&self) -> Duration {
        Duration::from_millis(self.quiet as u64)
    }

    /// The rate the voice was last made late at, while that is still believed.
    pub fn limit(&self, now: Instant) -> Option<f64> {
        self.limit
            .filter(|(rate, at)| {
                now.saturating_duration_since(*at) < self.limit_ttl && *rate >= self.verified
            })
            .map(|(rate, _)| rate)
    }

    /// Bits per second the pacer may release video at; 0 = no pacing (a peer that does
    /// not report gets its video the way it always did).
    pub fn pace(&self, now: Instant) -> u32 {
        if !self.steered {
            return 0;
        }
        // A rung on trial is only on trial if what it needs is allowed to leave.
        let rate = self.verified.max(self.offer.map_or(0.0, |(rate, _)| rate));
        let reach = match self.limit(now) {
            // Under a ceiling that is still believed: up to just short of it.
            Some(limit) => (UNDER_LIMIT * limit / rate).clamp(1.05, REACH),
            // The opening frame of the call's first video: nothing is known, the rate
            // assumed is deliberately tiny, and each part of the frame that arrives
            // clean verifies the pace it travelled at. Twice, so that doubles.
            None if !self.crossed => REACH_OPENING,
            None => REACH,
        };
        (rate * reach).clamp(FLOOR, CEILING * 1.5) as u32
    }

    /// Must the pacer hold what it has? True while a queue is draining.
    pub fn holding(&self) -> bool {
        self.steered && self.draining.is_some()
    }

    /// Should what is waiting to leave be thrown away? Yes when a queue is draining and
    /// what the pacer still holds would take longer than [`ABANDON`] to send even at
    /// the pace just cut to: a frame begun on the link as it was, on a link that is no
    /// longer that. Finishing it would hold the voice late for as long as it took; the
    /// far end is better served by a fresh frame, sized for the link as it is, once
    /// the queue has gone. The caller drops what it holds, calls
    /// [`Path::abandoned`], and makes the next frame of each track a keyframe.
    pub fn should_abandon(&self, backlog: usize, now: Instant) -> bool {
        self.steered
            && self.draining.is_some_and(|drain| drain.cut)
            && Duration::from_secs_f64(backlog as f64 * 8.0 / self.pace(now).max(1) as f64)
                > ABANDON
    }

    /// Everything not yet acknowledged was dropped before it left, or will never be
    /// completed: nothing is in flight any more.
    pub fn abandoned(&mut self) {
        for track in &mut self.tracks {
            track.flight.clear();
            track.acked = track.released;
            track.tail_since = None;
        }
        self.chain = None;
    }

    /// Should the share's own sound be given up for now? It costs as much as the voice
    /// does, constantly, and on a link this small it is the first thing to go.
    ///
    /// And for the length of a listen: while a hold is finding out what the voice does
    /// with nothing of ours on the path, the share's sound is part of "ours". If the
    /// voice comes back only then, and is late again as soon as the sound returns, the
    /// sound is what the link has no room for (see `judge`), and it rests.
    pub fn shed_audio(&self) -> bool {
        self.steered
            && (self.audio_shed
                || self
                    .draining
                    .is_some_and(|drain| drain.silent_since.is_some()))
    }

    /// Whether the next frame of a track must be a keyframe, consumed by asking.
    pub fn take_resync(&mut self, slot: usize) -> bool {
        std::mem::take(&mut self.tracks[slot].resync)
    }

    /// May a new frame of this track be encoded and handed to the pacer, which
    /// currently holds `backlog` bytes of video?
    ///
    /// This is the bound. It must hold whatever else in this file is wrong.
    pub fn may_send(&self, slot: usize, backlog: usize, now: Instant) -> bool {
        if !self.steered {
            return true;
        }
        let track = &self.tracks[slot];
        // Nothing heard about this track yet, or nothing heard lately: the path is not
        // known to be carrying it. One frame goes — the first of a share, and after
        // that one now and then, so a far end that went quiet because it saw nothing
        // sees something — and the rest wait for a report.
        if !track.heard || self.silent(now) {
            return backlog == 0
                && track
                    .last_queued_at
                    .is_none_or(|at| now.saturating_duration_since(at) >= HEARTBEAT);
        }
        if self.draining.is_some()
            || self.resting_until.is_some_and(|until| now < until)
            || self.unseen(now)
        {
            return false;
        }
        let pace = self.pace(now).max(1) as f64;
        Duration::from_secs_f64(backlog as f64 * 8.0 / pace) <= GATE
    }

    /// The state the tests' traces print beside what callers can see.
    #[cfg(test)]
    pub(super) fn inner(&self, now: Instant) -> String {
        format!(
            "offer {:?} wait {:?} streak {} retest {} unclean {} over {}/{} clean {:?} drain {:?}",
            self.offer.map(|(rate, at)| (
                (rate / 1000.0) as u64,
                now.saturating_duration_since(at).as_millis()
            )),
            self.trial_wait.as_secs(),
            self.streak,
            self.retest,
            self.unclean,
            self.over,
            self.flowing_late,
            (
                self.waited.as_millis(),
                self.waiting_at
                    .map(|at| now.saturating_duration_since(at).as_millis())
            ),
            self.draining.map(|d| (d.cut, d.ours, d.trial)),
        )
    }
}

mod climb;
mod judge;
mod ladder;
mod pacer;
mod quant;
mod report;
mod rungs;
mod seed;
mod source;
mod told;
mod unseen;

use ladder::{best_rung, typical_key_bytes, SIZES};
pub use ladder::{Rung, CAMERA_LADDER, SCREEN_LADDER, SCREEN_UNSTEERED};
pub use pacer::Pacer;
pub use rungs::Why;

#[cfg(test)]
mod tests;
