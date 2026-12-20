use super::*;

fn stream(index: u32, pid: Option<u32>, app: &str, media: &str) -> Stream {
    Stream {
        index,
        sink: 0,
        pid,
        app: app.into(),
        binary: String::new(),
        media: media.into(),
        corked: false,
    }
}

#[test]
fn one_row_per_application_however_many_streams_it_has_open() {
    let snap = Snapshot {
        streams: vec![
            stream(1, Some(900_001), "Firefox", "Some video"),
            stream(2, Some(900_001), "Firefox", "AudioStream"),
            stream(3, Some(900_002), "mpv", "Playback"),
            stream(4, Some(900_003), "mpv", "film.mkv"),
        ],
        clients: Vec::new(),
        slots_taken: 0,
    };
    let rows = rows(&snap);
    assert_eq!(rows.len(), 3, "{rows:?}");
    assert_eq!(rows[0].name, "Firefox");
    assert_eq!(rows[0].detail, "Some video + 1 more");
    // Two players are two rows, told apart by what they are playing — and a media
    // name that says nothing is not shown as if it did.
    assert_eq!(
        (rows[1].name.as_str(), rows[1].detail.as_str()),
        ("mpv", "")
    );
    assert_eq!(rows[2].detail, "film.mkv");
    assert_ne!(rows[1].id, rows[2].id);
}

#[test]
fn our_own_audio_is_never_offered() {
    let me = std::process::id();
    let snap = Snapshot {
        streams: vec![
            stream(1, Some(me), "ALSA plug-in [sona-desktop]", "playback"),
            stream(2, None, "Sona", "ringtone"),
            stream(3, Some(900_001), "Sonata", "a different program entirely"),
        ],
        clients: Vec::new(),
        slots_taken: 0,
    };
    let rows = rows(&snap);
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].name, "Sonata");
}

/// cpal's PulseAudio host: the server reports its own process id for the stream, and
/// only the name cpal gave the connection says it is ours.
#[test]
fn the_calls_playout_through_cpals_pulse_host_is_ours() {
    let me = std::process::id();
    let snap = Snapshot {
        streams: vec![
            stream(1, Some(1), &format!("cpal-pulseaudio-{me}"), "playback"),
            stream(2, Some(1), "cpal-pulseaudio-1", "someone else's cpal"),
        ],
        clients: Vec::new(),
        slots_taken: 0,
    };
    let rows = rows(&snap);
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].name, "cpal-pulseaudio-1");
}

#[test]
fn everything_but_us_needs_our_playout_and_keeps_to_its_sink() {
    let me = std::process::id();
    let on = |index, sink, pid, app: &str| Stream {
        sink,
        ..stream(index, pid, app, "")
    };
    let snap = Snapshot {
        streams: vec![
            on(1, 5, Some(me), "PipeWire ALSA [sona]"),
            on(2, 5, Some(900_001), "Firefox"),
            on(3, 5, Some(900_002), "mpv"),
            // Another sink: what the monitor of ours would not have carried either —
            // an effects host's output, re-playing everything including us.
            on(4, 6, Some(900_003), "easyeffects"),
        ],
        clients: Vec::new(),
        slots_taken: 0,
    };
    let got: Vec<u32> = everything_but_us(&snap)
        .unwrap()
        .iter()
        .map(|s| s.index)
        .collect();
    assert_eq!(got, vec![2, 3]);
    // Through cpal's PulseAudio host: found by name, the id being the server's.
    let snap = Snapshot {
        streams: vec![
            on(1, 7, Some(1), &format!("cpal-pulseaudio-{me}")),
            on(2, 7, Some(900_001), "Firefox"),
        ],
        clients: Vec::new(),
        slots_taken: 0,
    };
    assert_eq!(everything_but_us(&snap).unwrap().len(), 1);
    // Our playout not there: nothing at all, rather than everything including what
    // might be us under a name not recognised.
    let snap = Snapshot {
        streams: vec![on(2, 5, Some(900_001), "Firefox")],
        clients: Vec::new(),
        slots_taken: 0,
    };
    assert!(everything_but_us(&snap).is_err());
}

fn on(index: u32, sink: u32, pid: Option<u32>, app: &str) -> Stream {
    Stream {
        sink,
        ..stream(index, pid, app, "")
    }
}

/// What a verdict captures, by stream index; `None` for "capture nothing new".
fn captured(v: &Verdict) -> Option<Vec<u32>> {
    match v {
        Verdict::Capture(streams) => Some(streams.iter().map(|s| s.index).collect()),
        _ => None,
    }
}

/// Picking another output in the call settings drops the call's playout and reopens
/// it — here on another sink, through cpal's PulseAudio host. The gap is waited out
/// whatever its length while the call is not playing, and so is a short stretch
/// where it plays before its stream is listed; then the *new* sink is the call's.
#[test]
fn an_output_switch_is_waited_out_and_the_new_sink_followed() {
    let me = std::process::id();
    let others = || {
        vec![
            on(2, 5, Some(900_001), "Firefox"),
            on(3, 6, Some(900_002), "mpv"),
        ]
    };
    let snap = |ours: Option<Stream>| Snapshot {
        streams: ours.into_iter().chain(others()).collect(),
        clients: Vec::new(),
        slots_taken: 0,
    };
    let (before, gap, after) = (
        snap(Some(on(1, 5, Some(me), "PipeWire ALSA [sona]"))),
        snap(None),
        snap(Some(on(4, 6, Some(1), &format!("cpal-pulseaudio-{me}")))),
    );
    let t0 = Instant::now();
    let at = |ms: u64| t0 + Duration::from_millis(ms);
    let mut absent = None;
    assert_eq!(
        captured(&judge(&before, &mut absent, at(0), true)),
        Some(vec![2])
    );
    for k in 1..=40 {
        let v = judge(&gap, &mut absent, at(k * 250), false);
        assert!(matches!(v, Verdict::Hold(_)), "pass {k}: {v:?}");
    }
    for ms in [10_250, 11_000, 12_500] {
        let v = judge(&gap, &mut absent, at(ms), true);
        assert!(matches!(v, Verdict::Hold(_)), "at {ms} ms: {v:?}");
    }
    assert_eq!(
        captured(&judge(&after, &mut absent, at(12_750), true)),
        Some(vec![3]),
        "the old sink's streams are not the call's any more"
    );
    assert_eq!(absent, None);
}

/// Playing on, through something the server does not show us: set aside after the
/// grace, and not a pass before. A pause in the playing starts the count again.
#[test]
fn a_playout_that_plays_on_unseen_is_set_aside_after_the_grace() {
    let gap = Snapshot {
        streams: vec![on(2, 5, Some(900_001), "Firefox")],
        clients: Vec::new(),
        slots_taken: 0,
    };
    let t0 = Instant::now();
    let at = |ms: u64| t0 + Duration::from_millis(ms);
    let mut absent = None;
    assert!(matches!(
        judge(&gap, &mut absent, at(0), true),
        Verdict::Hold(_)
    ));
    assert!(matches!(
        judge(&gap, &mut absent, at(2_900), true),
        Verdict::Hold(_)
    ));
    assert!(matches!(
        judge(&gap, &mut absent, at(3_100), false),
        Verdict::Hold(_)
    ));
    assert!(matches!(
        judge(&gap, &mut absent, at(3_200), true),
        Verdict::Hold(_)
    ));
    assert!(matches!(
        judge(&gap, &mut absent, at(6_100), true),
        Verdict::Hold(_)
    ));
    let v = judge(&gap, &mut absent, at(6_300), true);
    assert!(matches!(v, Verdict::SetAside(_)), "{v:?}");
}

#[test]
fn a_child_of_this_process_counts_as_this_process() {
    // Our own parent is not us; we are.
    assert!(descends_from_us(std::process::id()));
    assert!(!descends_from_us(1));
    let mut child = std::process::Command::new("sleep")
        .arg("5")
        .spawn()
        .unwrap();
    assert!(descends_from_us(child.id()));
    let _ = child.kill();
    let _ = child.wait();
}

/// System audio is every other application, one by one, wherever there is a server to
/// ask — a one-way share as much as a two-way one. `SONA_SHARE_AUDIO=byapp` and
/// `exclude` both mean that here; `endpoint` is decided before this is asked.
#[test]
fn system_audio_is_every_other_application_whenever_there_is_a_server() {
    for forced in [None, Some(Forced::ByApp), Some(Forced::Exclude)] {
        assert_eq!(
            system_route(true, forced),
            Some(Everything::ByApp),
            "{forced:?}"
        );
        assert_eq!(system_route(false, forced), None, "{forced:?}");
    }
}

fn checks(t0: Instant, s: u64) -> Instant {
    t0 + Duration::from_secs(s)
}

/// A route whose captures never deliver a packet while what they capture is playing
/// is given up on the fourth second-apart check, not the third.
#[test]
fn captures_that_never_deliver_while_their_applications_play_are_given_up() {
    let (mut d, t0) = (Deafness::default(), Instant::now());
    let verdicts: Vec<bool> = (0..=DEAF_CHECKS as u64)
        .map(|s| d.deaf(false, true, checks(t0, s)))
        .collect();
    assert!(
        !verdicts[..DEAF_CHECKS as usize].contains(&true),
        "{verdicts:?}"
    );
    assert!(verdicts[DEAF_CHECKS as usize], "{verdicts:?}");
    // Asked more often than once a second, it does not count faster.
    let (mut d, t0) = (Deafness::default(), Instant::now());
    for ms in (0..3_000).step_by(100) {
        assert!(!d.deaf(false, true, t0 + Duration::from_millis(ms)));
    }
}

/// Nothing playing is not deafness, and a pause in the playing starts the count again.
#[test]
fn a_quiet_machine_never_counts_against_the_route() {
    let (mut d, t0) = (Deafness::default(), Instant::now());
    for s in 0..60 {
        assert!(!d.deaf(false, false, checks(t0, s)));
    }
    let (mut d, t0) = (Deafness::default(), Instant::now());
    let pattern = [true, true, true, false, true, true, true, false];
    for (s, running) in pattern.into_iter().enumerate() {
        assert!(!d.deaf(false, running, checks(t0, s as u64)), "check {s}");
    }
}

/// One packet proves the route: from then on silence alone never demotes it — an
/// application that plays nothing audible, or a stretch of nobody playing, is not a
/// broken capture.
#[test]
fn a_route_that_has_delivered_is_never_given_up_for_silence() {
    let (mut d, t0) = (Deafness::default(), Instant::now());
    assert!(!d.deaf(true, true, checks(t0, 0)));
    for s in 1..60 {
        assert!(!d.deaf(false, true, checks(t0, s)), "second {s}");
    }
}

/// Each capture is a connection, and both servers refuse a 65th client — anybody's. A
/// share keeps to at most MOST_TAPS of them and leaves the server room for everybody else.
#[test]
fn a_share_never_crowds_the_sound_server() {
    assert_eq!(budget(0, 11), MOST_TAPS, "a desktop's usual dozen clients");
    assert_eq!(budget(20, 31), 4, "twenty captures open: four more at most");
    assert_eq!(budget(0, 40), SERVER_ROOM - 40);
    assert_eq!(budget(0, 64), 0, "a full server: none");
    assert!(fits(MOST_TAPS, 11) && !fits(MOST_TAPS + 1, 0) && !fits(10, 40));
}

fn secs(t0: Instant, s: f64) -> Instant {
    t0 + Duration::from_secs_f64(s)
}

/// Under system audio a stream whose capture keeps failing is left out — and tried again:
/// after 10 s, then 20, 40, and every 60 s at most; said the first time only; and one
/// success forgets it all.
#[test]
fn a_stream_that_struck_out_is_tried_again_later() {
    let (mut k, t0) = (Strikes::default(), Instant::now());
    k.mode(true);
    assert_eq!(k.failed(7, t0), Failed::Counted);
    assert_eq!(k.failed(7, t0), Failed::Counted);
    assert!(
        k.may_try(7, t0) && !k.is_out(7),
        "two refusals are not three"
    );
    assert_eq!(k.failed(7, t0), Failed::StruckOut { first: true });
    assert!(k.is_out(7) && !k.may_try(7, secs(t0, 9.9)));
    let mut at = 0.0;
    for wait in [10.0, 20.0, 40.0, 60.0, 60.0] {
        assert!(!k.may_try(7, secs(t0, at + wait - 0.1)), "before {wait} s");
        assert!(k.may_try(7, secs(t0, at + wait)), "after {wait} s");
        at += wait;
        assert_eq!(
            k.failed(7, secs(t0, at)),
            Failed::StruckOut { first: false },
            "a retry that fails again is quiet"
        );
        assert!(k.is_out(7));
    }
    k.succeeded(7);
    assert!(k.may_try(7, secs(t0, at)) && !k.is_out(7));
    // Another stream was never touched by any of it.
    assert!(k.may_try(8, t0) && !k.is_out(8));
}

/// Struck out under system audio, then ticked once system audio is off: it starts afresh,
/// so it is tried, and if it fails again it is reported as failed — a greyed row with the
/// reason — rather than skipped in silence.
#[test]
fn switching_between_system_audio_and_ticked_apps_starts_every_stream_afresh() {
    let (mut k, t0) = (Strikes::default(), Instant::now());
    k.mode(true);
    for _ in 0..3 {
        k.failed(5, t0);
    }
    k.mode(true);
    assert!(k.is_out(5), "the same mode keeps what it knows");
    k.mode(false);
    assert!(k.may_try(5, t0) && !k.is_out(5), "ticked: tried afresh");
    assert_eq!(k.failed(5, t0), Failed::Counted);
    assert_eq!(k.failed(5, t0), Failed::Counted);
    assert_eq!(
        k.failed(5, t0),
        Failed::StruckOut { first: true },
        "and said, so that its row is greyed with the reason"
    );
    k.mode(true);
    assert!(!k.is_out(5), "and back again");
    // Streams that are gone are forgotten.
    k.failed(9, t0);
    k.keep(|index| index != 9);
    k.mode(true);
    for _ in 0..2 {
        k.failed(9, t0);
    }
    assert!(!k.is_out(9), "a stream that vanished starts from nothing");
}
