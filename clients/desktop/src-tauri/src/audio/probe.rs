//! Counters for every place a 20 ms frame can go missing between the call engine and
//! the sound card (and back).
//!
//! Six releases were spent on the screen-share echo canceller before anyone checked
//! whether the audio it was handed was intact. It was not: a click test on an idle
//! machine found two of five frames never reached the speakers at all. That is invisible
//! from inside the canceller — a reference that describes audio nobody heard, and a
//! capture missing the frames that were dropped, look exactly like two signals that
//! simply do not correlate.
//!
//! So every drop is counted at the point it happens, and [`report`] prints the whole
//! path in one line. Relaxed atomics on paths that already take a mutex or run a
//! resampler: the cost does not show up.

use std::sync::atomic::{AtomicU64, Ordering};

/// One counted event. Named so a snapshot can print itself without a parallel table.
pub struct Counter {
    n: AtomicU64,
    label: &'static str,
}

impl Counter {
    const fn new(label: &'static str) -> Counter {
        Counter {
            n: AtomicU64::new(0),
            label,
        }
    }

    #[inline]
    pub(crate) fn bump(&self) {
        self.n.fetch_add(1, Ordering::Relaxed);
    }

    #[inline]
    pub(crate) fn add(&self, n: u64) {
        self.n.fetch_add(n, Ordering::Relaxed);
    }

    pub fn get(&self) -> u64 {
        self.n.load(Ordering::Relaxed)
    }

    /// Mirror an authoritative total kept elsewhere. Only for counters the engine owns
    /// (see [`WIRE_UNOPENED`]) — differencing against a snapshot needs the value to be
    /// monotonic, so the source must be a running total, never a delta.
    pub fn mirror(&self, total: u64) {
        self.n.store(total, Ordering::Relaxed);
    }
}

// ── Playout: engine → ring → mixer → device ─────────────────────────────────────────

/// Voice frames the engine handed to [`crate::audio::ShellAudio::write_frame`].
pub static PLAY_PUSH: Counter = Counter::new("play.push");
/// …of which the ring evicted, unplayed, because it was full.
pub static PLAY_DROP: Counter = Counter::new("play.drop");
/// …and which the playout callback actually mixed.
pub static PLAY_POP: Counter = Counter::new("play.pop");

/// Peer screen-share audio frames pushed into the aux ring, evicted, and mixed.
pub static AUX_PUSH: Counter = Counter::new("aux.push");
pub static AUX_DROP: Counter = Counter::new("aux.drop");
pub static AUX_POP: Counter = Counter::new("aux.pop");
/// Times the shared-audio buffer ran dry on a stall (a share that simply stopped is
/// not counted). Each one is a faded stretch of quiet the listener heard.
pub static AUX_UNDERRUN: Counter = Counter::new("aux.underrun");
/// Shared-audio frames decoded from packets that arrived, and frames the engine
/// synthesised for packets that did not. Mirrored from the engine like the voice
/// totals; the second over the sum of both is the loss this end saw.
pub static AUX_DECODED: Counter = Counter::new("aux.decoded");
pub static AUX_CONCEALED: Counter = Counter::new("aux.concealed");

/// Mic frames the capture callback produced, and those the ring evicted before the
/// engine read them.
pub static CAP_PUSH: Counter = Counter::new("cap.push");
pub static CAP_DROP: Counter = Counter::new("cap.drop");

/// The call's microphone is muted (the user's button or another call holding the audio).
///
/// A muted voice tick sends encoded silence and does not read the capture ring, which
/// fills and evicts for as long as the mute lasts. Those evictions are not the send clock
/// slipping — nothing is being sent from the ring at all — so they are not counted in
/// [`CAP_DROP`] (see `FrameRing::push`). Written by the call's mute switch.
static MIC_MUTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub(crate) fn set_mic_muted(muted: bool) {
    MIC_MUTED.store(muted, Ordering::Relaxed);
}

pub(crate) fn mic_muted() -> bool {
    MIC_MUTED.load(Ordering::Relaxed)
}

/// Playout callbacks served, and 48 kHz-domain samples the device asked for across them.
pub static PLAYOUT_CB: Counter = Counter::new("playout.cb");
pub static PLAYOUT_DEMAND: Counter = Counter::new("playout.demand");
/// Times the mixer ran dry mid-callback and re-armed the jitter buffer's cushion.
pub static PLAYOUT_UNDERRUN: Counter = Counter::new("playout.underrun");
/// Times a late burst was trimmed back toward the jitter target rather than played in
/// full. Occasional is healthy (it is the buffer refusing to carry a stall's delay for
/// the rest of the call); continuous means the peer is sending faster than we play,
/// which is a clock, not a network.
pub static PLAYOUT_TRIM: Counter = Counter::new("playout.trim");

/// Reference samples published as real mixer output, and as silence for stretches the
/// device pulled through with nothing to give it.
pub static REF_REAL: Counter = Counter::new("ref.real");
pub static REF_SILENCE: Counter = Counter::new("ref.silence");

// ── Share capture: monitor → suppressor → engine ────────────────────────────────────

/// Frames the monitor callback produced.
pub static SYS_CAPTURED: Counter = Counter::new("sys.captured");
/// …dropped before the suppressor because its queue was full (these slide the reference
/// against the capture unless compensated — see `media_shell::sysaudio`).
pub static SYS_RAW_DROP: Counter = Counter::new("sys.raw_drop");
/// …handed to the engine after suppression, and dropped because the engine was not
/// reading fast enough.
pub static SYS_OUT: Counter = Counter::new("sys.out");
pub static SYS_OUT_DROP: Counter = Counter::new("sys.out_drop");

// ── Share capture, chosen applications: capture → feed → mix → engine ───────────────

/// 20 ms frames removed from an application's feed because it had run ahead of the
/// engine's clock (or nobody was reading it). Occasional is a clock; steady is a stall.
pub static APP_SKIP: Counter = Counter::new("app.skip");
/// Times an application's feed ran dry in the middle of the mix. An application that
/// pauses does this once; one that does it continuously is being read faster than it
/// is captured.
pub static APP_DRY: Counter = Counter::new("app.dry");

const ALL: &[&Counter] = &[
    &PLAY_PUSH,
    &PLAY_DROP,
    &PLAY_POP,
    &AUX_PUSH,
    &AUX_DROP,
    &AUX_POP,
    &AUX_UNDERRUN,
    &AUX_DECODED,
    &AUX_CONCEALED,
    &CAP_PUSH,
    &CAP_DROP,
    &PLAYOUT_CB,
    &PLAYOUT_DEMAND,
    &PLAYOUT_UNDERRUN,
    &PLAYOUT_TRIM,
    &WIRE_UNOPENED,
    &WIRE_SENT,
    &WIRE_DECODED,
    &WIRE_RECOVERED,
    &REF_REAL,
    &REF_SILENCE,
    &SYS_CAPTURED,
    &SYS_RAW_DROP,
    &SYS_OUT,
    &SYS_OUT_DROP,
    &APP_SKIP,
    &APP_DRY,
];

/// Every counter as of now, for [`report_since`] to subtract.
///
/// Start-up is not steady state — opening a monitor source takes the best part of a
/// second, and counting that stretch as loss makes a healthy path look broken. Measure a
/// window, not a lifetime.
pub fn snapshot() -> Vec<u64> {
    ALL.iter().map(|c| c.get()).collect()
}

/// The drop counters that moved since `base`, or `None` if nothing was lost.
///
/// This is the production half: the share-audio diagnostic prints it every five seconds,
/// so a path that is quietly shedding frames says so in the field instead of only under
/// the local harness. Silence here is the healthy answer and costs one line of nothing.
pub fn losses_since(base: &[u64]) -> Option<String> {
    let lost: Vec<String> = [
        &PLAY_DROP,
        &AUX_DROP,
        &CAP_DROP,
        &PLAYOUT_UNDERRUN,
        &SYS_RAW_DROP,
        &SYS_OUT_DROP,
    ]
    .iter()
    .filter_map(|c| {
        let n = since(base, c);
        (n > 0).then(|| format!("{} {n}", c.label))
    })
    .collect();
    (!lost.is_empty()).then(|| lost.join(", "))
}

/// Every counter, one per line, zeroes included — a zero is the answer to "did this path
/// lose anything" just as much as a large number is. `base` from [`snapshot`], or an
/// empty slice for totals since process start.
#[cfg(test)]
pub fn report_since(base: &[u64]) -> String {
    let mut s = String::new();
    for (i, c) in ALL.iter().enumerate() {
        s.push_str(&format!(
            "  {:<18} {}\n",
            c.label,
            c.get() - base.get(i).copied().unwrap_or(0)
        ));
    }
    s
}

/// One counter's value since `base`, by the same index order as [`snapshot`].
///
/// Saturating, and that is not defensive programming — it is a correctness requirement
/// that was violated. A counter that goes *backwards* between the baseline and the report
/// wraps this subtraction into the region of 18 446 744 073 709 550 462, which is what
/// the 2026-08-02 logs printed where a frame count belonged. Counters mirrored from
/// another crate ([`WIRE_SENT`] and friends) are only as monotonic as their source, so
/// this has to hold regardless of what the source does.
pub fn since(base: &[u64], c: &Counter) -> u64 {
    let i = ALL.iter().position(|x| std::ptr::eq(*x, c));
    c.get()
        .saturating_sub(i.and_then(|i| base.get(i).copied()).unwrap_or(0))
}

/// Copy the engine's frame totals into the mirrored counters.
///
/// Called immediately before [`snapshot`] as well as before each report, so a window's
/// baseline is the value at the start of *that* window rather than whatever the last
/// report of the previous call happened to leave behind.
pub fn mirror_engine() {
    use std::sync::atomic::Ordering::Relaxed;
    for (counter, total) in [
        (&WIRE_UNOPENED, &client_core::call::FRAMES_UNOPENED),
        (&WIRE_SENT, &client_core::call::FRAMES_SENT),
        (&WIRE_DECODED, &client_core::call::FRAMES_DECODED),
        (&WIRE_RECOVERED, &client_core::call::FRAMES_RECOVERED),
        (
            &AUX_DECODED,
            &client_core::media::sharerx::SHARE_AUDIO_DECODED,
        ),
        (
            &AUX_CONCEALED,
            &client_core::media::sharerx::SHARE_AUDIO_CONCEALED,
        ),
    ] {
        counter.mirror(total.load(Relaxed));
    }
}

/// The shared-audio buffer as of the last playout pass: frames queued, its re-arm
/// cushion and its allowance, ten bits each. A gauge, read directly.
static SHARE_BUFFER: AtomicU64 = AtomicU64::new(0);

/// Publish the shared-audio buffer's state for the report. Called from the audio
/// callback.
pub(crate) fn publish_share_buffer(depth: usize, rearm: usize, allow: usize) {
    let ten = |v: usize| (v.min(1023)) as u64;
    SHARE_BUFFER.store(
        ten(depth) | ten(rearm) << 10 | ten(allow) << 20,
        Ordering::Relaxed,
    );
}

/// The peer's shared audio over one five-second window, or `None` when none arrived —
/// a call with nobody sharing has nothing to say here.
///
/// How to read it:
///
/// * `received` — frames decoded from packets that arrived; ~250 per 5 s is the whole
///   stream. `concealed` are frames synthesised for packets that never did: loss on
///   the wire, hidden. A few percent is an ordinary bad link and should be inaudible.
/// * `ran dry` — the buffer emptied on a stall. Each is a faded stretch of quiet. With
///   "Automatic" this should stop after the first few; at a fixed depth it means the
///   link stalls for longer than the depth chosen.
/// * `trimmed` — frames removed to bring a backlog back to the allowance (shared with
///   voice's count). `evicted` — the ring itself overflowed, which it should never do.
/// * `buffered` — what is queued right now, against the depth playback waits for
///   (`starts at`) and the depth it will keep (`keeps`).
pub fn share_report_since(base: &[u64]) -> Option<String> {
    let (decoded, concealed) = (since(base, &AUX_DECODED), since(base, &AUX_CONCEALED));
    if decoded + concealed == 0 && since(base, &AUX_PUSH) == 0 {
        return None;
    }
    let buf = SHARE_BUFFER.load(Ordering::Relaxed);
    let ms = |shift: u32| ((buf >> shift) & 1023) * 20;
    let choice = crate::audio::SHARE_BUFFER_MS.load(Ordering::Relaxed);
    Some(format!(
        "shared audio 5 s: received {decoded} frames, {concealed} concealed ({}% loss) | ran dry {}, trimmed {}, evicted {} | buffered {} ms (starts at {}, keeps {}; {})",
        (concealed * 100)
            .checked_div(decoded + concealed)
            .unwrap_or(0),
        since(base, &AUX_UNDERRUN),
        since(base, &PLAYOUT_TRIM),
        since(base, &AUX_DROP),
        ms(0),
        ms(10),
        ms(20),
        if choice == 0 {
            "automatic".to_string()
        } else {
            format!("set to {choice} ms")
        },
    ))
}

/// A one-line health report for the **voice** path, or `None` while it is healthy.
///
/// The existing [`losses_since`] answers "did anything get dropped", which is the wrong
/// question for a one-directional call: a microphone that opens and delivers *nothing* drops
/// nothing either. And it is only called from the screen-share loop, so a plain voice call
/// had no periodic audio diagnostic at all — "I couldn't hear him" and "he couldn't hear me"
/// were indistinguishable from outside, on two different machines.
///
/// `cap` is frames this device's microphone produced; `play` is decoded frames handed to the
/// speaker. Zero of the first means we are sending silence whatever the peer does; zero of
/// the second means nothing is arriving to play.
pub fn voice_health_since(base: &[u64], heard_peer: &mut bool) -> Option<String> {
    let cap = since(base, &CAP_PUSH);
    let play = since(base, &PLAY_PUSH);
    if play > 0 {
        *heard_peer = true;
    }
    if cap > 0 && play > 0 {
        return None; // both directions moving: nothing worth a line
    }
    // A caller joins the room the moment it dials and sits there while the callee's phone
    // rings — so "nothing to play" is the *normal* state for as long as that takes, and
    // reporting it was crying wolf on every outgoing call. Once a frame has arrived, the
    // peer is demonstrably there and silence afterwards is a real fault worth a line.
    //
    // Nothing is lost by waiting: a call that never produces a single frame is exactly what
    // `VOICE_SILENCE_GIVEUP` already ends and reports (E-7).
    if play == 0 && !*heard_peer && cap > 0 {
        return None;
    }
    voice_flow_line(cap, play)
}

/// Frames the peer's voice actually delivered that could **not** be opened (bad AEAD,
/// replay, or — until the window landed — a reordered datagram).
///
/// Counted in the engine, mirrored here so the audio thread's five-second report can
/// print it. "Frames arrive and some do not open" and "frames do not arrive" are
/// different faults with the same symptom, and only the give-up path ever separated them.
pub static WIRE_UNOPENED: Counter = Counter::new("wire.unopened");
/// Voice frames this device sealed and handed to the transport, and frames of the peer's
/// voice it decoded. Both mirrored from the engine, which is the only place that knows.
///
/// `wire.decoded` is deliberately not `play.push`: that counts everything handed to the
/// speaker, concealment included, so it reads *highest* exactly when the call is worst.
pub static WIRE_SENT: Counter = Counter::new("wire.sent");
pub static WIRE_DECODED: Counter = Counter::new("wire.decoded");
/// …of those, the ones rebuilt from the FEC copy in the following frame. Non-zero means
/// the link is losing packets **and** that in-band FEC is earning its bits.
pub static WIRE_RECOVERED: Counter = Counter::new("wire.recovered");

/// The jitter buffer's two depths, as of the last playout pass: `rearm | allow << 16`.
/// Not a counter — a gauge — so it is read directly rather than differenced.
static JITTER_DEPTHS: AtomicU64 = AtomicU64::new(0);

/// Publish the playout jitter depths for the report. Called from the audio callback.
pub(crate) fn publish_jitter(rearm: usize, allow: usize) {
    JITTER_DEPTHS.store(((allow as u64) << 16) | rearm as u64, Ordering::Relaxed);
}

/// The full voice picture for one five-second window, always — a healthy call prints it
/// too.
///
/// This exists because the reports it replaces could *both* stay silent through the exact
/// fault being chased. [`voice_health_since`] speaks only when a direction is dead, and
/// the loss line named what went missing without ever saying what arrived — so a call
/// underrunning five times a window printed the underruns and left the decisive question
/// open: **did the peer's audio actually turn up?** A whole test round was spent unable
/// to answer it.
///
/// How to read it:
///
/// * `mic` — frames this microphone produced. ~250 per 5 s is the whole stream. It is
///   also the send clock's report card: the capture ring evicts the moment the engine
///   falls behind, so `cap.drop` staying at zero *is* the proof that 50 fps is being held.
/// * `sent` — frames this device sealed and handed to the transport. Put it beside the
///   *peer's* `peer` count from their log and the question that took three rounds
///   answers itself: "we sent 250, they decoded 230" is loss on the wire; "we sent 230"
///   is loss in here.
/// * `peer` — frames of the far end's voice actually decoded (concealment excluded).
///   Materially under 250 with `unopened` at zero means they never arrived (wire, relay,
///   or the peer's send); under 250 with `unopened` high means they arrived and were
///   rejected. `fec-recovered` counts the ones rebuilt out of the following packet
///   rather than received — non-zero is in-band FEC paying for itself.
/// * `speaker` — samples actually mixed against samples the sound card asked for. The
///   difference is silence the listener heard, and the percentage is the honest measure
///   of how much of the call was audio.
/// * `cushion` / `allow` — the jitter buffer's two depths ([`crate::audio::Jitter`]).
pub fn voice_report_since(base: &[u64]) -> String {
    let (cap, peer) = (since(base, &CAP_PUSH), since(base, &WIRE_DECODED));
    let (sent, recovered) = (since(base, &WIRE_SENT), since(base, &WIRE_RECOVERED));
    let (demand, played) = (since(base, &PLAYOUT_DEMAND), since(base, &REF_REAL));
    let (dropped, under) = (since(base, &CAP_DROP), since(base, &PLAYOUT_UNDERRUN));
    let depths = JITTER_DEPTHS.load(Ordering::Relaxed);
    let mut why = Vec::new();
    if dropped > 0 {
        why.push("the send clock is slipping — the PEER hears this");
    }
    if under > 0 {
        why.push("playout ran dry — WE hear this");
    }
    format!(
        "voice 5 s: mic {cap} ({dropped} dropped) → sent {sent} | \
         peer {peer} frames ({recovered} fec-recovered, {} unopened) | \
         speaker {played}/{demand} samples ({}% audio) | \
         underrun {under}, evicted {}, trimmed {} | cushion {}, allow {}{}",
        since(base, &WIRE_UNOPENED),
        played
            .checked_mul(100)
            .and_then(|n| n.checked_div(demand))
            .unwrap_or(100),
        since(base, &PLAY_DROP),
        since(base, &PLAYOUT_TRIM),
        depths & 0xffff,
        depths >> 16,
        if why.is_empty() {
            String::new()
        } else {
            format!(" — {}", why.join("; "))
        },
    )
}

/// The "is this direction alive at all" line, split out so the counts and the verdict
/// stay in one place.
fn voice_flow_line(cap: u64, play: u64) -> Option<String> {
    Some(format!(
        "capture {} frame(s), playout {} frame(s) in the last 5 s{}",
        cap,
        play,
        match (cap, play) {
            (0, 0) => " — NO audio in either direction",
            (0, _) => " — MICROPHONE produced nothing (the peer hears silence)",
            (_, 0) => " — nothing decoded to play (we hear silence)",
            _ => "",
        }
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The regression guard for `sent 18446744073709550462`.
    ///
    /// A mirrored counter can go backwards — its source lives in another crate and is
    /// only as monotonic as that crate keeps it. When one did, the report subtracted a
    /// baseline larger than the value and wrapped, printing `u64::MAX` minus a thousand
    /// where a frame count belonged. Every consumer of a window here reads a difference,
    /// so the difference is where it has to be made safe.
    #[test]
    fn a_counter_that_goes_backwards_reads_as_zero_not_as_u64_max() {
        // A counter not in `ALL` still has to behave: `since` falls back to a zero
        // baseline for those, which must also not be able to wrap.
        static ORPHAN: Counter = Counter::new("orphan");
        ORPHAN.mirror(7);
        assert_eq!(since(&[], &ORPHAN), 7);

        let base = snapshot();
        // Whatever WIRE_SENT held at the baseline, drop it below that.
        WIRE_SENT.mirror(0);
        assert_eq!(
            since(&base, &WIRE_SENT),
            0,
            "a backwards counter must read as nothing happened, never as a wrap"
        );

        // And forwards still measures the window, not the lifetime.
        let base = snapshot();
        WIRE_SENT.add(250);
        assert_eq!(since(&base, &WIRE_SENT), 250);
    }

    /// The report has to survive the same thing: it divides by a window that can be zero
    /// and formats counters that may have just been re-baselined.
    #[test]
    fn the_report_survives_an_empty_window() {
        let base = snapshot();
        let line = voice_report_since(&base);
        assert!(line.contains("voice 5 s:"), "{line}");
        // No division by a zero demand, and no wrapped counts anywhere in it.
        assert!(!line.contains("1844674407"), "wrapped counter in: {line}");
    }
}
