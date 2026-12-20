//! The measuring half of [`super::twoway_test`]: where my programme sits in what was
//! captured, the canceller chain run over a recording frame by frame, and the numbers.

use client_core::media::SCREEN_AUDIO_SAMPLES;

use super::twoway_scene::{self as scene, db, locate, SR};
use super::twoway_test::{Take, FRAME, START};

fn mono(stereo: &[i16]) -> Vec<f32> {
    stereo
        .chunks_exact(2)
        .map(|p| (p[0] as f32 + p[1] as f32) / 2.0 / 32768.0)
        .collect()
}

/// Where my programme sits in a captured stream, second by second: `stream[t]` holds
/// its sample `t + offset`. Per second, because the other application is a real one and
/// can underrun — each time it does, its audio slips against everything else. The
/// seconds either side of a slip are left out of every sum.
struct Offsets {
    at: Vec<i64>,
    slipped: Vec<bool>,
}

impl Offsets {
    /// For a programme that is silence: nothing to find, nothing to take away, and every
    /// second judged — all of what was captured is theirs.
    fn none(samples: usize) -> Offsets {
        let secs = samples / SR + 1;
        Offsets {
            at: vec![0; secs],
            slipped: vec![false; secs],
        }
    }
    fn of(&self, t: usize) -> i64 {
        self.at[(t / SR).min(self.at.len() - 1)]
    }
    fn clean(&self, t: usize) -> bool {
        !self.slipped[(t / SR).min(self.slipped.len() - 1)]
    }
}

fn track(stream: &[f32], mine: &[f32]) -> Option<Offsets> {
    if mine.iter().all(|s| *s == 0.0) {
        eprintln!("my programme is silence: everything captured is counted as theirs");
        return Some(Offsets::none(stream.len()));
    }
    // Anchored somewhere it is plainly there: not in a gap, not across a slip. And never
    // before the capture began: the programme was already playing when it did, so it
    // sits at or after its own start. (The drums and the bass repeat every few bars; a
    // capture that is an exact copy, as one taken app by app is, matches an earlier bar
    // as well as the right one.)
    let Some((at, k)) = [10, 20, 30].into_iter().find_map(|at| {
        let (k, r) = locate(&stream[at * SR..(at + 2) * SR], &mine[at * SR..]);
        (r >= 0.5).then_some((at, k + at * SR))
    }) else {
        eprintln!("my programme is not in the stream");
        return None;
    };
    let mut prev = k as i64 - (at * SR) as i64;
    let mut at = Vec::new();
    for w in 0..stream.len() / SR {
        let from = (w as i64 * SR as i64 + prev - 4096).max(0) as usize;
        let to = (w * SR + SR + 4096)
            .saturating_add_signed(prev as isize)
            .min(mine.len());
        if to <= from + SR {
            break;
        }
        let (k, _) = locate(&stream[w * SR..(w + 1) * SR], &mine[from..to]);
        prev = (from + k) as i64 - (w * SR) as i64;
        at.push(prev);
    }
    if at.is_empty() {
        eprintln!("my programme could not be followed through the stream");
        return None;
    }
    let slipped: Vec<bool> = (0..at.len())
        .map(|w| (w > 0 && at[w] != at[w - 1]) || (w + 1 < at.len() && at[w] != at[w + 1]))
        .collect();
    eprintln!(
        "my programme sits at {} .. {}, slipping {} times",
        at[0],
        at[at.len() - 1],
        (1..at.len()).filter(|w| at[*w] != at[w - 1]).count()
    );
    Some(Offsets { at, slipped })
}

/// My programme, as it should appear at stream index `t` (both channels).
fn mine_at(take: &Take, offsets: &Offsets, t: usize) -> [f32; 2] {
    let i = t as i64 + offsets.of(t);
    if i < 0 {
        return [0.0; 2];
    }
    take.mine.get(i as usize).copied().unwrap_or([0.0; 2])
}

/// The floor's verdict on every sample, and the canceller's on every frame: the replay.
struct Frames {
    locked: Vec<bool>,
    lag: Vec<Option<f64>>,
    gain: Vec<f32>,
    pre: Vec<i16>,
    out: Vec<i16>,
}

/// Run the capture loop of `system_audio_thread` over a recorded (bypassed) capture.
///
/// Same order, same objects: one reference block per frame through a [`RefReader`] that
/// sees the reference exactly as far as it had been published when the frame arrived,
/// the suppressor, the floor, the five-second report that decides `idle_lock`, the wide
/// scan every two seconds while unlocked. A second floor fed identically ducks a constant
/// frame, which reads its gain out sample by sample.
fn replay(take: &Take) -> Frames {
    use crate::aec::{Duck, EchoSuppressor, Pull, RefReader, Reference, WideScan, MAX_LAG_SAMPLES};
    let reference = Reference::detached();
    let token = reference.claim();
    let mut published = 0usize;
    let mut reader = RefReader::default();
    let mut suppressor = EchoSuppressor::new();
    let mut wide = WideScan::new();
    let (mut duck, mut twin) = (Duck::new(), Duck::new());
    let mut idle_lock = false;
    let mut blk = [0.0f32; FRAME];
    let mut f = Frames {
        locked: Vec::new(),
        lag: Vec::new(),
        gain: Vec::new(),
        pre: Vec::new(),
        out: Vec::new(),
    };
    for (i, wpos) in take.wpos_at.iter().enumerate() {
        if i % 250 == 249 {
            let r = suppressor.report();
            idle_lock = r.lag.is_some() && r.ref_rms > 2.0 && r.db < 0.3;
            let ducked = duck.take_ducked();
            twin.take_ducked();
            eprintln!(
                "  replay {:>4.0} s: {}, ducked {} ms (corr {:.2}, peak {:.1}x, ref {:.1}, cap {:.1})",
                i as f64 / 50.0,
                match r.lag {
                    Some(l) => format!("locked at {:.0} ms, removed {:.1} dB", l / 48.0, r.db),
                    None => "NOT LOCKED".into(),
                },
                ducked * 20,
                r.corr,
                r.dominance,
                r.ref_rms,
                r.cap_rms
            );
        }
        let want = ((wpos - take.ref_from) as usize).min(take.refs.len());
        if want > published {
            reference.publish(token, &take.refs[published..want]);
            published = want;
        }
        let mut frame = [0i16; SCREEN_AUDIO_SAMPLES];
        frame.copy_from_slice(
            &take.frames[i * SCREEN_AUDIO_SAMPLES..(i + 1) * SCREEN_AUDIO_SAMPLES],
        );
        if reader.pull_detail(&reference, &mut blk) != Pull::Aligned {
            if i > 0 {
                eprintln!("  replay: re-seat at frame {i}");
            }
            suppressor.reset_alignment();
            wide.restart();
        }
        wide.push(&frame);
        suppressor.process(&mut frame, &blk);
        f.pre.extend_from_slice(&frame);
        let locked = suppressor.locked();
        let reach = if locked {
            0
        } else {
            (3 * SR + MAX_LAG_SAMPLES) / FRAME
        };
        duck.apply(&mut frame, &blk, locked, reach);
        let mut unit = [16384i16; SCREEN_AUDIO_SAMPLES];
        twin.apply(&mut unit, &blk, locked, reach);
        f.gain
            .extend(unit.iter().step_by(2).map(|s| *s as f32 / 16384.0));
        f.out.extend_from_slice(&frame);
        f.locked.push(locked);
        f.lag.push(suppressor.lag_now());
        if i % 100 == 99 && (!locked || idle_lock) {
            if let Some(lag) = wide.look(&reference, reader.position()) {
                if lag + 4800 > MAX_LAG_SAMPLES {
                    eprintln!("  replay: wide scan moved the reader for {lag} samples");
                    reader.shift_back((lag - 4800) as u64);
                    suppressor.reset_alignment();
                    wide.restart();
                }
            }
        }
    }
    f
}

/// The numbers for one scene.
#[derive(Default)]
pub(super) struct Row {
    pub(super) locked: f64,
    /// Of the frames judged, locked within two samples of where the echo really was.
    pub(super) aligned: f64,
    pub(super) first_lock: f64,
    pub(super) losses: usize,
    pub(super) jumps: usize,
    pub(super) ducked_start: f64,
    pub(super) ducked: f64,
    pub(super) episodes: usize,
    pub(super) longest: f64,
    pub(super) level: f64,
    pub(super) echo_vs_mine: f64,
    pub(super) erle_canceller: f64,
    pub(super) erle_sent: f64,
    pub(super) back_vs_mine: f64,
    pub(super) back_worst: f64,
}

/// Count the floor's work in per-frame gains: share of frames turned down, how many
/// separate times, the longest, and what it cost my programme's level on average.
fn floor_stats(row: &mut Row, frame_gain: &[f32]) {
    let down: Vec<bool> = frame_gain.iter().map(|g| *g < 0.999).collect();
    let pct = |v: &[bool]| 100.0 * v.iter().filter(|d| **d).count() as f64 / v.len().max(1) as f64;
    row.ducked_start = pct(&down[..START.min(down.len())]);
    let steady = &down[START.min(down.len())..];
    row.ducked = pct(steady);
    let mut run = 0usize;
    for (i, d) in steady.iter().enumerate() {
        if *d {
            run += 1;
            if i == 0 || !steady[i - 1] {
                row.episodes += 1;
            }
            row.longest = row.longest.max(run as f64 * 20.0);
        } else {
            run = 0;
        }
    }
    let g2: f64 = frame_gain[START.min(frame_gain.len())..]
        .iter()
        .map(|g| (*g as f64).powi(2))
        .sum::<f64>()
        / steady.len().max(1) as f64;
    row.level = db(g2);
}

/// My programme's level in the capture, fitted: the sink is a digital mix, so this is one
/// number, and everything the fit leaves over is their sound coming back.
fn programme_gain(take: &Take, offset: &Offsets, from: usize) -> f64 {
    let (mut pm, mut mm) = (0.0f64, 0.0f64);
    for t in (from..take.frames.len() / 2).filter(|t| offset.clean(*t)) {
        let m = mine_at(take, offset, t);
        for (c, m) in m.iter().map(|v| *v as f64).enumerate() {
            pm += take.frames[2 * t + c] as f64 / 32768.0 * m;
            mm += m * m;
        }
    }
    pm / mm.max(1e-12)
}

/// The same recording with my programme swapped out (`SONA_TWOWAY_SUBST`): `echo` takes
/// it away, `noise` puts white noise of the same level in its place. Separates "the
/// canceller cannot follow this reference" from "it cannot follow it under *this*
/// disturbance".
fn substitute(take: &Take, offset: &Offsets, g: f64, mode: &str) -> Take {
    let n = take.frames.len() / 2;
    let reach = offset.at.iter().copied().max().unwrap_or(0).max(0) as usize;
    let mut mine = vec![[0.0f32; 2]; reach + n];
    let mut frames = take.frames.clone();
    let mut noise = scene::Rng(77);
    for t in 0..n {
        let m = mine_at(take, offset, t);
        let swap = if mode == "noise" {
            [noise.next() * 0.277, noise.next() * 0.277]
        } else {
            [0.0; 2]
        };
        if t as i64 + offset.of(t) >= 0 {
            mine[(t as i64 + offset.of(t)) as usize] = swap;
        }
        for c in 0..2 {
            let echo = take.frames[2 * t + c] as f64 / 32768.0 - g * m[c] as f64;
            frames[2 * t + c] = ((echo + swap[c] as f64).clamp(-1.0, 1.0) * 32767.0) as i16;
        }
    }
    eprintln!("my programme replaced by {mode}");
    Take {
        frames,
        wpos_at: take.wpos_at.clone(),
        refs: take.refs.clone(),
        ref_from: take.ref_from,
        mine,
    }
}

pub(super) fn measure_replay(take: &Take) -> Option<Row> {
    let cap = mono(&take.frames);
    let mine: Vec<f32> = take.mine.iter().map(|s| (s[0] + s[1]) / 2.0).collect();
    let offset = track(&cap, &mine)?;
    let offset = &offset;
    let swapped;
    let take = match std::env::var("SONA_TWOWAY_SUBST") {
        Ok(mode) => {
            swapped = substitute(take, offset, programme_gain(take, offset, 0), &mode);
            &swapped
        }
        Err(_) => take,
    };
    let f = replay(take);
    let n = f.locked.len();
    let mut row = Row::default();
    let steady = START..n;
    row.locked = 100.0 * f.locked[steady.clone()].iter().filter(|l| **l).count() as f64
        / steady.len() as f64;
    row.first_lock = f.locked.iter().position(|l| *l).unwrap_or(n) as f64 / 50.0;
    for i in steady.clone().skip(1) {
        row.losses += (f.locked[i - 1] && !f.locked[i]) as usize;
        if let (Some(a), Some(b)) = (f.lag[i - 1], f.lag[i]) {
            row.jumps += ((a - b).abs() > 960.0) as usize;
        }
    }
    let lags: Vec<f64> = f.lag[steady.clone()].iter().flatten().copied().collect();
    if !lags.is_empty() {
        let mean = lags.iter().sum::<f64>() / lags.len() as f64;
        let sd = (lags.iter().map(|l| (l - mean).powi(2)).sum::<f64>() / lags.len() as f64).sqrt();
        let (lo, hi) = lags
            .iter()
            .fold((f64::MAX, f64::MIN), |(a, b), l| (a.min(*l), b.max(*l)));
        eprintln!("lag while locked: mean {mean:.1}, sd {sd:.2}, {lo:.1}..{hi:.1} samples");
    }
    let frame_gain: Vec<f32> = f
        .gain
        .chunks_exact(FRAME)
        .map(|c| c.iter().copied().fold(1.0, f32::min))
        .collect();
    floor_stats(&mut row, &frame_gain);

    let lat = crate::aec::LATENCY;
    let g = match programme_gain(take, offset, steady.start * FRAME) {
        g if g.is_finite() && g > 0.0 => g,
        _ => 1.0,
    };
    // Where the echo really is, second by second, in the suppressor's own terms: capture
    // sample `t` was paired with reference index `seat + t`, and the echo of reference
    // `r` lands at `r + lag`. Measured on the capture with my programme taken out, and
    // per second because the path can move (a sound server that resyncs a stream moves
    // it by a buffer's worth, for good).
    let seat = (take.wpos_at[0] - take.ref_from) as usize - FRAME;
    let mut truth: Vec<Option<f64>> = Vec::new();
    let mut guess = None::<usize>;
    for w in 0..n * FRAME / SR {
        let at = w * SR;
        let echo: Vec<f32> = (at..at + SR)
            .map(|t| {
                let m = mine_at(take, offset, t);
                (0..2)
                    .map(|c| take.frames[2 * t + c] as f32 / 32768.0 - g as f32 * m[c])
                    .sum::<f32>()
                    / 2.0
            })
            .collect();
        let quiet = echo.iter().map(|v| v * v).sum::<f32>() / (SR as f32) < 1e-6;
        let span = guess.map_or(SR / 2, |_| 8192);
        let from = (seat + at).saturating_sub(guess.unwrap_or(0) + span);
        let to = (seat + at + SR + span)
            .saturating_sub(guess.unwrap_or(0))
            .min(take.refs.len());
        if quiet || !offset.clean(at) || to <= from + SR {
            truth.push(None);
            continue;
        }
        let (k, r) = locate(&echo, &take.refs[from..to]);
        if r < 0.9 {
            truth.push(None);
            continue;
        }
        let lag = seat + at - from - k;
        guess = Some(lag);
        truth.push(Some(lag as f64));
    }
    let moves = truth
        .iter()
        .flatten()
        .collect::<Vec<_>>()
        .windows(2)
        .filter(|w| w[0] != w[1])
        .count();
    eprintln!(
        "the echo is really {:?} samples behind at first; the path moved {moves} times",
        truth.iter().flatten().next()
    );
    // Frames locked on to the delay the echo really had, within two samples.
    let (mut judged, mut right) = (0usize, 0usize);
    for i in steady.clone() {
        if let (Some(l), Some(Some(t))) = (f.lag[i], truth.get(i * FRAME / SR)) {
            judged += 1;
            right += ((l - t).abs() <= 2.0) as usize;
        }
    }
    row.aligned = 100.0 * right as f64 / judged.max(1) as f64;
    let timeline = std::env::var_os("SONA_TWOWAY_TIMELINE").is_some();
    let (mut w_in, mut w_pre) = (0.0f64, 0.0f64);
    let (mut e_in, mut e_mine, mut e_pre, mut e_out, mut e_kept) = (0.0f64, 0.0, 0.0, 0.0, 0.0);
    let mut windows = Vec::new();
    let (mut w_res, mut w_kept) = (0.0f64, 0.0f64);
    for t in steady.start * FRAME..n * FRAME {
        let m = mine_at(take, offset, t);
        let m_late = if t >= lat {
            mine_at(take, offset, t - lat)
        } else {
            [0.0; 2]
        };
        let gain = f.gain[t] as f64;
        let clean = offset.clean(t) && offset.clean(t.saturating_sub(lat));
        for c in (0..2).filter(|_| clean) {
            let echo = take.frames[2 * t + c] as f64 / 32768.0 - g * m[c] as f64;
            e_in += echo * echo;
            e_mine += (g * m[c] as f64).powi(2);
            let pre = f.pre[2 * t + c] as f64 / 32768.0 - g * m_late[c] as f64;
            e_pre += pre * pre;
            w_in += echo * echo;
            w_pre += pre * pre;
            let kept = gain * g * m_late[c] as f64;
            let back = f.out[2 * t + c] as f64 / 32768.0 - kept;
            e_out += back * back;
            e_kept += kept * kept;
            w_res += back * back;
            w_kept += kept * kept;
        }
        if (t + 1) % SR == 0 && w_kept > 0.0 {
            windows.push(db(w_res / w_kept));
            if timeline {
                let frame = t / FRAME;
                eprintln!(
                    "  {:>3} s  lag {:>8}  canceller {:>5.1} dB  floor {:.2}  back {:>6.1} dB",
                    (t + 1) / SR,
                    match (
                        f.lag[frame],
                        truth.get(frame * FRAME / SR).copied().flatten()
                    ) {
                        (Some(l), Some(t)) => format!("{:+.0}", l - t),
                        (Some(_), None) => "?".into(),
                        _ => "-".into(),
                    },
                    db(w_in / w_pre.max(1e-12)),
                    f.gain[t + 1 - SR..=t].iter().copied().fold(1.0, f32::min),
                    windows.last().copied().unwrap_or(0.0)
                );
            }
        }
        if (t + 1) % SR == 0 {
            (w_res, w_kept, w_in, w_pre) = (0.0, 0.0, 0.0, 0.0);
        }
    }
    eprintln!("my programme in the capture at gain {g:.4}");
    row.echo_vs_mine = db(e_in / e_mine);
    row.erle_canceller = db(e_in / e_pre);
    row.erle_sent = db(e_in / e_out);
    row.back_vs_mine = db(e_out / e_kept);
    windows.sort_by(|a, b| a.total_cmp(b));
    row.back_worst = windows.last().copied().unwrap_or(0.0);
    Some(row)
}

/// Production's own output: the floor read off my programme's level frame by frame, and
/// what is left once my programme at that level is taken away.
pub(super) fn measure_live(take: &Take) -> Option<Row> {
    let out = mono(&take.frames);
    let mine: Vec<f32> = take.mine.iter().map(|s| (s[0] + s[1]) / 2.0).collect();
    let offset = track(&out, &mine)?;
    let offset = &offset;
    let n = take.wpos_at.len();
    let mut fits = Vec::with_capacity(n);
    for i in 0..n {
        if !offset.clean(i * FRAME) || !offset.clean((i + 1) * FRAME - 1) {
            fits.push((f64::NAN, 0.0));
            continue;
        }
        let (mut om, mut mm) = (0.0f64, 0.0f64);
        for t in i * FRAME..(i + 1) * FRAME {
            let m = mine_at(take, offset, t);
            for (c, m) in m.iter().map(|v| *v as f64).enumerate() {
                om += take.frames[2 * t + c] as f64 / 32768.0 * m;
                mm += m * m;
            }
        }
        fits.push((om / mm.max(1e-12), mm));
    }
    // A frame my programme says nothing in (a pause in speech; all of a silent one) has
    // no level to read off.
    let audible = |f: &(f64, f64)| f.0.is_finite() && f.1 > 1e-3;
    let mut level: Vec<f64> = fits[START..]
        .iter()
        .filter(|f| audible(f))
        .map(|f| f.0)
        .collect();
    level.sort_by(|a, b| a.total_cmp(b));
    let g = level.get(level.len() / 2).copied().unwrap_or(1.0);
    // A second either side of a slip is not judged: counted as untouched.
    let frame_gain: Vec<f32> = fits
        .iter()
        .map(|f| if audible(f) { (f.0 / g) as f32 } else { 1.0 })
        .collect();
    let mut row = Row::default();
    // Read off a fit, which whatever is left of their sound disturbs by a few per cent
    // a frame: only the floor's −20 dB (a gain of 0.1, and the ramp back up from it)
    // counts as turned down.
    let marked: Vec<f32> = frame_gain
        .iter()
        .map(|a| if *a < 0.5 { 0.0 } else { 1.0 })
        .collect();
    floor_stats(&mut row, &marked);
    row.level = db(frame_gain[START..]
        .iter()
        .map(|a| (*a as f64).powi(2))
        .sum::<f64>()
        / (n - START) as f64);
    // What went in, from the reference: a digital mix at unity, both channels, as far
    // back as the bypassed runs measure the echo (37 ms here) behind the block the reader
    // pairs with each frame.
    const ECHO: usize = 1792;
    let (mut e_in, mut e_out, mut e_kept) = (0.0f64, 0.0f64, 0.0f64);
    let first = (take.wpos_at[0] - take.ref_from) as usize;
    for i in (START..n).filter(|i| fits[*i].0.is_finite()) {
        let r = (first + i * FRAME).saturating_sub(FRAME + ECHO);
        e_in += 2.0
            * take
                .refs
                .get(r..r + FRAME)
                .map_or(0.0, |b| b.iter().map(|s| (*s as f64).powi(2)).sum::<f64>());
        for t in i * FRAME..(i + 1) * FRAME {
            let m = mine_at(take, offset, t);
            for (c, m) in m.iter().map(|v| *v as f64).enumerate() {
                let kept = fits[i].0 * m;
                let back = take.frames[2 * t + c] as f64 / 32768.0 - kept;
                e_out += back * back;
                e_kept += kept * kept;
            }
        }
    }
    row.erle_sent = db(e_in / e_out);
    row.back_vs_mine = db(e_out / e_kept);
    row.echo_vs_mine = db(e_in / e_kept);
    let judged = 2.0 * FRAME as f64 * (START..n).filter(|i| fits[*i].0.is_finite()).count() as f64;
    eprintln!(
        "their sound as played {:.1} dBFS; left over once my programme is taken out of what was sent {:.1} dBFS",
        db(e_in / judged.max(1.0)),
        db(e_out / judged.max(1.0))
    );
    // Holes in what was sent: frames far quieter than my programme ever is while it is
    // sounding, and the longest run of them. Below −30 dB of its usual level, so that
    // the floor's −20 dB is not counted as one. Frames where my programme itself is
    // silent (a pause in speech, a silent programme) are not judged.
    let mut level: Vec<f64> = take
        .frames
        .chunks_exact(SCREEN_AUDIO_SAMPLES)
        .map(|f| f.iter().map(|s| (*s as f64).powi(2)).sum::<f64>())
        .collect();
    let quiet = {
        let mut sorted: Vec<f64> = level
            .iter()
            .enumerate()
            .filter(|(i, _)| fits.get(*i).is_some_and(audible))
            .map(|(_, e)| *e)
            .collect();
        sorted.sort_by(|a, b| a.total_cmp(b));
        sorted.get(sorted.len() / 2).copied().unwrap_or(0.0) * 0.001
    };
    for (i, e) in level.iter_mut().enumerate() {
        *e = (*e < quiet && fits.get(i).is_some_and(audible)) as u8 as f64;
    }
    let (mut holes, mut run, mut longest) = (0usize, 0usize, 0usize);
    for (i, hole) in level.iter().enumerate().skip(START) {
        if *hole > 0.0 {
            holes += 1;
            run += 1;
            longest = longest.max(run);
        } else {
            if run >= 3 {
                eprintln!(
                    "  a {} ms gap at {:.1} s",
                    run * 20,
                    (i - run) as f64 / 50.0
                );
            }
            run = 0;
        }
    }
    eprintln!(
        "gaps in what was sent: {holes} near-silent frames after the first {} s, the longest {} ms",
        START / 50,
        longest * 20
    );
    row.locked = f64::NAN;
    row.aligned = f64::NAN;
    row.first_lock = f64::NAN;
    row.erle_canceller = f64::NAN;
    row.back_worst = f64::NAN;
    Some(row)
}
