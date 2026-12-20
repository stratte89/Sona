use std::sync::Arc;

use client_core::call::codec;
use client_core::media::sharerx::ShareAudioRx;
use client_core::media::SCREEN_AUDIO_BITRATE;

use super::*;

const FRAME: usize = SCREEN_AUDIO_SAMPLES;
/// One 20 ms step of device time, in 48 kHz samples.
const TICK: u64 = (FRAME / 2) as u64;

fn ring() -> Arc<FrameRing<AuxFrame>> {
    FrameRing::new(AUX_RING_FRAMES, &probe::AUX_PUSH, &probe::AUX_DROP)
}

/// Frame `n` of a continuous 440 Hz stereo tone.
fn tone(n: usize) -> AuxFrame {
    let mut f = [0i16; FRAME];
    for i in 0..FRAME / 2 {
        let t = (n * FRAME / 2 + i) as f32;
        let v = (9000.0 * (std::f32::consts::TAU * 440.0 * t / 48_000.0).sin()) as i16;
        f[2 * i] = v;
        f[2 * i + 1] = v;
    }
    f
}

/// The sharpest corner in the left channel: the largest second difference.
///
/// A click is a corner. A 440 Hz tone at this level curves by about 30 per sample and
/// any fade here adds a few more; a waveform cut or started mid-swing is in the
/// thousands. So this separates "went quiet smoothly" from "clicked" by two orders of
/// magnitude, which a level or a step measurement does not.
fn sharpest(pcm: &[i16]) -> i32 {
    let l: Vec<i32> = pcm.chunks(2).map(|p| p[0] as i32).collect();
    l.windows(3)
        .map(|w| (w[2] - 2 * w[1] + w[0]).abs())
        .max()
        .unwrap_or(0)
}

/// Step `aux` once as the device would, appending silence when it has nothing.
fn pull(aux: &mut AuxPlayout, ring: &FrameRing<AuxFrame>, ms: u32, out: &mut Vec<i16>) -> bool {
    aux.begin_with(TICK, 1, ms);
    match aux.step(ring) {
        Some(f) => {
            out.extend_from_slice(&f);
            true
        }
        None => {
            out.extend_from_slice(&[0i16; FRAME]);
            false
        }
    }
}

#[test]
fn it_waits_for_its_depth_and_then_plays_every_frame_in_order() {
    let (r, mut aux, mut out) = (ring(), AuxPlayout::new(), Vec::new());
    for n in 0..AuxJitter::AUTO_REARM - 1 {
        r.push(tone(n));
    }
    assert!(!pull(&mut aux, &r, 0, &mut out), "one short of the cushion");
    out.clear();
    // As many as it will keep without calling it a backlog.
    let total = AuxJitter::AUTO_ALLOW + AuxJitter::SLACK;
    for n in AuxJitter::AUTO_REARM - 1..total {
        r.push(tone(n));
    }
    let mut played = 0;
    while pull(&mut aux, &r, 0, &mut out) {
        played += 1;
    }
    assert_eq!(
        played, total,
        "a frame was lost between the ring and the device"
    );
    // Bit-exact in the middle: nothing is touched but the first frame (faded in) and
    // the last (faded out).
    let want: Vec<i16> = (1..total - 1).flat_map(tone).collect();
    assert_eq!(out[FRAME..(total - 1) * FRAME], want[..]);
}

#[test]
fn running_dry_is_a_fade_and_so_is_coming_back() {
    let (r, mut aux, mut out) = (ring(), AuxPlayout::new(), Vec::new());
    for n in 0..12 {
        r.push(tone(n));
    }
    for _ in 0..20 {
        pull(&mut aux, &r, 0, &mut out);
    }
    // Twelve frames of tone, then nothing: the twelfth must end at zero by itself.
    assert_eq!(&out[12 * FRAME - 8..12 * FRAME], &[0i16; 8]);
    assert!(out[11 * FRAME..11 * FRAME + 200]
        .iter()
        .any(|v| v.abs() > 1000));
    for n in 100..112 {
        r.push(tone(n));
    }
    for _ in 0..20 {
        pull(&mut aux, &r, 0, &mut out);
    }
    let corner = sharpest(&out);
    eprintln!("sharpest corner across a dry spell and a resume: {corner}");
    assert!(corner < 150, "an edge was left at a dry spell: {corner}");

    // What a hole looks like to the same measurement, so the bound above means
    // something: the same frames with the dry spell simply cut in.
    let mut holed: Vec<i16> = (0..12).flat_map(tone).collect();
    holed.extend_from_slice(&[0i16; FRAME * 4]);
    holed.extend((100..112).flat_map(tone));
    assert!(
        sharpest(&holed) > corner * 5,
        "the unfaded version was expected to click ({} vs {corner})",
        sharpest(&holed)
    );
}

#[test]
fn a_backlog_is_trimmed_to_the_allowance_and_counted_without_a_cut() {
    let (r, mut aux, mut out) = (ring(), AuxPlayout::new(), Vec::new());
    let before = probe::PLAYOUT_TRIM.get();
    for n in 0..40 {
        r.push(tone(n));
    }
    let mut played = 0;
    while pull(&mut aux, &r, 0, &mut out) {
        played += 1;
    }
    // 40 queued against an allowance of AUTO_ALLOW: the surplus is removed in one go.
    assert!(
        played <= AuxJitter::AUTO_ALLOW + 2,
        "{played} frames of a 40-frame backlog were played out"
    );
    assert!(
        probe::PLAYOUT_TRIM.get() - before >= (40 - AuxJitter::AUTO_ALLOW - 2) as u64,
        "the trim was not counted"
    );
    let corner = sharpest(&out);
    assert!(corner < 150, "the trim cut the waveform: {corner}");
}

#[test]
fn ordinary_clumping_is_not_trimmed() {
    let (r, mut aux, mut out) = (ring(), AuxPlayout::new(), Vec::new());
    for n in 0..AuxJitter::AUTO_ALLOW + AuxJitter::SLACK {
        r.push(tone(n));
    }
    let mut played = 0;
    while pull(&mut aux, &r, 0, &mut out) {
        played += 1;
    }
    assert_eq!(played, AuxJitter::AUTO_ALLOW + AuxJitter::SLACK);
}

/// Feed one frame per step with a stall of `stall` steps every `every`, and report how
/// many steps had nothing to play once playback had first started.
fn dry_steps(aux: &mut AuxPlayout, ms: u32, steps: usize, every: usize, stall: usize) -> Vec<bool> {
    let r = ring();
    let mut out = Vec::new();
    let (mut sent, mut owed) = (0usize, 0usize);
    let mut silent = Vec::new();
    let mut started = false;
    for i in 0..steps {
        // A stall holds the frames back and then delivers them all at once — delay,
        // which is what a jittery link does, not loss.
        if i % every >= every - stall {
            owed += 1;
        } else {
            for _ in 0..=owed {
                r.push(tone(sent));
                sent += 1;
            }
            owed = 0;
        }
        let played = pull(aux, &r, ms, &mut out);
        started |= played;
        if started {
            silent.push(!played);
        }
    }
    silent
}

#[test]
fn automatic_learns_the_depth_a_stalling_link_needs_and_then_stops_running_dry() {
    let mut aux = AuxPlayout::new();
    // 240 ms stalls every three seconds, for two minutes.
    let silent = dry_steps(&mut aux, 0, 6000, 150, 12);
    let (early, late) = silent.split_at(silent.len() / 2);
    let (early, late) = (
        early.iter().filter(|s| **s).count(),
        late.iter().filter(|s| **s).count(),
    );
    eprintln!("silent steps — first minute {early}, second minute {late}");
    assert!(
        early > 0,
        "the stall was meant to outrun the starting depth"
    );
    assert_eq!(
        late, 0,
        "automatic never grew deep enough to cover a 240 ms stall"
    );
    assert!(aux.jit.allow() > AuxJitter::AUTO_ALLOW);
    assert!(aux.jit.allow() <= AuxJitter::MAX);
}

#[test]
fn a_chosen_depth_covers_a_stall_shorter_than_itself_from_the_first_one() {
    let mut aux = AuxPlayout::new();
    // 500 ms asked for; 300 ms stalls.
    let silent = dry_steps(&mut aux, 500, 3000, 150, 15);
    assert_eq!(
        silent.iter().filter(|s| **s).count(),
        0,
        "a 500 ms buffer ran dry on a 300 ms stall"
    );
    assert_eq!(aux.jit.rearm(), 25);
}

#[test]
fn a_share_that_stops_is_not_mistaken_for_a_bad_link() {
    let (r, mut aux, mut out) = (ring(), AuxPlayout::new(), Vec::new());
    for round in 0..5 {
        for n in 0..20 {
            r.push(tone(round * 100 + n));
        }
        // Played out, then ten seconds of nothing: the peer stopped sharing.
        for _ in 0..520 {
            pull(&mut aux, &r, 0, &mut out);
        }
    }
    assert_eq!(
        aux.jit.allow(),
        AuxJitter::AUTO_ALLOW,
        "stopping a share five times deepened the buffer"
    );
}

/// A share that ends before the buffer has filled leaves a few frames behind. They
/// must not be the first thing heard when sound is next shared, minutes later.
#[test]
fn the_tail_of_one_share_is_not_the_start_of_the_next() {
    let (r, mut aux, mut out) = (ring(), AuxPlayout::new(), Vec::new());
    // A second of buffer asked for, and only 200 ms ever arrives.
    for n in 0..10 {
        r.push(tone(n));
    }
    for _ in 0..100 {
        assert!(!pull(&mut aux, &r, 1000, &mut out));
    }
    assert_eq!(r.len(), 0, "the leftovers were kept");
    // A cushion that IS still being built is left alone, however slowly it fills.
    for n in 0..49 {
        r.push(tone(n));
        for _ in 0..30 {
            pull(&mut aux, &r, 1000, &mut out);
        }
    }
    assert_eq!(
        r.len(),
        49,
        "a buffer that was still filling was thrown away"
    );
}

#[test]
fn a_clean_link_gives_the_depth_back() {
    let mut aux = AuxPlayout::new();
    dry_steps(&mut aux, 0, 1500, 150, 12);
    let learned = aux.jit.allow();
    assert!(learned > AuxJitter::AUTO_ALLOW);
    // Ten clean minutes.
    dry_steps(&mut aux, 0, 30_000, usize::MAX, 0);
    assert_eq!(aux.jit.allow(), AuxJitter::AUTO_ALLOW);
}

#[test]
fn changing_the_depth_mid_share_takes_effect_at_once_and_without_an_edge() {
    let (r, mut aux, mut out) = (ring(), AuxPlayout::new(), Vec::new());
    let mut n = 0;
    let mut feed = |r: &FrameRing<AuxFrame>| {
        r.push(tone(n));
        n += 1;
    };
    for _ in 0..10 {
        feed(&r);
    }
    for _ in 0..100 {
        feed(&r);
        pull(&mut aux, &r, 0, &mut out);
    }
    // Deeper: playback pauses until the new depth is built, then resumes.
    let mut quiet = 0;
    for _ in 0..200 {
        feed(&r);
        if !pull(&mut aux, &r, 1000, &mut out) {
            quiet += 1;
        }
    }
    assert!(
        (30..=50).contains(&quiet),
        "going to one second should pause for most of a second to build it, paused {quiet} steps"
    );
    assert!(
        r.len() >= 45,
        "a second was asked for and {} frames are queued",
        r.len()
    );
    // Shallower: the surplus goes, no pause at all.
    let mut quiet = 0;
    for _ in 0..100 {
        feed(&r);
        if !pull(&mut aux, &r, 150, &mut out) {
            quiet += 1;
        }
    }
    assert_eq!(quiet, 0, "going shallower must not interrupt playback");
    assert!(
        r.len() <= 8 + AuxJitter::SLACK,
        "150 ms was asked for and {} frames are still queued",
        r.len()
    );
    let corner = sharpest(&out);
    assert!(corner < 150, "changing the depth left an edge: {corner}");
}

#[test]
fn a_deep_device_period_is_covered_rather_than_discovered_by_glitching() {
    let (r, mut aux) = (ring(), AuxPlayout::new());
    // A device that pulls 200 ms at a time.
    aux.begin_with(TICK * 10, 10, 0);
    assert_eq!(aux.jit.rearm(), 11);
    for n in 0..10 {
        r.push(tone(n));
    }
    assert!(
        aux.step(&r).is_none(),
        "ten frames cannot serve a ten-frame pull and a held one"
    );
}

#[test]
fn the_setting_snaps_to_what_is_offered() {
    // Not through the static: other tests read it.
    let snap = |ms: u32| {
        SHARE_BUFFER_CHOICES
            .into_iter()
            .min_by_key(|c| c.abs_diff(ms))
            .unwrap()
    };
    assert_eq!(snap(0), 0);
    assert_eq!(snap(140), 150);
    assert_eq!(snap(600), 500);
    assert_eq!(snap(99_999), 1000);
}

// ── Voice must not be able to tell shared audio exists ───────────────────────────────

fn voice_ring() -> Arc<FrameRing<VoiceFrame>> {
    FrameRing::new(24, &probe::PLAY_PUSH, &probe::PLAY_DROP)
}

/// Run a voice stream with a stall in it through the mixdown, with or without a share
/// playing alongside, and record everything voice-side that the listener could hear or
/// the engine could see.
fn voice_trace(with_share: bool) -> Vec<(bool, usize, usize, usize, bool)> {
    let (play, aux) = (voice_ring(), ring());
    let starving = AtomicBool::new(true);
    let mut mix = Mixdown::new();
    let mut trace = Vec::new();
    if with_share {
        // A deep backlog of shared audio, sitting there from the start.
        for n in 0..60 {
            aux.push(tone(n));
        }
    }
    for i in 0..600usize {
        // Voice: steady, with a 200 ms stall every four seconds that arrives as a burst.
        let stalled = i % 200 < 10;
        if !stalled {
            let burst = if i % 200 == 10 { 11 } else { 1 };
            for _ in 0..burst {
                play.push([i as i16; SAMPLES_PER_FRAME]);
            }
        }
        if with_share {
            aux.push(tone(60 + i));
        }
        mix.begin(&play, &aux, TICK, 1, &starving);
        let step = mix.step(&play, &aux, &starving, true);
        trace.push((
            step.as_ref().is_some_and(|m| m.voice.is_some()),
            play.len(),
            mix.jit.rearm(),
            mix.jit.allow(),
            starving.load(Ordering::Relaxed),
        ));
        if with_share && i > 10 {
            assert!(
                step.is_some_and(|m| m.aux.is_some()),
                "shared audio stopped at step {i} because voice did"
            );
        }
    }
    trace
}

/// The decoupling, stated as the thing that must hold: put a second of shared audio in
/// the buffer and the voice path behaves, step for step, exactly as it does alone —
/// same frames played, same queue depth, same cushion, same allowance, same "starving"
/// signal to the concealer. Shared audio buys its depth with its own latency only.
#[test]
fn voice_plays_exactly_the_same_with_a_share_buffered_beside_it() {
    assert_eq!(voice_trace(false), voice_trace(true));
}

// ── The whole receive path over a bad link ───────────────────────────────────────────

/// Deterministic noise: the test must fail the same way twice.
struct Lcg(u64);
impl Lcg {
    fn next(&mut self) -> f64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (self.0 >> 11) as f64 / (1u64 << 53) as f64
    }
}

/// What came out of the speaker side for `secs` of a 440 Hz share sent over a link
/// that loses `loss` of its packets and, every couple of seconds, holds everything
/// back for up to `stall_ms` before delivering it in a clump.
///
/// Real codec, real concealment, real buffer: encode → drop/delay → [`ShareAudioRx`]
/// → ring → [`AuxPlayout`], on a 1 ms clock. Returns the PCM and, per 20 ms step once
/// playback had started, whether that step was silent.
fn over_a_bad_link(ms: u32, secs: usize, loss: f64, stall_ms: u64) -> (Vec<i16>, Vec<bool>) {
    let mut enc = codec::Encoder::audio_stereo_cbr(SAMPLE_RATE, SCREEN_AUDIO_BITRATE).unwrap();
    let mut rx = ShareAudioRx::new().unwrap();
    let mut rng = Lcg(0x5eed);
    // (arrival ms, seq, packet), in arrival order — a datagram path does not reorder
    // often, and the opener upstream of this refuses what arrives out of order anyway.
    let mut wire = std::collections::VecDeque::new();
    let mut buf = [0u8; 512];
    let mut last_arrival = 0u64;
    let mut stall_until = 0u64;
    for seq in 0..(secs * 50) as u64 {
        let n = enc.encode(&tone(seq as usize), &mut buf).unwrap();
        let sent = seq * 20;
        if sent >= stall_until && rng.next() < 1.0 / 100.0 {
            stall_until = sent + (rng.next() * stall_ms as f64) as u64;
        }
        if rng.next() < loss {
            continue;
        }
        // 30 ms of path, up to 15 ms of ordinary jitter, and the stall if one is on.
        let arrival = (sent + 30 + (rng.next() * 15.0) as u64)
            .max(stall_until)
            .max(last_arrival);
        last_arrival = arrival;
        wire.push_back((arrival, seq, buf[..n].to_vec()));
    }

    let (r, mut aux) = (ring(), AuxPlayout::new());
    let (mut out, mut silent, mut started) = (Vec::new(), Vec::new(), false);
    for now in 0..(secs as u64 * 1000 + 2000) {
        while wire.front().is_some_and(|(at, _, _)| *at <= now) {
            let (_, seq, packet) = wire.pop_front().unwrap();
            rx.accept(seq, &packet, |pcm| r.push(*pcm));
        }
        if now % 20 == 0 {
            let played = pull(&mut aux, &r, ms, &mut out);
            started |= played;
            if started && now < secs as u64 * 1000 {
                silent.push(!played);
            }
        }
    }
    (out, silent)
}

/// The same link through the receive path as it was before: decode what arrives and
/// nothing else, and take one frame per step from the ring if one happens to be there.
fn over_a_bad_link_the_old_way(secs: usize, loss: f64, stall_ms: u64) -> Vec<i16> {
    let mut enc = codec::Encoder::audio_stereo_cbr(SAMPLE_RATE, SCREEN_AUDIO_BITRATE).unwrap();
    let mut dec = codec::Decoder::stereo(SAMPLE_RATE).unwrap();
    let mut rng = Lcg(0x5eed);
    let mut wire = std::collections::VecDeque::new();
    let mut buf = [0u8; 512];
    let (mut last_arrival, mut stall_until) = (0u64, 0u64);
    for seq in 0..(secs * 50) as u64 {
        let n = enc.encode(&tone(seq as usize), &mut buf).unwrap();
        let sent = seq * 20;
        if sent >= stall_until && rng.next() < 1.0 / 100.0 {
            stall_until = sent + (rng.next() * stall_ms as f64) as u64;
        }
        if rng.next() < loss {
            continue;
        }
        let arrival = (sent + 30 + (rng.next() * 15.0) as u64)
            .max(stall_until)
            .max(last_arrival);
        last_arrival = arrival;
        wire.push_back((arrival, buf[..n].to_vec()));
    }
    // Voice's ring depth, which is what shared audio used to get.
    let r = FrameRing::<AuxFrame>::new(24, &probe::AUX_PUSH, &probe::AUX_DROP);
    let mut out = Vec::new();
    for now in 0..(secs as u64 * 1000) {
        while wire.front().is_some_and(|(at, _)| *at <= now) {
            let (_, packet) = wire.pop_front().unwrap();
            let mut pcm = [0i16; FRAME];
            if dec.decode(&packet, &mut pcm).is_ok() {
                r.push(pcm);
            }
        }
        if now % 20 == 0 {
            // Trimmed to voice's allowance, as the shared `Jitter` did.
            r.trim_to(Jitter::MIN_ALLOW + Jitter::TRIM_SLACK);
            out.extend_from_slice(&r.pop().unwrap_or([0i16; FRAME]));
        }
    }
    out
}

/// How much of `pcm` is hard silence in the middle of the audio: 20 ms steps that are
/// all zero, between the first and last that are not.
fn holes(pcm: &[i16]) -> usize {
    let quiet: Vec<bool> = pcm
        .chunks(FRAME)
        .map(|f| f.iter().all(|v| *v == 0))
        .collect();
    let (Some(first), Some(last)) = (
        quiet.iter().position(|q| !q),
        quiet.iter().rposition(|q| !q),
    ) else {
        return 0;
    };
    quiet[first..last].iter().filter(|q| **q).count()
}

/// The loudest corner a concealed, buffered stream may have in it.
///
/// Read against two measurements of the same tone through the same codec: a perfect
/// link peaks at about 270 (that is the codec), and a single hard hole — a frame of
/// silence cut into the waveform — is about 9 000. Concealed loss sits around 600:
/// libopus' extrapolation meeting the real signal again. Anything in the thousands is
/// an edge somebody will hear.
const NO_CLICK: i32 = 1500;

/// Before and after, on one link: five percent loss and stalls of up to 300 ms, for a
/// minute. This is the report the change answers, as numbers.
#[test]
fn the_old_receive_path_crackles_on_a_bad_link_and_this_one_does_not() {
    let old = over_a_bad_link_the_old_way(60, 0.05, 300);
    let (new, _) = over_a_bad_link(500, 60, 0.05, 300);
    eprintln!(
        "one minute, 5 % loss, 300 ms stalls — before: {} holes, sharpest corner {}; after: {} holes, sharpest corner {}",
        holes(&old),
        sharpest(&old),
        holes(&new),
        sharpest(&new)
    );
    assert!(
        holes(&old) > 50 && sharpest(&old) > NO_CLICK * 3,
        "the old path was expected to crackle here — if it does not, this link no longer tests anything"
    );
    assert_eq!(holes(&new), 0);
    assert!(sharpest(&new) < NO_CLICK);
}

/// The acceptance test for the whole change: at a depth that covers the link's stalls,
/// a lossy, jittery link produces **no silence and no edges**. Five percent loss and
/// stalls of up to 300 ms, a 500 ms buffer, a minute of audio.
#[test]
fn a_lossy_jittery_link_does_not_crackle_at_a_depth_that_covers_it() {
    let (pcm, silent) = over_a_bad_link(500, 60, 0.05, 300);
    let dry = silent.iter().filter(|s| **s).count();
    let corner = sharpest(&pcm);
    eprintln!(
        "500 ms buffer, 5 % loss, 300 ms stalls: {dry} silent steps, sharpest corner {corner}"
    );
    assert_eq!(dry, 0, "the buffer ran dry {dry} times");
    assert_eq!(holes(&pcm), 0, "silence was cut into the audio");
    assert!(corner < NO_CLICK, "an edge reached the speaker: {corner}");
}

/// And when the depth does *not* cover the link — 150 ms against the same 300 ms
/// stalls — it runs dry, as it must, and still does not click.
#[test]
fn a_buffer_too_shallow_for_the_link_goes_quiet_but_never_clicks() {
    let (pcm, silent) = over_a_bad_link(150, 60, 0.05, 300);
    let dry = silent.iter().filter(|s| **s).count();
    let corner = sharpest(&pcm);
    eprintln!("150 ms buffer, same link: {dry} silent steps, sharpest corner {corner}");
    assert!(dry > 0, "the link was meant to outrun a 150 ms buffer");
    assert!(corner < NO_CLICK, "running dry left an edge: {corner}");
}

/// Automatic on the same link: some silence while it learns, none once it has.
#[test]
fn automatic_settles_on_a_bad_link_within_the_first_minute() {
    let (pcm, silent) = over_a_bad_link(0, 120, 0.05, 300);
    let (early, late) = silent.split_at(silent.len() / 2);
    let (early, late) = (
        early.iter().filter(|s| **s).count(),
        late.iter().filter(|s| **s).count(),
    );
    let corner = sharpest(&pcm);
    eprintln!("automatic, same link: {early} silent steps in the first minute, {late} in the second, sharpest corner {corner}");
    assert_eq!(late, 0, "still running dry after a minute of the same link");
    assert!(corner < NO_CLICK, "an edge reached the speaker: {corner}");
}

/// The baseline the bounds above are read against: the same codec over a perfect link.
#[test]
fn a_clean_link_sets_the_bar() {
    let (pcm, silent) = over_a_bad_link(0, 20, 0.0, 0);
    assert_eq!(silent.iter().filter(|s| **s).count(), 0);
    let corner = sharpest(&pcm);
    eprintln!("clean link: sharpest corner {corner}");
    assert!(corner < NO_CLICK / 3);
}
