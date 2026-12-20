//! Linux: one PulseAudio/PipeWire record stream per application stream (see
//! [`super::pulse`] for the protocol and for why those streams are pinned in place).
//!
//! An *application* here is a process, as the sound server knows it: a browser with
//! six tabs playing is one row, and ticking it shares all six — including the seventh
//! it opens a minute later. That is the reason this side looks again whenever the
//! server says a stream appeared, rather than capturing the streams that existed when
//! the box was ticked: a player opens a new stream for every track, and a share that
//! went quiet at the end of each song would be useless.
//!
//! ## System audio
//!
//! "Share system audio" is every application stream on the sink the call plays into,
//! each captured on its own, ours left out ([`everything_but_us`]). The call's own
//! playout — the far end's voice, and their shared audio when they share too — is not
//! in what is captured, so there is no echo to cancel and nothing to estimate.
//!
//! It used to be the monitor of that sink with the echo canceller behind it, which is
//! an estimation problem: measured on a private PipeWire with production code
//! (`media_shell::twoway_test`), against a loud music programme the canceller took
//! single digits of dB out of the far end's voice, so they heard themselves in the
//! share. That route is now the fallback only — taken when this one is not usable
//! (`routing`): the call's own playout cannot be found to be left out, the server
//! refuses every capture or stops answering, the captures it accepts deliver nothing
//! at all ([`Deafness`]), or more applications play on the call's sink than a share may
//! hold captures for without crowding the server ([`MOST_TAPS`], [`SERVER_ROOM`]).
//! `SONA_SHARE_AUDIO=endpoint` forces it.
//!
//! The call's sink and no other: that is what the monitor carried, and it keeps out a
//! stream that re-plays the call's sink elsewhere — a loopback, a combined sink's legs,
//! an effects host or filter chain whose output plays into the hardware sink — every one
//! of which carries our own playout, invisibly to this protocol.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::mix::Mixer;
use super::pulse::{self, Snapshot, Spare, Stream, Survey, Tap, Watch};
use super::{Candidate, Everything, Forced, Outcome, Want};

pub(super) fn unsupported() -> Option<String> {
    (!pulse::reachable()).then(|| {
        "Sharing a single app's audio needs PulseAudio or PipeWire, and neither is running."
            .to_string()
    })
}

/// Is there a sound server to take applications from? Its socket, looked for at most
/// once a second: [`super::route`] asks on every frame of a share, and the answer is a
/// file on disk, not a question to the server.
fn server_present() -> bool {
    static SEEN: std::sync::Mutex<Option<(Instant, bool)>> = std::sync::Mutex::new(None);
    let mut seen = match SEEN.lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    };
    match *seen {
        Some((at, present)) if at.elapsed() < Duration::from_secs(1) => present,
        _ => {
            let present = pulse::reachable();
            *seen = Some((Instant::now(), present));
            present
        }
    }
}

/// How system audio is taken, given whether there is a server: every other application,
/// one by one, whenever there is one. `SONA_SHARE_AUDIO=endpoint` never reaches here (see
/// [`super::structural_system`]); `byapp` is this anyway, and so is `exclude` — there is
/// no single capture of "everything but one client" in this protocol to force instead.
fn system_route(server: bool, _forced: Option<Forced>) -> Option<Everything> {
    server.then_some(Everything::ByApp)
}

pub(super) fn everything(_exclude_usable: bool, forced: Option<Forced>) -> Option<Everything> {
    system_route(server_present(), forced)
}

/// There is no single capture here for app by app to stand in for.
pub(super) fn why_not_exclude(_forced: Option<Forced>) -> Option<String> {
    None
}

/// Why the output device, when nothing failed to put it there.
pub(super) fn why_endpoint() -> Option<String> {
    (!server_present())
        .then(|| "no PulseAudio or PipeWire server to take applications from".to_string())
}

/// The id of the application a stream belongs to: its process and its name.
///
/// Both, because either alone is wrong somewhere. A process id is reused by the kernel
/// and means nothing across a restart; a name is shared by two windows of the same
/// player. Streams whose owner never said which process it is fall back to the name
/// alone (`0:`).
fn id_of(pid: Option<u32>, app: &str) -> String {
    format!("{}:{app}", pid.unwrap_or(0))
}

/// Is `pid` this process or one it started (the webview's helpers)?
fn descends_from_us(mut pid: u32) -> bool {
    let me = std::process::id();
    // Bounded: a process tree is not this deep, and a broken one must not spin.
    for _ in 0..32 {
        if pid == me {
            return true;
        }
        if pid <= 1 {
            return false;
        }
        let parent = std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .ok()
            // `pid (comm) state ppid …` — and comm may itself contain spaces and
            // parentheses, so count from the *last* one.
            .and_then(|s| {
                s.rsplit_once(')')
                    .and_then(|(_, rest)| rest.split_whitespace().nth(1)?.parse::<u32>().ok())
            });
        match parent {
            Some(p) => pid = p,
            None => return false,
        }
    }
    false
}

/// Never offer our own audio. Sharing the call's playout back into the call is the
/// echo this whole module exists to make impossible.
///
/// Any one sign is enough. The process id is the server's to report and is not always
/// ours to trust: a stream played through cpal's PulseAudio host arrives carrying the
/// *server's* process id, and the name cpal gave it is the only thing left that says
/// whose it is (see [`pulse::cpal_pid`]). Trusting the id alone offered the call's own
/// playout as "cpal-pulseaudio-…", one tick away from going back to the far end.
fn ours(s: &Stream) -> bool {
    if s.pid.is_some_and(descends_from_us) || pulse::cpal_pid(&s.app).is_some_and(descends_from_us)
    {
        return true;
    }
    let exe = std::env::current_exe()
        .ok()
        .and_then(|p| p.file_name().map(|f| f.to_string_lossy().into_owned()));
    (!s.binary.is_empty() && Some(&s.binary) == exe.as_ref()) || s.app.eq_ignore_ascii_case("sona")
}

/// The call's own playout: a stream this very process plays.
fn the_calls_playout(s: &Stream) -> bool {
    #[cfg(test)]
    if pulse::inject::HIDE_PLAYOUT.load(std::sync::atomic::Ordering::Relaxed) {
        return false;
    }
    let me = std::process::id();
    s.pid == Some(me) || pulse::cpal_pid(&s.app) == Some(me)
}

/// Every application stream on the sink the call plays into, ours left out — or why that
/// cannot be worked out.
///
/// Nothing is captured unless the call's own playout is positively there: a stream this
/// very process plays. If it cannot be found it cannot be told apart from anyone
/// else's, and with no canceller on this route a mistake is the far end's voice sent
/// straight back. The call's sink and no other, because that is what the monitor would
/// have carried; it also keeps out a stream that re-plays the sink elsewhere (an
/// effects host's output, a combined sink's legs), which would carry our playout too.
fn everything_but_us(snap: &Snapshot) -> Result<Vec<&Stream>, String> {
    let sinks: Vec<u32> = snap
        .streams
        .iter()
        .filter(|s| the_calls_playout(s))
        .map(|s| s.sink)
        .collect();
    if sinks.is_empty() {
        return Err("the call's own playout is not among the sound server's streams, so it could not be left out".into());
    }
    Ok(snap
        .streams
        .iter()
        .filter(|s| sinks.contains(&s.sink) && !ours(s))
        .collect())
}

/// How long the call's own playout may go unseen on the sound server, *while the call
/// is playing*, before "everything but us" is set aside for the output device and its
/// canceller. Our own device switch drops the playout and reopens it, and a reconnect
/// drops it for good; in both the call is not playing meanwhile (its reference stands
/// still), which never counts. What does count is a call that plays on while its stream
/// cannot be found — through a path the server does not show, or under a name nothing
/// here recognises — and three seconds of that is a fact, not a moment.
const GRACE: Duration = Duration::from_secs(3);
/// The call is playing if its reference moved this recently. Passes run at least every
/// quarter second; the playout publishes every device period.
const PLAYING: Duration = Duration::from_millis(500);

/// What one pass of "everything but us" makes of what the server shows.
#[derive(Debug)]
enum Verdict<'a> {
    /// Capture exactly these.
    Capture(Vec<&'a Stream>),
    /// Our playout is not there to be left out: open nothing new, keep the captures
    /// already running of other applications, and look again next pass.
    Hold(String),
    /// It has stayed away while the call played on: use the output device instead,
    /// until it is found again.
    SetAside(String),
}

/// `absent`: since when the playout has been missing while the call was playing — the
/// pass's memory, reset whenever the playout is found or the call stops playing.
fn judge<'a>(
    snap: &'a Snapshot,
    absent: &mut Option<Instant>,
    now: Instant,
    playing: bool,
) -> Verdict<'a> {
    match everything_but_us(snap) {
        Ok(streams) => {
            *absent = None;
            Verdict::Capture(streams)
        }
        Err(why) if !playing => {
            *absent = None;
            Verdict::Hold(why)
        }
        Err(why) => {
            let since = *absent.get_or_insert(now);
            if now.duration_since(since) >= GRACE {
                Verdict::SetAside(why)
            } else {
                Verdict::Hold(why)
            }
        }
    }
}

/// Consecutive one-second checks, with a captured application running and nothing at
/// all delivered, before "everything but us" is declared not to be working.
const DEAF_CHECKS: u32 = 4;

/// Is "everything but us" capturing nothing at all — demonstrably, not merely because
/// nothing is playing?
///
/// A server can accept a capture, attach it where it was asked, pass every check in
/// [`Tap::open`] and then never link it to anything: the stream exists and no audio
/// ever flows. From here that looks exactly like a quiet share, and it would stay one
/// for the whole call while the output device would have carried the sound. So: if not
/// one packet has arrived from any capture while an application being captured was
/// running (not paused) for [`DEAF_CHECKS`] checks in a row, the route is given up for
/// the session and the output device with its canceller takes over.
///
/// Packets, not loud ones. A working capture of a running stream delivers packets
/// whatever the application plays — silence included — so an application that is
/// playing silence never counts against a working route, and once any packet has come
/// the route is proven and silence alone never demotes it.
#[derive(Debug, Default)]
pub(super) struct Deafness {
    proven: bool,
    quiet: u32,
    last: Option<Instant>,
}

impl Deafness {
    /// One look; acts at most once a second. `delivered`: some capture has handed over
    /// audio; `running`: an application being captured is playing. True: give up.
    pub(super) fn deaf(&mut self, delivered: bool, running: bool, now: Instant) -> bool {
        self.proven |= delivered;
        if self.proven {
            return false;
        }
        let last = *self.last.get_or_insert(now);
        if now.duration_since(last) < Duration::from_secs(1) {
            return false;
        }
        self.last = Some(now);
        self.quiet = if running { self.quiet + 1 } else { 0 };
        self.quiet >= DEAF_CHECKS
    }
}

/// Can "everything but us" be taken again — is the call's own playout on the sound
/// server, where it can be left out, and do the applications on its sink fit in what the
/// server has room for? `None`: the server did not answer. For the look-again while
/// system audio waits on the output device.
pub(super) fn playout_visible() -> Option<bool> {
    let snap = Survey::open()?.snapshot()?;
    Some(everything_but_us(&snap).is_ok_and(|wanted| fits(wanted.len(), snap.slots_taken)))
}

/// More captures a share may open, holding `open` with `slots_taken` of the server's
/// client slots in use (ours included).
fn budget(open: usize, slots_taken: usize) -> usize {
    MOST_TAPS
        .saturating_sub(open)
        .min(SERVER_ROOM.saturating_sub(slots_taken))
}

/// Would `wanted` captures fit, starting from none, with `slots_taken` slots in use?
fn fits(wanted: usize, slots_taken: usize) -> bool {
    wanted <= budget(0, slots_taken)
}

fn name_of(s: &Stream) -> String {
    [&s.app, &s.binary]
        .into_iter()
        .find(|n| !n.is_empty())
        .cloned()
        .unwrap_or_else(|| "Unknown application".into())
}

fn rows(snap: &Snapshot) -> Vec<Candidate> {
    let mut rows: Vec<(Candidate, usize)> = Vec::new();
    for s in snap.streams.iter().filter(|s| !ours(s)) {
        let id = id_of(s.pid, &s.app);
        match rows.iter_mut().find(|(c, _)| c.id == id) {
            Some((_, n)) => *n += 1,
            None => rows.push((
                Candidate {
                    id,
                    name: name_of(s),
                    // "Playback" and its relatives say nothing; a tab title does.
                    detail: Some(s.media.clone())
                        .filter(|m| {
                            !m.is_empty()
                                && ![
                                    "playback",
                                    "playback stream",
                                    "alsa playback",
                                    "audiostream",
                                    "audio stream",
                                    "playstream",
                                ]
                                .contains(&m.to_lowercase().as_str())
                        })
                        .unwrap_or_default(),
                },
                1,
            )),
        }
    }
    rows.into_iter()
        .map(|(mut c, n)| {
            if n > 1 {
                c.detail = if c.detail.is_empty() {
                    format!("{n} streams")
                } else {
                    format!("{} + {} more", c.detail, n - 1)
                };
            }
            c
        })
        .collect()
}

pub(super) fn candidates() -> Result<Vec<Candidate>, String> {
    let snap = Survey::open()
        .and_then(|mut s| s.snapshot())
        .ok_or("The sound server is not answering.")?;
    Ok(rows(&snap))
}

/// How long a ticked application may be absent from the server before it is taken to
/// have exited. A player that reconnects (some do between tracks) is gone for a moment.
const GONE_AFTER: Duration = Duration::from_secs(3);
/// Attempts at capturing one stream before saying it cannot be done.
const STRIKES: u8 = 3;
/// A stream that struck out is tried again after this long — the refusal may have been
/// passing — and after twice as long each time it fails again, up to [`RETRY_MOST`].
/// One failed attempt costs a connection and a few milliseconds.
const RETRY_FIRST: Duration = Duration::from_secs(10);
const RETRY_MOST: Duration = Duration::from_secs(60);

/// Failed attempts at capturing each stream, and when a stream that struck out may be
/// tried again.
#[derive(Debug, Default)]
pub(super) struct Strikes {
    by_stream: HashMap<u32, Strike>,
    /// Taking "everything" as of the last pass. Strikes are a judgement made under one
    /// way of sharing: a stream that struck out under system audio and is then ticked
    /// starts afresh, and is greyed out with its reason if it fails again.
    everything: Option<bool>,
}

#[derive(Debug, Clone, Copy)]
struct Strike {
    count: u8,
    /// Struck out at, and how long to wait from there before trying again.
    out: Option<(Instant, Duration)>,
}

/// What a failed attempt did.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Failed {
    /// Counted; there are attempts left.
    Counted,
    /// Out of attempts. `first`: for the first time (say so); a retry that failed again
    /// is quiet.
    StruckOut { first: bool },
}

impl Strikes {
    /// This pass takes everything (or the ticked applications): a change starts afresh.
    pub(super) fn mode(&mut self, everything: bool) {
        if self.everything.replace(everything) != Some(everything) {
            self.by_stream.clear();
        }
    }

    /// May stream `index` be tried now?
    pub(super) fn may_try(&self, index: u32, now: Instant) -> bool {
        match self.by_stream.get(&index) {
            None => true,
            Some(s) if s.count < STRIKES => true,
            Some(s) => s
                .out
                .is_some_and(|(at, wait)| now.duration_since(at) >= wait),
        }
    }

    /// Out of attempts, retry due or not: left out of the share for now.
    pub(super) fn is_out(&self, index: u32) -> bool {
        self.by_stream
            .get(&index)
            .is_some_and(|s| s.count >= STRIKES)
    }

    pub(super) fn failed(&mut self, index: u32, now: Instant) -> Failed {
        let s = self.by_stream.entry(index).or_insert(Strike {
            count: 0,
            out: None,
        });
        s.count = (s.count + 1).min(STRIKES);
        if s.count < STRIKES {
            return Failed::Counted;
        }
        let (wait, first) = match s.out {
            Some((_, wait)) => ((wait * 2).min(RETRY_MOST), false),
            None => (RETRY_FIRST, true),
        };
        s.out = Some((now, wait));
        Failed::StruckOut { first }
    }

    /// Captured: whatever it failed before is forgotten.
    pub(super) fn succeeded(&mut self, index: u32) {
        self.by_stream.remove(&index);
    }

    /// Only streams that still exist (stream indices are not reused).
    pub(super) fn keep(&mut self, exists: impl Fn(u32) -> bool) {
        self.by_stream.retain(|index, _| exists(*index));
    }

    pub(super) fn clear(&mut self) {
        *self = Strikes::default();
    }
}
/// Captures a share holds at most, one connection to the sound server each.
const MOST_TAPS: usize = 24;
/// Clients the sound server may have before a share opens no more captures. Both
/// PipeWire's pulse server and PulseAudio refuse the 65th client (`max-clients`) — every
/// program's, not only ours — and a share of thirty streams beside thirty players was
/// measured running into exactly that; sixteen are left for everybody else.
const SERVER_ROOM: usize = 48;

pub(super) struct Captures {
    mixer: Arc<Mixer>,
    survey: Option<Survey>,
    watch: Option<Watch>,
    /// A connection ready for the next capture (see [`Spare`]).
    spare: Option<Spare>,
    /// Running captures by stream index, with the application each belongs to.
    taps: HashMap<u32, (String, Tap)>,
    strikes: Strikes,
    /// When each ticked application was first found missing.
    missing: HashMap<String, Instant>,
    /// Capturing everything but us, as of the last pass (for saying so once).
    everything: bool,
    /// Our playout missing while the call played: since when (see [`judge`]).
    absent: Option<Instant>,
    /// Holding for it, as of the last pass (for saying so once).
    holding: bool,
    /// The call's reference write head as last seen, and when it last moved.
    head: (u64, Instant),
    /// Under "everything", since when the sound server has not answered.
    unanswered: Option<Instant>,
    /// Under "everything": has any capture delivered anything yet (see [`Deafness`]).
    deafness: Deafness,
    /// Ticked applications have more streams than the server has room for (said once).
    crowded: bool,
}

impl Captures {
    pub(super) fn new(mixer: Arc<Mixer>) -> Captures {
        Captures {
            mixer,
            survey: None,
            watch: None,
            spare: None,
            taps: HashMap::new(),
            strikes: Strikes::default(),
            missing: HashMap::new(),
            everything: false,
            absent: None,
            holding: false,
            head: (crate::aec::reference().wpos(), Instant::now()),
            unanswered: None,
            deafness: Deafness::default(),
            crowded: false,
        }
    }

    /// Is the call playing — has its reference moved lately?
    fn playing(&mut self) -> bool {
        let at = crate::aec::reference().wpos();
        if at != self.head.0 {
            self.head = (at, Instant::now());
        }
        self.head.1.elapsed() < PLAYING
    }

    pub(super) fn reconcile(&mut self, want: &Want) -> Outcome {
        let mut out = Outcome::default();
        if want.apps.is_empty() && !want.everything_else {
            // Nothing ticked: hold no captures and no connections.
            self.taps.clear();
            self.strikes.clear();
            self.missing.clear();
            self.watch = None;
            self.survey = None;
            self.spare = None;
            self.everything = false;
            self.absent = None;
            self.holding = false;
            self.unanswered = None;
            self.deafness = Deafness::default();
            return out;
        }
        // What is no longer ticked stops now, before anything that can fail: an untick
        // must not have to wait for the sound server to answer a question.
        if !want.everything_else {
            self.taps.retain(|_, (id, _)| want.apps.contains(id));
        }
        if self.survey.is_none() {
            self.survey = Survey::open();
        }
        let Some(snap) = self.survey.as_mut().and_then(|s| s.snapshot()) else {
            // The server did not answer. Captures that are running keep running — they
            // end themselves if it has really gone — and the next pass asks again. Under
            // "everything" a server that stays silent is a share that stays silent, which
            // the output device might not be: after the grace, try that instead.
            self.survey = None;
            self.spare = None;
            if want.everything_else {
                let since = *self.unanswered.get_or_insert_with(Instant::now);
                if since.elapsed() >= GRACE {
                    self.taps.clear();
                    out.everything_else_unavailable =
                        Some("the sound server stopped answering".into());
                }
            }
            return out;
        };
        self.unanswered = None;
        if self.watch.is_none() {
            self.watch = Watch::start(super::wake);
        }

        // What is to be captured: the ticked applications, or everything but us.
        let wanted: Vec<&Stream> = if want.everything_else {
            let playing = self.playing();
            match judge(&snap, &mut self.absent, Instant::now(), playing) {
                Verdict::Capture(streams) => {
                    self.holding = false;
                    streams
                }
                Verdict::Hold(why) => {
                    if !std::mem::replace(&mut self.holding, true) {
                        crate::diag!(
                            "[media] share-audio: {why} — capturing nothing new until it is back ({} running)",
                            self.taps.len()
                        );
                    }
                    // What runs is other applications' audio, checked when our playout
                    // was there to be told apart from it: still theirs while it lasts.
                    self.taps.retain(|index, (id, tap)| {
                        !tap.ended()
                            && snap.streams.iter().any(|s| {
                                s.index == *index && id_of(s.pid, &s.app) == *id && !ours(s)
                            })
                    });
                    return out;
                }
                Verdict::SetAside(why) => {
                    self.taps.clear();
                    self.everything = false;
                    self.holding = false;
                    out.everything_else_unavailable = Some(why);
                    return out;
                }
            }
        } else {
            snap.streams
                .iter()
                .filter(|s| !ours(s) && want.apps.contains(&id_of(s.pid, &s.app)))
                .collect()
        };
        let entering = want.everything_else && !self.everything;
        self.everything = want.everything_else;
        self.strikes.mode(want.everything_else);
        let now = Instant::now();
        if entering {
            crate::diag!(
                "[media] share-audio: system audio is every other application on the call's sink, captured one by one ({} now) — the call's own playout is not in it, so there is no echo to cancel",
                wanted.len()
            );
        }

        // A capture stays only while its stream is still there, still wanted, still the
        // application it was started for, and its thread is alive. The third one is not
        // paranoia: it is the check that a capture is of what it was started for. One
        // that ended without ever delivering anything counts as a refusal of its stream:
        // a server that kills every capture it accepts must not be asked again forever.
        let (deafness, strikes) = (&mut self.deafness, &mut self.strikes);
        self.taps.retain(|index, (id, tap)| {
            let delivered = tap.delivered() > 0;
            deafness.proven |= delivered;
            if tap.ended() && !delivered {
                strikes.failed(*index, now);
            }
            !tap.ended()
                && wanted
                    .iter()
                    .any(|s| s.index == *index && id_of(s.pid, &s.app) == *id)
        });
        self.strikes
            .keep(|index| snap.streams.iter().any(|s| s.index == index));

        // The server's client slots are every program's on the machine, and each capture
        // is a connection of its own (see `Tap`): at most MOST_TAPS of them, and none that
        // would take the server past SERVER_ROOM clients. Under "everything" a share that
        // cannot take every application on the call's sink is not taken this way at all —
        // a share missing applications is a broken share; the output device and its
        // canceller carry them all — and it is looked at again until it fits.
        let to_open = wanted
            .iter()
            .filter(|s| !self.taps.contains_key(&s.index) && self.strikes.may_try(s.index, now))
            .count();
        let mut budget = budget(self.taps.len(), snap.slots_taken);
        if to_open > budget {
            if want.everything_else {
                self.taps.clear();
                self.spare = None;
                self.everything = false;
                out.everything_else_unavailable = Some(format!(
                    "{} application streams are on the call's sink, more than can be captured one by one without crowding the sound server ({} of the server's client slots taken)",
                    wanted.len(),
                    snap.slots_taken
                ));
                return out;
            }
            if !std::mem::replace(&mut self.crowded, true) {
                crate::diag!(
                    "[media] share-audio: {} streams of the ticked applications are left uncaptured — the sound server is too crowded to take more ({} of the server's client slots taken)",
                    to_open - budget,
                    snap.slots_taken
                );
            }
        } else {
            self.crowded = false;
        }
        let mut refused = None;
        for s in &wanted {
            if self.taps.contains_key(&s.index) {
                continue;
            }
            let id = id_of(s.pid, &s.app);
            if !self.strikes.may_try(s.index, now) {
                continue;
            }
            if budget == 0 {
                continue;
            }
            budget -= 1;
            match Tap::open(s.index, &self.mixer, self.spare.take()) {
                Ok(tap) => {
                    crate::diag!(
                        "[media] share-audio: capturing {} (stream #{})",
                        name_of(s),
                        s.index
                    );
                    self.taps.insert(s.index, (id, tap));
                    self.strikes.succeeded(s.index);
                }
                Err(e) => {
                    refused = Some(e.clone());
                    // One stream that will not open is only the application's fault
                    // if nothing else of it is being captured either. Under "everything"
                    // nobody ticked it, so there is no row to grey out: it is said once
                    // in the log, named in the call settings for as long as it is left
                    // out (`Outcome::left_out`, below), and tried again after a while.
                    if self.strikes.failed(s.index, now) == (Failed::StruckOut { first: true }) {
                        if want.everything_else {
                            crate::diag!(
                                "[media] share-audio: {} (stream #{}) cannot be captured ({e}) — left out, tried again in {} s",
                                name_of(s),
                                s.index,
                                RETRY_FIRST.as_secs()
                            );
                        } else if !self.taps.values().any(|(t, _)| *t == id) {
                            out.failed.push((id, e));
                        }
                    }
                }
            }
        }

        // Ready for the next application to start playing.
        if self.spare.is_none() && snap.slots_taken < SERVER_ROOM {
            self.spare = Spare::open();
        }

        if want.everything_else {
            // Every application on the call's sink refused, and nothing is being
            // captured: a silent share for the rest of the session, where the output
            // device would have carried the sound.
            if !wanted.is_empty()
                && self.taps.is_empty()
                && wanted.iter().all(|s| self.strikes.is_out(s.index))
            {
                out.everything_else_failed = Some(format!(
                    "the sound server refused to capture any of the {} applications on the call's sink ({})",
                    wanted.len(),
                    refused.unwrap_or_else(|| "refused earlier".into())
                ));
            }
            // Who is being left out, for the call settings: by name, once each.
            for s in wanted
                .iter()
                .filter(|s| self.strikes.is_out(s.index) && !self.taps.contains_key(&s.index))
            {
                let name = name_of(s);
                if !out.left_out.contains(&name) {
                    out.left_out.push(name);
                }
            }
            // Or it accepts them and nothing ever comes: just as silent.
            let delivered = self.taps.values().any(|(_, t)| t.delivered() > 0);
            let running = self
                .taps
                .keys()
                .any(|i| snap.streams.iter().any(|s| s.index == *i && !s.corked));
            if self.deafness.deaf(delivered, running, Instant::now()) {
                self.taps.clear();
                out.everything_else_failed = Some(
                    "its captures delivered nothing at all while the applications they capture were playing"
                        .into(),
                );
            }
        }

        for id in &want.apps {
            let pid = id.split(':').next().and_then(|p| p.parse::<u32>().ok());
            let alive = snap.streams.iter().any(|s| id_of(s.pid, &s.app) == *id)
                || snap.clients.iter().any(|c| match pid {
                    // Connected but not playing: paused, between tracks.
                    Some(pid) if pid != 0 => c.pid == Some(pid),
                    _ => id_of(None, &c.app) == *id,
                });
            if alive {
                self.missing.remove(id);
            } else if self
                .missing
                .entry(id.clone())
                .or_insert_with(Instant::now)
                .elapsed()
                >= GONE_AFTER
            {
                out.gone.push(id.clone());
            }
        }
        self.missing.retain(|id, _| want.apps.contains(id));
        out
    }
}

#[cfg(test)]
#[path = "linux_tests.rs"]
mod tests;
