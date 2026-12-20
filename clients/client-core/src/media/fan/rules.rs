//! The knobs of the Fan's rules: what the model alone settled on, what running the real
//! engine added, and what was tried and left off — each kept so the surveys can compare.

use std::time::Duration;

/// How a viewer's trial of the next rung is sent. See [`Fan::padding`](super::Fan::padding).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trials {
    /// Each viewer's copy is padded to its own `Path`'s trial, and only its own: the
    /// rule as first proposed. Tests one pair's link and one pair's share of the uplink.
    PerPair,
    /// A viewer trying a rung above the encoder's has *every* full copy padded to it:
    /// what the uplink would carry if the encoder moved up is what is tried.
    Joint,
}

/// What a viewer joining the full layer starts from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Opening {
    /// A `Path` as new as a 1:1 share's: it learns its link from its first frames.
    Cold,
    /// A `Path` told at once that its link carries what the others' do (see
    /// [`Path::seed`](super::Path::seed)).
    Seeded,
}

/// The knobs the model turns. [`Rules::designed`] is the rules as first proposed;
/// [`Rules::default`] is what the model settled on.
#[derive(Debug, Clone, Copy)]
pub struct Rules {
    pub trials: Trials,
    pub opening: Opening,
    /// A viewer holding the others this many rungs down ...
    pub drag_rungs: usize,
    /// ... for this long is moved to the thumbnail layer.
    pub drag_for: Duration,
    /// So is one whose `Path` has had less than the bottom rung needs for this long.
    pub floor_for: Duration,
    /// Both of those only on the viewer's own evidence: a trial of its own refused while
    /// no other viewer was late, within [`LONE_RECENT`](super::LONE_RECENT) (and the floor rule only while
    /// not every viewer is under the floor: that is [`Rules::starve`]'s). Without it, a
    /// queue in the uplink — which makes every viewer late at once, and leaves each
    /// `Path` cut by its own reading of it — moves viewers whose links are fine; and so
    /// does another viewer's `Path` claiming more than the share carries for everyone.
    pub evidence: bool,
    /// "Holding the others down" is measured against what the others' `Path`s have been
    /// shown to carry *with as many copies on the uplink as now* (`fair`): a `Path` that
    /// learned its rate while fewer viewers watched claims the uplink's room for them,
    /// and a viewer that joined since looked slow beside it ([`Rules::stage0`]: one join in
    /// 36 moved a healthy joiner to thumbnails for a minute that way).
    pub fair_cap: bool,
    /// ... and so is the share's rung: no better than that estimate (see `fair`).
    pub fair_encoder: bool,
    /// Evidence about one viewer's link ([`Rules::evidence`]) needs the others *on time*
    /// through its hold, not merely not holding: a queue in the uplink makes every viewer
    /// late, and a `Path` may sit it out under its own thresholds without holding (see
    /// `layers`).
    pub evidence_late: bool,
    /// A joiner whose opening failed while the others held too — the uplink full — has the
    /// counted viewers' `Path`s told to make room for one more copy (see `layers`).
    pub make_room: bool,
    /// A joiner opened again for the uplink's want of room may be so [`REOPENS_MORE`](super::REOPENS_MORE)
    /// times rather than [`REOPENS`](super::REOPENS).
    pub reopen_more: bool,
    /// A viewer whose leg came back while it was on the full stream opens with the new
    /// leg's `Path` told what the old one carried ([`Path::seed_known`](super::Path::seed_known)),
    /// rather than cold. Tried and left off: see `audience`.
    pub rejoin_seeded: bool,
    /// Back on the full layer after this, doubling up to [`Rules::retry_max`] each time
    /// it has to be moved again. (Not "once its `Path` on thumbnails shows it can carry
    /// the share": a thumbnail a second is timed with the voice on time either side of
    /// it, so every one raises the `Path`'s rate — 1.3 Mb/s claimed on a 1 Mb/s
    /// downlink. Measured, and dropped: the rate is no evidence.)
    pub retry_after: Duration,
    pub retry_max: Duration,
    /// One viewer alone in holding, with every other clean, does not stop the encoder.
    pub lone_hold: bool,
    /// Least time between two keyframes forced for a viewer.
    pub key_every: Duration,
    /// A viewer still opening after this long is counted, caught up or not ...
    pub open_max: Duration,
    /// ... or, with this, only a first-time joiner within a rung of the share; any other
    /// has failed to open — thumbnails, or a fresh `Path` if the others were held up too.
    pub open_fails: bool,
    /// Thumbnails to several viewers are spread over their second, not sent together.
    pub stagger: bool,
    /// ... and none goes while any viewer holds, and they thin out while every pair's
    /// voice is late together: a thumbnail is the one thing of the share's that can always
    /// wait, and each pair's `Path`, timing its own thumbnails while the others' are not
    /// on the uplink, reads the whole uplink as its own (see `thumbs`).
    pub thumb_gate: bool,
    /// ... thinned for each second the lateness *lasts* and back as fast, rather than at its
    /// first sight and back a step every ten seconds (see `thumbs`).
    pub thin_lasting: bool,
    /// ... and each thumbnail viewer's own the same way while its own voice is late.
    pub thin_own: bool,
    /// A share opening on W viewers at once starts each `Path` from a W-th of what a 1:1
    /// share starts from ([`Path::seed`](super::Path::seed)): between them, what one opening asks.
    pub split_opening: bool,
    /// Every viewer under the floor together is the sharer's uplink, not any viewer's:
    /// the full stream is refused to all of them (thumbnails, and the sharer told, see
    /// [`Fan::starved`](super::Fan::starved)), and not offered again while as many watch — until one leaves,
    /// or [`Rules::retry_max`] has passed.
    pub starve: bool,
    /// ... but a share that carried the bottom rung to all of them less than [`DIP_GRACE`](super::DIP_GRACE)
    /// before is given that long: a dip of the uplink is not its capacity (a 3 s dip to a
    /// tenth refused shares for eight minutes, `fan3gates`).
    pub starve_patient: bool,
    /// A viewer that asks for the full stream after watching the thumbnail opens on a
    /// `Path` as cold as a joiner's ([`cold`](super::cold)) rather than on the one its thumbnails
    /// taught (see `audience`); one retried after a move, on a cold one seeded at what its
    /// link carried when it was moved — not keeping the `quiet` its thumbnail era learned
    /// from the others' copies.
    pub switch_cold: bool,
    /// The viewers a share opens on are counted together, once every one of them has
    /// opened (or one has been opening `OPEN_MIN`), timed from the first's start — not each
    /// at its own first second. The real engine, not the model, showed why: the viewers'
    /// `want`s reach the sharer tens of milliseconds apart, the second waits up to a second
    /// for the next keyframe (`key_every`), the first was counted alone, the encoder climbed
    /// on its `Path`, and the second — outside the gate, a "joiner" now — fell two seconds
    /// behind in its pacer, was thrown away and moved to thumbnails for a minute: two runs
    /// of two, at 3 and 10 Mb/s, a healthy viewer each time (`tests/group_share`, smoke).
    pub cohort: bool,
    /// A hold of a viewer's own that has lasted `LONE_LONG` is evidence about its link
    /// ([`Rules::evidence`]), whether or not a trial of its own began it, from the moment it
    /// has lasted that long — not only a refused trial, and only once its hold has ended.
    /// The real engine: a viewer whose downlink dropped to 300 kbit/s mid-share held for 15 s
    /// (its voice 0.6–1.2 s late, the other viewer's on time) and was moved only once a later
    /// trial of its own was refused, 21 s after the drop; the model's slow viewers are slow
    /// from the start, where a refused trial comes at once.
    pub lone_long: bool,
    /// A counted viewer whose `Path` has held alone (nobody else held, nobody else as late)
    /// for `STUCK_FOR` is moved to thumbnails, whatever its rate says. Its hold is the gate:
    /// while it lasts the encoder sends nothing to anyone. The real engine: a viewer whose
    /// downlink dropped to 300 kbit/s under a 3 Mb/s share held for 40 s, its voice 0.5–3 s
    /// late — its downlink full of the other members' voice, the relay's backlog draining at
    /// what was left — and its `Path`, finding nothing of ours left on the path, took the
    /// lateness for the path's own and never cut: neither the floor nor the drag rule saw
    /// anything, and every other viewer got 0.6 frames a second for those 40 s.
    pub stuck: bool,
    /// A counted viewer that has held while no other counted viewer did more than half of the
    /// time lately — a leaky bucket filled while it is the only one holding and drained at
    /// half the rate of the clock, past `ALONE_OFTEN` — is moved to thumbnails, however short
    /// each hold. `lone_long` and `stuck` need one hold to last; a link that stalls a little
    /// under three seconds at a time, released for a moment between (a flaky radio, or a
    /// member whose reports say so on purpose), lasted neither, and held the full stream for
    /// everyone nine-tenths of the time, for good. And while it is on the thumbnail, its
    /// holds — its own link's, as every move on evidence says — no longer pause anyone
    /// else's thumbnails (see `thumbs`).
    pub alone_often: bool,
    /// Every counted viewer's voice arriving late together, the uplink measured — what all
    /// the copies delivered between them while it queued — to carry less than the share's
    /// rung for as many: every copy is cut to its share of that at once (see `collapse`).
    /// Each pair's `Path` sees its own copy as a share of the queue, and by its own rule
    /// ("a queue is made of what was put in it") cut nothing for it, or a step at a time:
    /// the real engine's sharer, its uplink dropped from 10 to 1.5 Mbit/s under four
    /// viewers, came down a rung per ~5 s for 35 s with its voice at 87–89 % (seen on real
    /// app instances).
    pub collapse: bool,
    /// [`Rules::starve`] only on evidence: the uplink measured, while it queued, to carry
    /// less than the bottom rung for this many copies ([`Rules::collapse`]'s measure), and
    /// still so — rather than every viewer's `Path` merely being under the floor, which a
    /// share opening on several viewers is from its first second (seeded at a W-th of an
    /// opening: refused for eight minutes on an idle uplink when its climb took 5 s, on real
    /// app instances), and which `Path`s that stopped measuring while another held the gate
    /// never were. The refusal is retried after [`Rules::retry_after`], doubling.
    pub starve_evidence: bool,
    /// A viewer retried on the full stream opens as a joiner does — on a cold `Path` — not
    /// one seeded at what its link carried when it was moved (as first proposed). Seeded, a
    /// viewer moved while the share ran low could never come back to it running high: its
    /// opening keyframe, paced at its old rate, fell two seconds behind in its pacer on every
    /// retry and was thrown away, a failed opening, moved again — on a link long recovered
    /// (seen on real app instances: moved four times, the last on a healthy link; on Android
    /// the same way).
    pub retry_cold: bool,
    /// A viewer back on the full stream, and counted there for [`Rules::retry_after`], is
    /// waited for no longer than that if it is moved again: its retry wait doubles only
    /// while retries fail (seen on real app instances: every move doubled it, 60 s to 8 min,
    /// and a viewer moved by four unrelated hiccups waited eight minutes on a healthy link).
    pub forgive: bool,
    /// An opening viewer's copy thrown away because it fell behind in its own pacer — its
    /// `Path` never held and met no ceiling in this opening: its pace, not its link, was
    /// short of the share — is not a failed opening: it waits for the next keyframe on the
    /// `Path` it has (which has climbed meanwhile), not moved, its retry wait untouched. A
    /// few times per opening; then, and past [`Rules::open_max`], as before.
    ///
    /// The share does not wait for an opening viewer (a joiner, a switch to the stage, a
    /// retry, a leg back): it keeps coming at the others' rung, and a cold `Path` learns its
    /// link while its opening keyframe crosses — several frames' worth from the software
    /// encoder, about one from a hardware encoder (a one-frame VBV). Past it, at a step of
    /// 15 % a sample, the viewer's pacer fell two seconds behind a 3–6 Mb/s share by
    /// construction, on a healthy link; the copy was thrown away, and that was read as the
    /// viewer's link failing (seen on real app instances: viewers coming back after a refusal
    /// or a move, switches, legs back — two of four at a time, parked for 4–12 minutes; in the
    /// model with one-frame keyframes, 15 of 36 healthy joiners moved, 0 with this rule;
    /// with the software encoder's keyframes nothing changes).
    pub own_pace: bool,
    /// [`Rules::forgive`] once counted for [`FORGIVEN_AFTER`](super::FORGIVEN_AFTER) (30 s)
    /// rather than for all of [`Rules::retry_after`]: longer than any rule needs to move a
    /// viewer again for the same trouble (`alone_often` 12.5 s, `drag_for` 15 s), so a move
    /// after it is a new event, not the retry failing. A viewer whose downlink failed for 50
    /// s at a time with a minute between, back on the full stream at its first try each time
    /// (seen on real app instances), had been counted 57–62 s when the third came: its wait
    /// had doubled to 240 s, and it was back 229 s after its link was.
    pub forgive_sooner: bool,
    /// An opening viewer's copy thrown away while it still waits for a keyframe — nothing of
    /// the full stream has gone to it since its last throw-away — is that same throw-away, not
    /// another failed opening. A `Path` that collapsed under a backlog answers
    /// [`Fan::should_abandon`](super::Fan::should_abandon) every tick until the send task has
    /// dropped what was stranded; each answer was counted as a failed opening, and one event
    /// used up every reopening in ~50 ms and moved the opener (a focus switch, a joiner).
    pub stranded_once: bool,
    /// While a viewer moved off the full stream is tried on it again, the share's rung does
    /// not rise until it is counted: the retry asks whether its link carries the share as it
    /// was when it was tried, not whether its cold `Path` keeps up with a share climbing away
    /// from it. After a refusal the viewers are put back one at a time, and the first, counted
    /// alone on a cold `Path` that has never met a ceiling, climbed a rung every ~0.8 s —
    /// r10 to r0 in 11 s on a 10 Mbit/s uplink — while the next one opened: its own `Path`,
    /// which had crossed its opening keyframe at the bottom rung, fell two seconds behind that
    /// climb by construction, used up its own-pace throw-aways or its ten seconds, and was
    /// moved again on a healthy link with its wait doubled to four minutes (seen on real app
    /// instances, every leg on WebSocket: one or two of four viewers in each run). Rungs
    /// down are taken as ever; once it is counted, its `Path` is one of those that set the
    /// rung, and the viewers climb together.
    pub hold_for_retry: bool,
}

impl Rules {
    /// The rules as first proposed, 2026-12-05, before the model was run.
    pub fn designed() -> Rules {
        Rules {
            trials: Trials::PerPair,
            opening: Opening::Cold,
            drag_rungs: 2,
            drag_for: Duration::from_secs(15),
            floor_for: Duration::from_secs(5),
            evidence: false,
            fair_cap: false,
            fair_encoder: false,
            evidence_late: false,
            make_room: false,
            reopen_more: false,
            rejoin_seeded: false,
            retry_after: Duration::from_secs(60),
            retry_max: Duration::from_secs(480),
            lone_hold: false,
            key_every: Duration::from_secs(1),
            open_max: Duration::from_secs(10),
            open_fails: false,
            stagger: false,
            thumb_gate: false,
            thin_lasting: false,
            thin_own: false,
            split_opening: false,
            starve: false,
            starve_patient: false,
            switch_cold: false,
            cohort: false,
            lone_long: false,
            stuck: false,
            alone_often: false,
            collapse: false,
            starve_evidence: false,
            retry_cold: false,
            forgive: false,
            own_pace: false,
            forgive_sooner: false,
            stranded_once: false,
            hold_for_retry: false,
        }
    }

    /// What the model alone settled on, before running the real engine added more: kept to
    /// compare with.
    pub fn stage0() -> Rules {
        Rules {
            trials: Trials::Joint,
            evidence: true,
            stagger: true,
            thumb_gate: true,
            split_opening: true,
            starve: true,
            open_fails: true,
            ..Rules::designed()
        }
    }
}

/// What the model settled on: [`Rules::stage0`], and what the real engine added — evidence
/// about one viewer's link needs the others on time ([`Rules::evidence_late`]), a joiner
/// short of room is opened again up to four times ([`Rules::reopen_more`]) — between them
/// no healthy joiner of the 36 is moved to thumbnails, against two with `stage0`'s — a viewer
/// switching from the thumbnail opens cold ([`Rules::switch_cold`]), thumbnails thin only
/// for lateness that lasts and per viewer as well ([`Rules::thin_lasting`],
/// [`Rules::thin_own`]), a dip of the uplink is not starvation ([`Rules::starve_patient`]).
/// ([`Rules::fair_cap`], [`Rules::fair_encoder`] and [`Rules::make_room`] were tried and
/// left off: see `uplink/tests/fan.rs`.)
impl Default for Rules {
    fn default() -> Rules {
        Rules {
            evidence_late: true,
            reopen_more: true,
            switch_cold: true,
            thin_lasting: true,
            thin_own: true,
            starve_patient: true,
            cohort: true,
            lone_long: true,
            stuck: true,
            alone_often: true,
            collapse: true,
            starve_evidence: true,
            retry_cold: true,
            forgive: true,
            own_pace: true,
            forgive_sooner: true,
            stranded_once: true,
            hold_for_retry: true,
            ..Rules::stage0()
        }
    }
}
