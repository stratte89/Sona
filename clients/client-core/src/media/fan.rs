//! One screen share, encoded once, sent to several viewers — each over its own pair's
//! connection, and all of them through the sharer's one uplink.
//!
//! The group media engine's rate controller: one [`Fan`] per share the
//! engine sends, steering its full-stream encoder and deciding, per viewer, which layer it
//! is sent ([`Layer`]: the full stream H, the thumbnail T, or nothing). The rules were
//! chosen on the link model in `uplink/tests/{mesh,fan,fangates}.rs`, which is where the
//! numbers that chose them are; nothing a 1:1 call runs calls anything here.
//!
//! A 1:1 share is steered by one [`Path`]: the far end reports how late the voice
//! arrives, and the sender paces, gates and climbs by it (see `uplink`). A group share is
//! W such pairs at once, and what is new is only what they have in common: one encoder,
//! so one rung and one width for all of them; and one uplink, so a queue in it makes the
//! voice late on every pair at the same moment. A Fan is a rule over W unchanged `Path`s
//! — each keeps its reports, its pacer, its gate, its trials and its holds — that turns
//! their W opinions into the one encoder's settings. [`Rules::default`] is what the model
//! settled on; [`Rules::designed`], the rules as first proposed, is kept to compare with.
//!
//! * **What a viewer is sent is what it asked for** ([`Fan::want`]: its `want`), unless
//!   its link or the sharer's uplink says otherwise: asked for the full stream it may be
//!   held on the thumbnail (`reduced`, [`Fan::serving`]); asked for nothing, it is sent
//!   nothing.
//! * **Rung and width: the least of the counted viewers'.** A viewer still opening is not
//!   counted (`layers`): it is counted once its `Path` has carried the share's rung for
//!   [`OPEN_MIN`]; one that cannot within [`Rules::open_max`] has failed to open.
//! * **The gate: every counted viewer allows.** (Letting one viewer late alone be passed,
//!   [`Rules::lone_hold`], was tried, and made joins worse.)
//! * **Trials are joint** ([`Trials::Joint`], [`Fan::padding`]): while any counted viewer
//!   tries a rung above the share's, every copy is padded to the rung one step above it.
//!   Per pair, as first designed, each viewer's trial added one copy's step to the uplink
//!   and passed on headroom the others left — viewers' `Path`s claimed several times
//!   their share, and when the share moved up for all of them the uplink overflowed and
//!   every `Path` cut by its own reading of it: 8 rung changes a minute and healthy viewers
//!   moved to thumbnails, on links with nothing wrong.
//! * **A share opening on W viewers asks the uplink for what one 1:1 opening does**
//!   ([`Rules::split_opening`]); a viewer joining later opens **cold**, as a 1:1 share
//!   does ([`Opening::Cold`]): seeded from the others' links it keeps up at once, and one
//!   with a slow downlink of its own has the share poured into it — seconds of its voice.
//! * **What is evidence about one viewer's link** ([`Rules::evidence`]): a trial of its own
//!   refused while nobody else was late. A queue in the shared uplink makes everyone late;
//!   a viewer merely holding the others down, because another viewer's `Path` claims more
//!   than the share has carried for all, shows nothing of the kind. Moving a viewer to
//!   thumbnails for holding the others [`Rules::drag_rungs`] down for [`Rules::drag_for`],
//!   or for being under the bottom rung for [`Rules::floor_for`], needs it — and "nobody
//!   else was late" is read off their voice, not their holds ([`Rules::evidence_late`]).
//! * **Every copy queuing in the sharer's uplink at once** is cut to its share of what the
//!   uplink was measured to carry meanwhile ([`Rules::collapse`]): no `Path` sees more than
//!   its own copy's part of that queue, and none cuts for it by itself.
//! * **Everyone under the bottom rung at once is the sharer's uplink**
//!   ([`Rules::starve`]) — on evidence ([`Rules::starve_evidence`]): the uplink measured
//!   short of the bottom rung for every copy, and still so when the bottom rung is tried. The
//!   full stream is refused to all of them ([`Fan::starved`], the sharer's "your connection
//!   can't carry your share to N people"), and tried again after [`Rules::retry_after`],
//!   doubling.
//! * **Thumbnails** (`thumbs`) are spread over their second and thinned while every pair's
//!   voice is late together ([`Rules::stagger`], [`Rules::thumb_gate`]): a thumbnail a
//!   second, timed by its own pair's `Path` while nothing else of the share is on the
//!   uplink, reads the whole uplink as that pair's own.
//! * **One encoder's news to every viewer**: what the quantiser says ([`Path::coded`]),
//!   that the source handed over a frame ([`Path::fresh`]). **Keyframes**: one viewer
//!   losing its place forces one for all, at most every [`Rules::key_every`].
//! * **Back on the full stream**, one viewer at a time, after [`Rules::retry_after`],
//!   doubling while retries fail ([`Rules::forgive`]), opening as a joiner does
//!   ([`Rules::retry_cold`]).
//! * **An opening that falls behind its own pace is not a failed opening**
//!   ([`Rules::own_pace`]): the share does not wait for an opening viewer, and a cold
//!   `Path` behind a small keyframe climbs slower than the share comes; nothing pushed back
//!   on its link, so it opens again from the next keyframe on the `Path` it has.
//! * **A viewer whose leg drops and comes back is the same viewer** (`audience`): what the
//!   Fan decided about it stands — moved to thumbnails, waiting to be retried, the share
//!   refused to as many — and only its link is learned afresh.
//!
//! How the engine drives one, per tick and per frame, is at [`Fan`].

use std::time::{Duration, Instant};

use super::uplink::{Coded, Path, Rung, Why, SCREEN, SCREEN_LADDER};

/// Which of a share's streams a viewer is sent: the one type for it, on the wire
/// (`want`/`serving`), at the engine's seam and in here.
pub use crate::groupshare::api::Layer;

/// How far back a viewer's being late alone counts as evidence about its own link.
pub const LONE_RECENT: Duration = Duration::from_secs(60);
/// A hold is a viewer's alone if no other counted viewer held from this long before it
/// began until this long after it ended. (Reports from members at different distances
/// reach the sharer up to a report interval and a round trip apart: a queue in the
/// uplink starts every viewer's hold within that, not at one instant.)
const SHARED_WITHIN: Duration = Duration::from_millis(500);
/// The others' voice at least this late, and at least half as late as a viewer's own,
/// through its hold or its opening: a queue in front of everyone's voice, the uplink's —
/// shared trouble, whether or not their `Path`s held ([`Rules::evidence_late`]).
const OTHERS_LATE: Duration = Duration::from_millis(40);
/// A hold that begins this soon after the viewer's `Path` was trying a rung is that
/// trial refused.
const TRIED_WITHIN: Duration = Duration::from_millis(250);
/// A hold of a viewer's own — nobody else held or was as late — that has lasted this long
/// is evidence about its link, trial or not ([`Rules::lone_long`]).
const LONE_LONG: Duration = Duration::from_secs(3);
/// A counted viewer holding alone this long is moved to thumbnails ([`Rules::stuck`]).
const STUCK_FOR: Duration = Duration::from_secs(5);
/// [`Rules::alone_often`]: time held alone fills a viewer's bucket, the clock drains it at
/// this share of its own rate, and a bucket this full moves the viewer. (Alone nine-tenths
/// of the time: moved 12.5 s in; half the time or less: never.)
const ALONE_LEAK: f64 = 0.5;
const ALONE_OFTEN: Duration = Duration::from_secs(5);

/// What the bottom rung needs of a `Path`'s verified rate (the rung over `USE`).
fn floor_rate() -> f64 {
    SCREEN_LADDER[SCREEN_LADDER.len() - 1].bitrate as f64 / USE
}

/// Share of a `Path`'s verified rate its rungs may ask for (`uplink`'s `USE`).
const USE: f64 = 0.85;
/// A copy of the full stream whose oldest waiting frame is this old is thrown away and
/// its viewer resynchronised — if nothing else bounds it: a viewer still opening, or
/// one the gate has let the others pass ([`Rules::lone_hold`]). (A counted viewer's
/// backlog is bounded by the gate, and its `Path` throws away what a collapse strands.)
const BEHIND: Duration = Duration::from_secs(2);
/// A thumbnail about this often to each viewer of them — and, while the uplink is seen
/// to queue, half as often for each second it does, down to [`THUMB_SLOWEST`].
const THUMB_EVERY: Duration = Duration::from_secs(1);
const THUMB_SLOWEST: Duration = Duration::from_secs(8);
/// Voice this late on *every* pair at once is a queue in the sharer's uplink (one in a
/// viewer's downlink delays that viewer's voice only), ms; and this long with every
/// pair under the lower figure is the uplink clear again.
const UPLINK_QUEUED: u64 = 60;
const UPLINK_CLEAR: u64 = 20;
const UPLINK_CLEAR_FOR: Duration = Duration::from_secs(10);
/// See [`Viewer::reopen`]: how long nobody must have held, and how many times a viewer
/// is opened again before it is moved to thumbnails all the same.
const CALM: Duration = Duration::from_secs(2);
const REOPENS: u8 = 2;
/// ... with [`Rules::reopen_more`].
const REOPENS_MORE: u8 = 4;
/// A viewer joining the full stream is counted no sooner than this: long enough for a
/// few reports to have shown what its link does with the share. (Its `Path` may say at
/// once that it carries the share's rung — from what it learned on thumbnails, which
/// it timed while nothing else of the share was on the uplink — and be wrong.)
const OPEN_MIN: Duration = Duration::from_secs(3);
/// See [`Rules::forgive_sooner`]: counted on the full stream this long, a viewer moved
/// again is moved for something new, and waits no longer than a first retry does.
pub const FORGIVEN_AFTER: Duration = Duration::from_secs(30);
/// A viewer whose leg dropped is remembered this long (see `audience`): a pair recovers
/// within a few seconds (the owner re-offers after a 2 s grace), and the page keeps the
/// viewer's pick about as long.
pub const REJOIN_MEMORY: Duration = Duration::from_secs(30);
/// See [`Rules::starve_patient`]: as long as a 1:1 share is given to find its way back
/// after a dip (`uplink/tests/events.rs`, `BACK_WITHIN`). A `Path` that met its floor in a
/// dip waits up to half a minute between trials (each refusal in the dip doubled it), so a
/// share at the bottom after a three-second dip is at the bottom for most of a minute.
pub const DIP_GRACE: Duration = Duration::from_secs(90);

/// One viewer of the share: the pair's `Path`, and where the Fan has it.
pub struct Viewer {
    pub id: u32,
    pub path: Path,
    /// What it is sent ...
    layer: Layer,
    /// ... and what it asked for (its last `want` applied).
    wanted: Layer,
    /// On the full layer since then, and not yet counted.
    opening: Option<Instant>,
    /// Sent nothing of the full stream until a keyframe: it has just joined it, or what
    /// it was sent was thrown away.
    keyless: bool,
    /// Since when it has held the others [`Rules::drag_rungs`] down.
    dragging_since: Option<Instant>,
    /// Since when its `Path` has had less than the bottom rung needs.
    floor_since: Option<Instant>,
    /// When a trial of its own last ended in a hold that no other counted viewer held
    /// during (see [`SHARED_WITHIN`]): the next step refused by its link alone. A queue in
    /// the shared uplink never makes anyone late alone; and a viewer merely holding the
    /// others down — because another's `Path` claims more than the share has ever
    /// carried for everyone — shows nothing of the kind: its own trials pass, or fail
    /// with everyone.
    lone_at: Option<Instant>,
    /// The hold it is in or has just ended — `(began, ended)` — whether anyone else held
    /// in its window, and whether it began with a trial of its own being refused.
    hold: Option<(Instant, Option<Instant>)>,
    shared: bool,
    hold_trial: bool,
    /// When its `Path` was last seen trying a rung.
    tried_at: Option<Instant>,
    /// When it was last seen holding.
    held_at: Option<Instant>,
    /// Its bucket of time held alone, and when it was last filled or drained
    /// ([`Rules::alone_often`]).
    alone: Duration,
    alone_at: Option<Instant>,
    /// Moved to the thumbnail on evidence about its own link: its holds there are its own,
    /// and pause nobody else's thumbnails ([`Rules::alone_often`]).
    own_link: bool,
    /// Its voice's worst lateness and the other counted viewers' worst, ms, through its
    /// current hold and through its opening ([`Rules::evidence_late`]).
    hold_late: (u64, u64),
    open_late: (u64, u64),
    /// Moved to the thumbnail layer until then.
    retry_at: Option<Instant>,
    backoff: Duration,
    /// Counted on the full layer since then ([`Rules::forgive`]).
    full_since: Option<Instant>,
    /// When it was last sent a thumbnail, and how often its own link lets them go.
    thumb_at: Option<Instant>,
    thin: thumbs::Thin,
    /// The gate let the others pass it since its pacer was last empty.
    passed: bool,
    /// What its `Path` had been shown to carry, the last time it was on the full stream.
    before: Option<f64>,
    /// Its `Path` has been timing thumbnails since it was last on the full stream.
    taught: bool,
    /// Its opening failed while the others held too, and it opens again with a new
    /// `Path` once nobody has held for [`CALM`]; and how often that has been done.
    reopen: bool,
    reopened: u8,
    /// Its `Path` has held in this opening: its link (or the uplink) pushed back.
    open_held: bool,
    /// Copies of this opening thrown away that its own pace explains ([`Rules::own_pace`]),
    /// and in all.
    paced: u8,
    pub paced_out: u32,
    /// How many copies of the full stream were on the uplink when its `Path`'s rate last
    /// rose, and that rate (see `fair`).
    rose_with: usize,
    rose_beside: f64,
    last_verified: f64,
    /// Times it was moved to the thumbnail layer, and times its copy was thrown away.
    pub demoted: u32,
    pub abandoned: u32,
}

/// A `Path` for a pair as cold as a new share's: what the model-only rules
/// ([`Rules::stage0`]) opened a viewer again with. (Nothing it learned is kept — not even
/// the round trip, which its own video measures again within a frame or two.)
pub(super) fn cold(path: &Path, now: Instant) -> Path {
    let mut fresh = Path::new();
    if path.steered() {
        fresh.peer_reports(None);
    }
    fresh.track(SCREEN, true, now);
    fresh
}

/// The same, keeping the round trip measured on the pair's control path
/// ([`Path::round_trip`]): what the engine knows of a pair when it opens a share on it.
pub(super) fn cold_known(path: &Path, now: Instant) -> Path {
    let mut fresh = Path::new();
    if path.steered() {
        fresh.peer_reports(path.round_trip());
    }
    fresh.track(SCREEN, true, now);
    fresh
}

impl Viewer {
    fn new(id: u32, path: Path, rules: &Rules) -> Viewer {
        Viewer {
            id,
            last_verified: path.verified(),
            path,
            layer: Layer::None,
            wanted: Layer::None,
            opening: None,
            keyless: true,
            dragging_since: None,
            floor_since: None,
            lone_at: None,
            hold: None,
            shared: false,
            hold_trial: false,
            tried_at: None,
            held_at: None,
            alone: Duration::ZERO,
            alone_at: None,
            own_link: false,
            hold_late: (0, 0),
            open_late: (0, 0),
            retry_at: None,
            backoff: rules.retry_after,
            full_since: None,
            thumb_at: None,
            thin: thumbs::Thin::new(),
            passed: false,
            before: None,
            taught: false,
            reopen: false,
            reopened: 0,
            open_held: false,
            paced: 0,
            paced_out: 0,
            rose_with: 0,
            rose_beside: 0.0,
            demoted: 0,
            abandoned: 0,
        }
    }

    /// What it is sent: the full stream, the thumbnail, or nothing.
    pub fn layer(&self) -> Layer {
        self.layer
    }

    /// What it asked for.
    pub fn wanted(&self) -> Layer {
        self.wanted
    }

    /// On the full stream and not yet counted.
    pub fn opening(&self) -> bool {
        self.opening.is_some()
    }

    /// Waiting for a keyframe before it is sent anything of the full stream.
    pub fn keyless(&self) -> bool {
        self.keyless
    }

    /// Asked for the full stream, held on the thumbnail.
    pub fn reduced(&self) -> bool {
        self.wanted == Layer::Full && self.layer != Layer::Full
    }

    /// When it is next tried on the full stream, if it was moved off it.
    pub fn retry_at(&self) -> Option<Instant> {
        self.retry_at.filter(|_| self.layer == Layer::Thumb)
    }
}

/// The share's decisions over its viewers.
///
/// **How the engine drives one** (all times are the engine's clock, handed in):
///
/// * The share starts: [`Fan::open`] with every capable viewer's pair `Path` and what each
///   asked for. A viewer arriving later (a member joining, a leg coming back):
///   [`Fan::join`]. A viewer's `want`: [`Fan::want`]. A leg ending: [`Fan::leave`] (or
///   [`Fan::forget`] when the member is known to have left the call). The share stops:
///   [`Fan::close`] hands the `Path`s back for the next share.
/// * Each pair's `Path` is the Fan's ([`Fan::path_mut`]): reports, cells queued and
///   released go to it there, as in a 1:1 call.
/// * Every encode tick (10 ms): [`Fan::tick`] with each pair's video backlog and how much
///   of the last half second its sender waited on the transport.
/// * The full stream's encoder: aims at [`Fan::rung`] (or [`Fan::band`] for one that
///   restarts to change rate) and [`Fan::width`]; asks the capture for [`Fan::cadence`];
///   encodes a frame only if [`Fan::may_encode`]; makes it a keyframe if [`Fan::take_key`];
///   tells [`Fan::fresh`] of every captured frame and [`Fan::encoder_keeps_up`] what its
///   governor says. A frame encoded: each viewer it [`Fan::route`]s to gets a copy padded
///   to [`Fan::padding`], sealed and queued; then [`Fan::coded`] with whom it went to. The
///   share's sound goes to whom [`Fan::sound`] says.
/// * Each pair's pacer, every tick: [`Fan::should_abandon`] → drop what it holds,
///   [`Fan::abandoned`].
/// * Thumbnails: to each viewer [`Fan::thumb_due`], then [`Fan::thumb_sent`].
/// * What to tell people: [`Fan::serving`] per viewer (→ `serving`), [`Fan::audience`]
///   (→ `GroupMediaEvent::Viewers`), [`Fan::starved`] (→ "your connection can't carry your
///   share"); [`Fan::diag`] for the log. A viewer's `KeyframeReq`: [`Fan::key_request`].
pub struct Fan {
    rules: Rules,
    viewers: Vec<Viewer>,
    /// Viewers whose leg dropped, and when (see `audience`).
    gone: Vec<(Viewer, Instant)>,
    /// The full stream's rung on [`SCREEN_LADDER`], and its width.
    rung: usize,
    width: u32,
    /// A keyframe is owed, and when the last forced one went.
    key_owed: bool,
    last_key: Option<Instant>,
    /// A joiner's opening failed for the uplink's want of room (see [`Rules::make_room`]).
    room_owed: bool,
    /// Since when every counted viewer has had less than the bottom rung needs: the
    /// sharer's uplink cannot carry the share to this many.
    starved_since: Option<Instant>,
    /// The full stream was refused for that, to this many viewers, then: nobody is put
    /// back on it while as many are watching, until [`Rules::retry_max`] has passed.
    refused: Option<(usize, Instant)>,
    /// When every counted viewer was last over the floor together.
    carried_at: Option<Instant>,
    /// When a thumbnail last went to anyone, and how often they go now.
    thumb_at: Option<Instant>,
    thin: thumbs::Thin,
    /// The uplink seen queuing under every copy, and what that measured (`collapse`).
    uplink: collapse::Uplink,
}

impl Fan {
    pub fn new(rules: Rules) -> Fan {
        Fan {
            rules,
            viewers: Vec::new(),
            gone: Vec::new(),
            rung: SCREEN_LADDER.len() - 1,
            width: SCREEN_LADDER[SCREEN_LADDER.len() - 1].width,
            key_owed: false,
            last_key: None,
            room_owed: false,
            starved_since: None,
            refused: None,
            carried_at: None,
            thumb_at: None,
            thin: thumbs::Thin::new(),
            uplink: collapse::Uplink::default(),
        }
    }

    pub fn rules(&self) -> Rules {
        self.rules
    }

    pub fn viewer(&self, id: u32) -> Option<&Viewer> {
        self.viewers.iter().find(|v| v.id == id)
    }

    pub fn viewers(&self) -> impl Iterator<Item = &Viewer> {
        self.viewers.iter()
    }

    /// A viewer's pair `Path`, to tell it what the pair's leg learns: reports
    /// ([`Path::report`]), cells queued and released — of the full stream and of
    /// thumbnails alike.
    pub fn path_mut(&mut self, id: u32) -> Option<&mut Path> {
        self.viewers
            .iter_mut()
            .find(|v| v.id == id)
            .map(|v| &mut v.path)
    }

    /// The full stream's rung, and where it is on the ladder.
    pub fn rung(&self) -> Rung {
        SCREEN_LADDER[self.rung]
    }

    pub fn rung_index(&self) -> usize {
        self.rung
    }

    /// The operating point standing for the rung, for an encoder that restarts to change
    /// its rate ([`Path::band`]): the binding viewer's.
    pub fn band(&self) -> Rung {
        let counted = self.counted_ids();
        self.viewers
            .iter()
            .filter(|v| counted.contains(&v.id))
            .max_by_key(|v| v.path.rung_index(SCREEN))
            .map_or(self.rung(), |v| v.path.band(SCREEN))
    }

    /// The capture width the full stream is encoded at.
    pub fn width(&self) -> u32 {
        self.width
    }

    /// The counted viewer whose `Path` allows the narrowest picture: whose account of the
    /// size ([`Path::width_why`], [`Path::qp`], [`Path::sized_by_qp`]) is the share's.
    fn narrowest(&self) -> Option<&Viewer> {
        let counted = self.counted_ids();
        self.viewers
            .iter()
            .filter(|v| counted.contains(&v.id))
            .min_by_key(|v| v.path.width())
    }

    /// Why [`Fan::width`] is what it is.
    pub fn width_why(&self) -> Why {
        self.narrowest().map_or(Why::Link, |v| v.path.width_why())
    }

    /// The encoder's quantiser, smoothed, and whether the size is being chosen by it
    /// (every full viewer's `Path` is told the same frames: the narrowest one's).
    pub fn qp(&self) -> Option<f64> {
        self.narrowest().and_then(|v| v.path.qp())
    }

    pub fn sized_by_qp(&self) -> Option<bool> {
        self.narrowest().and_then(|v| v.path.sized_by_qp())
    }

    /// Is the full stream steered at all — does any viewer counted on it report? (Every
    /// member with the engine does; `false` only with nobody on the full stream, when
    /// nothing is encoded for it either.)
    pub fn steered(&self) -> bool {
        let counted = self.counted_ids();
        self.viewers
            .iter()
            .any(|v| counted.contains(&v.id) && v.path.steered())
    }

    /// Has the sharer's uplink been shown unable to carry even the bottom rung to every
    /// viewer? (The sharer's "your connection can't carry your share to N people".)
    pub fn starved(&self) -> bool {
        self.starved_since.is_some() || self.refused.is_some()
    }

    /// Viewers whose opinion sets the rung and whose gate holds the encoder: those on the
    /// full layer and done opening — or, while none is, every one on it (a share that has
    /// just begun opens on all of them at once, as a 1:1 share opens on its one).
    fn counted_ids(&self) -> Vec<u32> {
        let full = || self.viewers.iter().filter(|v| v.layer == Layer::Full);
        let settled: Vec<u32> = full()
            .filter(|v| v.opening.is_none())
            .map(|v| v.id)
            .collect();
        if settled.is_empty() {
            full().map(|v| v.id).collect()
        } else {
            settled
        }
    }

    /// Does this viewer's opinion set the rung, and its gate hold the encoder?
    pub fn counted(&self, id: u32) -> bool {
        self.counted_ids().contains(&id)
    }

    /// Re-evaluate on the clock (every encode tick): every viewer's `Path`, then who is
    /// counted, the rung and width, who is moved between layers, how often thumbnails go.
    /// `backlog`: a viewer's video waiting in its pair's pacer, bytes; `blocked`: the share
    /// of the last half second that pacer spent waiting on the transport (0..=1).
    pub fn tick(
        &mut self,
        backlog: impl Fn(u32) -> usize,
        blocked: impl Fn(u32) -> f32,
        now: Instant,
    ) {
        for v in &mut self.viewers {
            v.path.tick(backlog(v.id), blocked(v.id), now);
            if v.layer == Layer::Full && v.path.take_resync(SCREEN) {
                v.keyless = true;
                self.key_owed = true;
            }
        }
        self.gone
            .retain(|(_, at)| now.saturating_duration_since(*at) < REJOIN_MEMORY);
        self.note_rises();
        self.settle_openings(now);
        self.make_room(now);
        self.mark_lone(now);
        self.watch_uplink(now);
        self.pace_thumbs(now);
        self.demote_and_retry(now);
        self.decide();
    }

    /// The rung and width: the least of the counted viewers'.
    fn decide(&mut self) {
        let counted = self.counted_ids();
        let paths = || {
            self.viewers
                .iter()
                .filter(|v| counted.contains(&v.id))
                .map(|v| &v.path)
        };
        if let Some(rung) = paths().map(|p| p.rung_index(SCREEN)).max() {
            // ... and no better than the uplink has been shown to carry for as many copies
            // as go now (see `fair`): a viewer opening on the full stream is one more copy,
            // and the share makes room for it rather than leave it to fail its opening
            // behind the others' rate.
            let cap = self.fair_index().filter(|_| self.rules.fair_encoder);
            let mut rung = rung.max(cap.unwrap_or(0));
            // ... and no higher than it is while a viewer moved off it is tried again
            // ([`Rules::hold_for_retry`]).
            if self.rules.hold_for_retry && self.retry_opening() {
                rung = rung.max(self.rung);
            }
            self.rung = rung;
        }
        if let Some(width) = paths().map(|p| p.width()).min() {
            self.width = width;
        }
    }

    /// Is a viewer that was moved off the full stream opening on it again, on a share
    /// others are counted on?
    fn retry_opening(&self) -> bool {
        let full = || self.viewers.iter().filter(|v| v.layer == Layer::Full);
        full().any(|v| v.opening.is_none()) && full().any(|v| v.opening.is_some() && v.demoted > 0)
    }

    /// May the next frame of the full stream be encoded, with each viewer's pacer
    /// holding `backlog(id)` bytes? (Ask only with a frame ready to go.)
    pub fn may_encode(&mut self, backlog: impl Fn(u32) -> usize, now: Instant) -> bool {
        let counted = self.counted_ids();
        let mut refusing = Vec::new();
        let mut clean = 0;
        for v in self.viewers.iter().filter(|v| counted.contains(&v.id)) {
            if v.path.may_send(SCREEN, backlog(v.id), now) {
                clean += 1;
            } else {
                refusing.push(v);
            }
        }
        let passed = match refusing.as_slice() {
            [] => return true,
            // One alone, and holding (not merely behind its pace), with every other clean:
            // its own link's trouble. Its copy waits in its own pacer.
            [one] if self.rules.lone_hold && clean >= 1 && one.path.holding() => one.id,
            _ => return false,
        };
        if let Some(v) = self.viewers.iter_mut().find(|v| v.id == passed) {
            v.passed = true;
        }
        true
    }

    /// Must the frame about to be encoded be a keyframe for some viewer's sake — one new
    /// to the full stream, one whose copy was thrown away, one whose decoder asked? At
    /// most one every [`Rules::key_every`]; every reason meanwhile is served by the same
    /// one. Consumed.
    pub fn take_key(&mut self, now: Instant) -> bool {
        let due = self
            .last_key
            .is_none_or(|at| now.saturating_duration_since(at) >= self.rules.key_every);
        if self.key_owed && due {
            self.key_owed = false;
            self.last_key = Some(now);
            return true;
        }
        false
    }

    /// A viewer's decoder lost its place (its `KeyframeReq`): a keyframe is owed (see
    /// [`Fan::take_key`]).
    pub fn key_request(&mut self, id: u32) {
        if self.viewer(id).is_some_and(|v| v.layer == Layer::Full) {
            self.key_owed = true;
        }
    }

    /// Is this viewer sent the full-stream frame being encoded — a keyframe or not? A
    /// keyframe ends its wait for one.
    pub fn route(&mut self, id: u32, key: bool) -> bool {
        let Some(v) = self.viewers.iter_mut().find(|v| v.id == id) else {
            return false;
        };
        if v.layer != Layer::Full || v.reopen {
            return false;
        }
        if key {
            v.keyless = false;
        }
        !v.keyless
    }

    /// What this viewer's copy of the full stream is to be padded up to, bits per
    /// second; 0 = as it is.
    ///
    /// [`Trials::PerPair`]: its own `Path`'s trial. [`Trials::Joint`]: while any counted
    /// viewer tries a rung above the one the share is encoded at, every counted copy is
    /// padded to the rung one step above it — never more: what the uplink would carry
    /// if the encoder moved up is what is tried, and a viewer whose own opinion is
    /// already above that is not let try further on the others' behalf.
    pub fn padding(&self, id: u32) -> u32 {
        let Some(v) = self.viewer(id) else { return 0 };
        if v.layer != Layer::Full {
            return 0;
        }
        let own = v.path.padding(SCREEN);
        if self.rules.trials == Trials::PerPair || self.rung == 0 {
            return own;
        }
        let counted = self.counted_ids();
        if !counted.contains(&id) {
            return own;
        }
        let above = self.viewers.iter().any(|o| {
            counted.contains(&o.id)
                && o.path.padding(SCREEN) > 0
                && o.path.rung_index(SCREEN) < self.rung
        });
        if above {
            SCREEN_LADDER[self.rung - 1].bitrate
        } else {
            own
        }
    }

    /// The encoder made a frame and it was sent to every viewer [`Fan::route`] said: what
    /// its quantiser says, to each of them.
    pub fn coded(&mut self, frame: Coded, sent_to: &[u32], now: Instant) {
        for v in self.viewers.iter_mut().filter(|v| sent_to.contains(&v.id)) {
            v.path.coded(frame, now);
        }
    }

    /// The capture handed over a new frame: every full viewer's `Path` counts it.
    pub fn fresh(&mut self, now: Instant) {
        for v in self.viewers.iter_mut().filter(|v| v.layer == Layer::Full) {
            v.path.fresh(SCREEN, now);
        }
    }

    /// The encoder's governor: can it take frames at the rungs at thirty a second, at
    /// this size? Told to every full viewer's `Path` (one encoder).
    pub fn encoder_keeps_up(&mut self, keeps_up: bool) {
        for v in self.viewers.iter_mut().filter(|v| v.layer == Layer::Full) {
            v.path.encoder_keeps_up(SCREEN, keeps_up);
        }
    }

    /// The frame rate to ask of the capture: the most any counted viewer's `Path` asks.
    pub fn cadence(&self) -> f32 {
        let counted = self.counted_ids();
        self.viewers
            .iter()
            .filter(|v| counted.contains(&v.id))
            .map(|v| v.path.cadence(SCREEN))
            .fold(SCREEN_LADDER[self.rung].fps, f32::max)
    }

    /// Should what waits in this viewer's pacer — `backlog` bytes, the oldest of it
    /// queued at `oldest` — be thrown away? Its `Path` says so (a link that collapsed
    /// under a frame), or nothing bounds its queue and the copy is [`BEHIND`].
    pub fn should_abandon(
        &mut self,
        id: u32,
        backlog: usize,
        oldest: Option<Instant>,
        now: Instant,
    ) -> bool {
        let counted = self.counted(id);
        let Some(v) = self.viewers.iter_mut().find(|v| v.id == id) else {
            return false;
        };
        if backlog == 0 {
            v.passed = false;
        }
        let unbounded = v.layer == Layer::Full && (!counted || v.passed);
        let behind = oldest.is_some_and(|at| now.saturating_duration_since(at) > BEHIND);
        v.path.should_abandon(backlog, now) || (unbounded && behind)
    }

    /// The caller threw away what waited for this viewer. It waits for a keyframe — and
    /// if it was still opening, it has shown it cannot carry the share: thumbnails.
    /// Unless the others held too while it opened: then it was the uplink making room
    /// for one more viewer, which the others' `Path`s are already doing, and it opens
    /// again from a keyframe. Or, not that, its own pace explains it ([`Rules::own_pace`]):
    /// nothing pushed back on its `Path`, which had simply not climbed to the share's rate
    /// yet — it goes on opening from the next keyframe.
    pub fn abandoned(&mut self, id: u32, now: Instant) {
        let rules = self.rules;
        let others = self
            .viewers
            .iter()
            .filter(|o| o.layer == Layer::Full && o.id != id)
            .count();
        let since = self.viewer(id).and_then(|v| v.opening).unwrap_or(now);
        let shared = self.viewers.iter().any(|o| {
            o.id != id && o.layer == Layer::Full && o.held_at.is_some_and(|at| at >= since)
        });
        let Some(v) = self.viewers.iter_mut().find(|v| v.id == id) else {
            return;
        };
        v.path.abandoned();
        v.abandoned += 1;
        if v.layer != Layer::Full {
            return;
        }
        let stranded = v.keyless;
        v.keyless = true;
        if v.opening.is_some() && others > 0 {
            if stranded && rules.stranded_once {
                // Nothing of the full stream has gone to it since it last waited for a
                // keyframe: what is thrown away now was stranded then — the same event, judged
                // already. (A `Path` that collapsed under a backlog says so every tick until
                // the send task has dropped it.)
                self.key_owed = true;
                return;
            }
            let shared = shared && (!rules.evidence_late || layers::as_late(v.open_late));
            if !shared && v.own_pace(&rules, now) {
                // Its pace, not its link: it waits for the next keyframe on the `Path` it has.
                // (The uplink making room — the others held, as late — is the reopening's.)
                v.paced += 1;
                v.paced_out += 1;
                self.key_owed = true;
                return;
            }
            self.room_owed |= Self::failed_opening(v, shared, &rules, now);
        } else {
            self.key_owed = true;
        }
    }

    /// Is the share's own sound sent to this viewer? Only with the full stream, and only
    /// while its `Path` has not given it up.
    pub fn sound(&self, id: u32) -> bool {
        self.viewer(id)
            .is_some_and(|v| v.layer == Layer::Full && !v.path.shed_audio())
    }

    /// The counted viewer holding every other down — its rung under all of theirs — if
    /// one is. (What the model calls dragging.)
    pub fn binding(&self) -> Option<u32> {
        let counted = self.counted_ids();
        let mut rungs: Vec<(usize, u32)> = self
            .viewers
            .iter()
            .filter(|v| counted.contains(&v.id))
            .map(|v| (v.path.rung_index(SCREEN), v.id))
            .collect();
        rungs.sort_unstable();
        match rungs.as_slice() {
            [.., (second, _), (last, id)] if last > second => Some(*id),
            _ => None,
        }
    }
}

mod audience;
mod collapse;
mod diag;
mod fair;
mod layers;
mod rules;
mod thumbs;

pub use audience::Audience;
pub use diag::{FanDiag, ViewerDiag};
pub use rules::{Opening, Rules, Trials};

#[cfg(test)]
mod tests;
