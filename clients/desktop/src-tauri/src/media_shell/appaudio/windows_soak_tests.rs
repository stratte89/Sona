//! The soak: one continuous tone from a separate player, through one include-mode
//! capture, for an hour and more — looking for the Windows bug that turns a
//! process-loopback stream crackly after ten minutes to hours, below build 26100 (OBS
//! issue 8064), and for whether re-creating the capture keeps it clean.
//!
//! Opt-in: `SONA_SOAK_MINUTES=<n>` runs it; without it, it says `NOT RUN`.
//! `SONA_PROCLOOP_REFRESH_SECS=0` turns re-creation off for the comparison leg. Every
//! minute it prints the tone's level, how far below it everything that is not the tone
//! lies (the noise figure: −90 dB or so is a clean 16-bit capture, a crackle is tens of
//! dB worse), frames received against the clock, and re-creations so far.

use std::sync::atomic::Ordering;

use super::super::super::capture::refresh_interval;
use super::*;

/// Level of the tone (dBFS) and the noise figure (dB of everything else below it) of
/// one second of the left channel.
fn second(pcm: &[i16]) -> (f64, f64) {
    let x: Vec<f64> = pcm.chunks_exact(2).map(|p| p[0] as f64 / 32768.0).collect();
    let a = level(&x, RATE, SHARED_HZ);
    let tone = a * a / 2.0;
    let total = x.iter().map(|v| v * v).sum::<f64>() / x.len().max(1) as f64;
    let rest = (total - tone).max(1e-14);
    (db(a), 10.0 * (rest / tone.max(1e-14)).log10())
}

fn median(v: &mut [f64]) -> f64 {
    v.sort_by(|a, b| a.total_cmp(b));
    v.get(v.len() / 2).copied().unwrap_or(f64::NAN)
}

#[test]
fn soak_one_capture_for_an_hour() {
    let Some(minutes) = std::env::var("SONA_SOAK_MINUTES")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
    else {
        eprintln!("soak: NOT RUN — set SONA_SOAK_MINUTES");
        return;
    };
    let _engine = engine();
    let _com = Com::enter();
    if !have_output("soak") {
        return;
    }
    let player = Player::sibling(PLAY, &format!("{SHARED_HZ}:{}", minutes * 60 + 600));
    player.wait_until_playing();
    let mixer = Arc::new(Mixer::default());
    let mut captures = Captures::new(mixer.clone());
    let want = Want {
        everything_else: false,
        by_app: false,
        apps: vec![id_of(player.pid)],
    };
    listen(&mut captures, &mixer, &want, Duration::from_secs(2));
    let tally = captures
        .taps
        .values()
        .next()
        .map(|(tap, _)| tap.tally.clone())
        .expect("the player is not being captured");
    eprintln!(
        "soak: build {}, re-creating the capture every {:?}, {minutes} minutes of {SHARED_HZ} Hz at {:.1} dBFS",
        os_build(),
        refresh_interval(),
        db(AMPLITUDE)
    );
    let refreshing = refresh_interval().is_some();
    let (mut baseline, mut worst_minute, mut worst_second) =
        (None::<(f64, f64)>, (f64::MIN, 0), (f64::MIN, 0, 0));
    let mut failures = Vec::new();
    for minute in 1..=minutes {
        let (frames_then, then) = (tally.frames.load(Ordering::Relaxed), Instant::now());
        let (mut levels, mut figures) = (Vec::new(), Vec::new());
        for s in 0..60 {
            let (pcm, _, notes) = listen(&mut captures, &mixer, &want, Duration::from_secs(1));
            if !notes.is_empty() {
                eprintln!("soak: minute {minute}: reconcile reported {notes:?}");
            }
            let (l, nf) = second(&pcm);
            if nf > worst_second.0 {
                worst_second = (nf, minute, s);
            }
            levels.push(l);
            figures.push(nf);
        }
        let worst_here = figures.iter().copied().fold(f64::MIN, f64::max);
        let (level_m, nf_m) = (median(&mut levels), median(&mut figures));
        let got = tally.frames.load(Ordering::Relaxed) - frames_then;
        let due = then.elapsed().as_secs_f64() * RATE;
        eprintln!(
            "soak: minute {minute:>3}: tone {level_m:.1} dBFS, noise {nf_m:.1} dB re tone (median; worst second {worst_here:.1}), frames {got} for {due:.0} due ({:+.0} ppm), re-created {} times",
            (got as f64 - due) / due * 1e6,
            tally.refreshes.load(Ordering::Relaxed)
        );
        if nf_m > worst_minute.0 {
            worst_minute = (nf_m, minute);
        }
        let (base_level, base_nf) = *baseline.get_or_insert((level_m, nf_m));
        // The limit, from the first minute: its median noise, but no cleaner than −70 dB,
        // plus 20 dB. Floored because a clean capture through the mix wanders: the
        // three-minute check (run 47472155476) measured minute medians of −124.9, −74.4
        // and −124.9 dB never re-created and −79.4, −72.2, −74.0 re-created — a mixer
        // seam in a second dominates a residual that small. So the limit is about
        // −50 dB re the tone: 22 dB above the worst clean minute seen, and a crackle loud
        // enough to be reported is far above it. A single re-creation seam moves one
        // second in sixty, not the median.
        let limit = base_nf.max(-70.0) + 20.0;
        if refreshing && (nf_m > limit || level_m < base_level - 3.0) {
            failures.push(format!(
                "minute {minute}: tone {level_m:.1} dBFS, noise {nf_m:.1} dB (first minute {base_level:.1} / {base_nf:.1})"
            ));
        }
    }
    eprintln!(
        "soak: VERDICT ({}): worst minute's median noise {:.1} dB at minute {}; worst single second {:.1} dB at minute {} second {}; first minute {:?}",
        if refreshing { "re-created" } else { "never re-created" },
        worst_minute.0,
        worst_minute.1,
        worst_second.0,
        worst_second.1,
        worst_second.2,
        baseline
    );
    assert!(
        failures.is_empty(),
        "a re-created capture degraded: {failures:?}"
    );
}
