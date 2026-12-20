//! Both ends of a call sharing their sound at once, against a real sound server.
//!
//! Until both people could share, a machine capturing its whole output for a share was
//! only ever playing the far end's *voice*. Now it can be playing their shared audio as
//! well — music, a game, continuously — through the same output it is capturing. That
//! audio is in the canceller's reference (the reference is the whole playout mix), so it
//! is cancelled like a voice is; what this measures is how well, and what the floor
//! under the canceller (`aec::duck`: −20 dB while there is no lock and the far end is
//! audible) costs the person sharing, now that "the far end is audible" can be true for
//! as long as the other share lasts.
//!
//! One run is one scene, played for real: our playout (the far end's voice through the
//! voice ring, their shared audio through the aux ring at the listener's level, both
//! through production mixing), another application playing *my* programme into the same
//! sink, and the production share capture of the sink's monitor. Everything between the
//! two ends is production code.
//!
//! * With `SONA_AEC_BYPASS=1` the capture is recorded untouched and the canceller chain
//!   — reader, suppressor, wide scan, floor — is then run over it here, frame by frame,
//!   exactly as `system_audio_thread` runs it, so that lock and floor can be watched on
//!   every frame and a change to either compared on the very same recording.
//! * Without it, production's own output is measured, and its own `[media]` lines say
//!   what it did (`SONA_DEBUG=1`). That is the check that the replay is the real thing.
//!
//! The scenes (`SONA_TWOWAY`, comma-separated): `oneway` — they talk, I share; `twoway` —
//! they talk and share music, I share; `share` — they only share; `loud` — `twoway` with
//! their share at 100 % instead of the default 50 %; `flip` — `twoway`, but their share
//! only from 20 s to 45 s; `quiet` — they neither talk nor share, the control: whatever
//! is "back" in it is the floor of the measurement itself. My programme and their share
//! are loop-built music at −16 dBFS (theirs then played at the listener's level), their
//! voice −22 dBFS while talking: synthesised, or a real recording (`SONA_TWOWAY_VOICE`,
//! see [`super::twoway_scene::recorded_voice`]). `SONA_TWOWAY_MINE=speech` makes my
//! programme somebody talking almost without a break at the same −16 dBFS (a recording
//! in `SONA_TWOWAY_MINE_VOICE`, or synthesised), `SONA_TWOWAY_MINE=silence` an
//! application playing nothing but silence. `SONA_TWOWAY_DUMP=1` keeps the raw takes,
//! `SONA_TWOWAY_FROM=1` replays them with no sound server at all, `SONA_TWOWAY_SUBST`
//! swaps my programme out of a replayed take, `SONA_TWOWAY_TIMELINE=1` prints every
//! second.
//!
//! Which way the share's audio was taken is printed for every scene. Since the Linux
//! default became every other application one by one, measuring the output device and
//! its canceller takes `SONA_SHARE_AUDIO=endpoint` — and a replay (`SONA_AEC_BYPASS=1`)
//! means nothing without it.
//!
//! ## What it found
//!
//! PipeWire 1.0.5, release build, 75 s a scene, the real voice; replayed (base code):
//!
//! ```text
//!               locked   on the right delay   floor after 5 s   removed   their sound back, vs my programme
//!   oneway       100 %          89 %                 0            8.1 dB    −17.9 dB  (worst second −13.2)
//!   twoway       100 %          91 %                 0            6.2 dB    −14.0 dB  (worst second  −4.8)
//!   share only   100 %          45 %                 0            2.8 dB    −15.1 dB  (worst second  −7.7)
//! ```
//!
//! The floor is not what goes wrong: a lock, right or wrong, is kept, so after the first
//! second it never engages in any of them. The canceller is. The echo path is perfect —
//! one delay, gain 0.9996, nothing left over a delay-and-gain fit but −39.6 dB — and with
//! my programme taken out of the same recording the canceller removes 38.6 dB of it;
//! with white noise of the same level in its place, 19.3. Against loud *music* it removes
//! single digits, and with music on both sides and nobody talking it spends half the
//! time on a delay the echo is not at. The audit's "−30…−37 dB when locked" holds for a
//! quiet share, not for this one, and it was already true of the far end's voice in a
//! one-way share; two-way adds their music, continuously. Hence `appaudio::linux`:
//! while their share is playing here, system audio is taken from the applications one
//! by one and their sound is never in it.
//!
//! It plays through the sound server, so it is `#[ignore]`d, opt-in, and refuses to run
//! unless the server it reaches is a private silent one — the audio half of
//! `scripts/local-e2e/up.sh`: a default sink named `sona-test-sink` and no hardware:
//!
//! ```sh
//! XDG_RUNTIME_DIR=<rig>/run SONA_AUDIO_LOOPBACK=1 SONA_TWOWAY=oneway,twoway \
//!   [SONA_AEC_BYPASS=1] SONA_DEBUG=1 \
//!   cargo test --release --lib -- --ignored --nocapture twoway
//! ```

use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use client_core::call::{AudioIo, SAMPLES_PER_FRAME};
use client_core::media::{ScreenAudioSource, SCREEN_AUDIO_SAMPLES};

use super::super::appaudio::live_test::private_rig;
use super::twoway_replay::{measure_live, measure_replay};
use super::twoway_scene as scene;

pub(super) const FRAME: usize = SAMPLES_PER_FRAME;
/// Frames of the start of a share, reported apart from the rest: the canceller has not
/// locked yet in any scene, and the floor is meant to be down for it.
pub(super) const START: usize = 5 * 50;

struct Scene {
    name: &'static str,
    voice: bool,
    share: bool,
    /// The listener's level for their share, in percent (production default 50).
    gain: u32,
    /// When their share plays, in seconds from the start of the scene.
    from: f32,
    until: f32,
}

const SCENES: [Scene; 6] = [
    Scene {
        name: "oneway",
        voice: true,
        share: false,
        gain: 50,
        from: 0.0,
        until: f32::INFINITY,
    },
    Scene {
        name: "twoway",
        voice: true,
        share: true,
        gain: 50,
        from: 0.0,
        until: f32::INFINITY,
    },
    Scene {
        name: "share",
        voice: false,
        share: true,
        gain: 50,
        from: 0.0,
        until: f32::INFINITY,
    },
    Scene {
        name: "loud",
        voice: true,
        share: true,
        gain: 100,
        from: 0.0,
        until: f32::INFINITY,
    },
    // They start sharing while I am, and stop again: what the switch to taking the
    // applications one by one and back costs what I send.
    Scene {
        name: "flip",
        voice: true,
        share: true,
        gain: 50,
        from: 20.0,
        until: 45.0,
    },
    // The control: nothing of theirs is played at all, so whatever comes out as "their
    // sound back" is the measurement's own floor.
    Scene {
        name: "quiet",
        voice: false,
        share: false,
        gain: 50,
        from: 0.0,
        until: f32::INFINITY,
    },
];

/// My programme: what the other application plays, `secs` long (`SONA_TWOWAY_MINE`).
fn my_programme(secs: f32) -> Vec<[f32; 2]> {
    match std::env::var("SONA_TWOWAY_MINE").as_deref() {
        Ok("speech") => match std::env::var_os("SONA_TWOWAY_MINE_VOICE") {
            Some(path) => scene::recorded_programme(Path::new(&path), secs, 0.16)
                .expect("SONA_TWOWAY_MINE_VOICE must be a 16-bit 48 kHz WAV"),
            None => scene::speech(5, secs, 0.16)
                .into_iter()
                .map(|s| [s, s])
                .collect(),
        },
        Ok("silence") => vec![[0.0; 2]; (secs * scene::SR as f32) as usize],
        // About −16 dBFS: a mastered track at full application volume. Their share is
        // the same kind of thing at the same level, before the listener's slider.
        _ => scene::music(99, 96.0, 98.0, secs, 0.16),
    }
}

/// Another application, playing my programme. Not a child of this process.
struct Player(u32);

impl Player {
    fn start(name: &str, wav: &Path) -> Option<Player> {
        let out = Command::new("sh")
            .arg("-c")
            .arg(format!(
                "setsid paplay --latency-msec=400 --client-name={name} {} >/dev/null 2>&1 & echo $!",
                wav.display()
            ))
            .stderr(Stdio::null())
            .output()
            .ok()?;
        String::from_utf8_lossy(&out.stdout)
            .trim()
            .parse()
            .ok()
            .map(Player)
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        let _ = Command::new("kill").arg(self.0.to_string()).status();
    }
}

/// What one live run captured.
pub(super) struct Take {
    /// Interleaved stereo, as handed to the engine.
    pub(super) frames: Vec<i16>,
    /// The reference write head as each captured frame was handed over.
    pub(super) wpos_at: Vec<u64>,
    /// The published reference, from absolute index `ref_from` on.
    pub(super) refs: Vec<f32>,
    pub(super) ref_from: u64,
    /// My programme, as written to the other application's file.
    pub(super) mine: Vec<[f32; 2]>,
}

fn record(scene: &Scene, secs: f32) -> Option<Take> {
    let bypass = std::env::var_os("SONA_AEC_BYPASS").is_some();
    let dir = std::env::temp_dir().join("sona-twoway");
    std::fs::create_dir_all(&dir).ok()?;
    let total = secs + 8.0;
    let mine = my_programme(total + 4.0);
    let wav = dir.join("mine.wav");
    scene::write_wav(&wav, &mine).ok()?;
    let voice = match (scene.voice, std::env::var_os("SONA_TWOWAY_VOICE")) {
        (false, _) => Vec::new(),
        (true, Some(path)) => scene::recorded_voice(Path::new(&path), 3, total, 0.08)
            .expect("SONA_TWOWAY_VOICE must be a 16-bit 48 kHz WAV"),
        (true, None) => scene::speech(3, total, 0.08),
    };
    let share = if scene.share {
        scene::music(7, 124.0, 110.0, total, 0.16)
    } else {
        Vec::new()
    };
    // Kept beside the recording, to be listened to or analysed.
    if scene.voice {
        let stereo: Vec<[f32; 2]> = voice.iter().map(|s| [*s, *s]).collect();
        scene::write_wav(&dir.join("voice.wav"), &stereo).ok()?;
    }
    if scene.share {
        scene::write_wav(&dir.join("share.wav"), &share).ok()?;
    }
    crate::audio::SHARE_AUDIO_GAIN.store(scene.gain, Ordering::Relaxed);
    let _player = Player::start("SonaTwoWayMine", &wav)?;
    let (mut audio, aux) = match crate::audio::start() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("no audio ({e})");
            return None;
        }
    };
    // A call starts here, as far as the share's routing knows: what an earlier scene's
    // share left behind is not this one's.
    super::super::appaudio::bind(std::sync::Arc::new(std::sync::atomic::AtomicBool::new(
        false,
    )));
    super::super::appaudio::set_system(true);
    let reference = crate::aec::reference();
    let ref_from = reference.wpos();
    let mut cursor = ref_from;
    let mut take = Take {
        frames: Vec::new(),
        wpos_at: Vec::new(),
        refs: Vec::new(),
        ref_from,
        mine,
    };
    let mut capture: Option<super::SystemAudioSource> = None;
    let mut base = None;
    // Which way the share's audio was taken, frame by frame, as the call settings say it.
    let mut routes: Vec<(&'static str, usize)> = Vec::new();
    let mut sink = [0i16; SCREEN_AUDIO_SAMPLES];
    let lead = Duration::from_secs(2);
    let start = Instant::now();
    let mut next = start;
    let mut k = 0usize;
    while start.elapsed() < lead + Duration::from_secs_f32(secs) {
        // The engine's cadence: a voice frame and a frame of their share every 20 ms.
        let mut ticks = 0;
        while Instant::now() >= next {
            next += Duration::from_millis(20);
            ticks += 1;
            let mut v = [0i16; FRAME];
            if let Some(src) = voice.get(k * FRAME..(k + 1) * FRAME) {
                for (o, s) in v.iter_mut().zip(src) {
                    *o = (s * 32767.0) as i16;
                }
            }
            audio.write_frame(&v);
            let playing = (scene.from..scene.until).contains(&(k as f32 / 50.0));
            if let Some(src) = share.get(k * FRAME..(k + 1) * FRAME).filter(|_| playing) {
                let mut a = [0i16; SCREEN_AUDIO_SAMPLES];
                for (i, s) in src.iter().enumerate() {
                    a[2 * i] = (s[0] * 32767.0) as i16;
                    a[2 * i + 1] = (s[1] * 32767.0) as i16;
                }
                aux.push(a);
            }
            k += 1;
        }
        // The share starts with the far end already audible, as it does in a call; that
        // first stretch is part of what is measured.
        if capture.is_none() && start.elapsed() >= lead {
            capture = Some(super::SystemAudioSource::new());
            base = Some(crate::audio::probe::snapshot());
        }
        let head = reference.wpos();
        if head > cursor {
            let mut buf = vec![0.0f32; (head - cursor) as usize];
            reference.read(cursor, &mut buf);
            take.refs.extend_from_slice(&buf);
            cursor = head;
        }
        // Read the way the engine reads, a frame a tick, and when there is none it sends
        // silence: that is what the far end gets, gaps and all. (Drained faster, the
        // per-application mix runs dry and re-primes, which would be this harness's
        // doing.) A recording for the replay is the exception: it needs every frame the
        // output device's capture produced, so that one is drained as it comes.
        if let Some(c) = capture.as_mut() {
            let (word, _) = super::super::appaudio::status();
            match routes.iter_mut().find(|(w, _)| *w == word) {
                Some((_, n)) => *n += ticks,
                None => routes.push((word, ticks)),
            }
            if bypass {
                while c.read_frame(&mut sink) {
                    take.frames.extend_from_slice(&sink);
                    take.wpos_at.push(reference.wpos());
                }
            } else {
                for _ in 0..ticks {
                    if !c.read_frame(&mut sink) {
                        sink = [0; SCREEN_AUDIO_SAMPLES];
                    }
                    take.frames.extend_from_slice(&sink);
                    take.wpos_at.push(reference.wpos());
                }
            }
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    if let Some(base) = base {
        eprintln!(
            "frame paths while it ran:\n{}",
            crate::audio::probe::report_since(&base)
        );
    }
    let ticks: usize = routes.iter().map(|(_, n)| n).sum();
    eprintln!(
        "share audio taken as: {}",
        routes
            .iter()
            .map(|(w, n)| format!("{w} {:.1} %", 100.0 * *n as f64 / ticks.max(1) as f64))
            .collect::<Vec<_>>()
            .join(", ")
    );
    if bypass && routes.iter().any(|(w, _)| *w != "endpoint") {
        eprintln!(
            "NOTE: a replay measures the output device and its canceller; this take was not (all) taken that way — run it with SONA_SHARE_AUDIO=endpoint"
        );
    }
    // The call and the share end together, the playout first — hanging up while
    // sharing. Nothing may still be capturing a few seconds later.
    drop(audio);
    drop(capture);
    super::super::appaudio::set_system(false);
    std::thread::sleep(Duration::from_secs(3));
    let before = crate::audio::probe::SYS_CAPTURED.get();
    std::thread::sleep(Duration::from_secs(1));
    let still = crate::audio::probe::SYS_CAPTURED.get() - before;
    assert_eq!(
        still, 0,
        "the share's capture of the output device was still running ({still} frames a second) three seconds after the call and the share had both ended"
    );
    Some(take)
}

/// The raw material, for looking at with other tools: the capture as 16-bit stereo, the
/// reference as 32-bit float, and where the reference stood as each frame arrived.
fn dump(take: &Take, name: &str) {
    let dir = std::env::temp_dir().join("sona-twoway");
    let bytes = |v: &[u8], f: &str| std::fs::write(dir.join(format!("{name}.{f}")), v);
    let cap: Vec<u8> = take.frames.iter().flat_map(|s| s.to_le_bytes()).collect();
    let refs: Vec<u8> = take.refs.iter().flat_map(|s| s.to_le_bytes()).collect();
    let at: String = take
        .wpos_at
        .iter()
        .map(|w| format!("{}\n", w - take.ref_from))
        .collect();
    let ok = bytes(&cap, "cap.s16")
        .and(bytes(&refs, "ref.f32"))
        .and(bytes(at.as_bytes(), "at.txt"))
        .and(scene::write_wav(
            &dir.join(format!("{name}.mine.wav")),
            &take.mine,
        ));
    eprintln!("dumped to {} ({ok:?})", dir.display());
}

/// A dumped take, back again: replaying needs no sound server.
fn load(name: &str) -> Option<Take> {
    let dir = std::env::temp_dir().join("sona-twoway");
    let read = |f: &str| std::fs::read(dir.join(format!("{name}.{f}"))).ok();
    let frames = read("cap.s16")?
        .chunks_exact(2)
        .map(|b| i16::from_le_bytes([b[0], b[1]]))
        .collect();
    let refs = read("ref.f32")?
        .chunks_exact(4)
        .map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
        .collect();
    let wpos_at = String::from_utf8(read("at.txt")?)
        .ok()?
        .lines()
        .filter_map(|l| l.parse().ok())
        .collect();
    let wav = read("mine.wav")?;
    let data = wav.windows(4).position(|w| w == b"data")? + 8;
    let mine = wav[data..]
        .chunks_exact(4)
        .map(|b| {
            [
                i16::from_le_bytes([b[0], b[1]]) as f32 / 32767.0,
                i16::from_le_bytes([b[2], b[3]]) as f32 / 32767.0,
            ]
        })
        .collect();
    Some(Take {
        frames,
        wpos_at,
        refs,
        ref_from: 0,
        mine,
    })
}

#[test]
#[ignore = "plays music into the sound server; needs SONA_AUDIO_LOOPBACK=1 and a private rig"]
fn twoway_share_audio_on_a_private_sound_server() {
    if std::env::var("SONA_AUDIO_LOOPBACK").is_err() {
        eprintln!("skipped: set SONA_AUDIO_LOOPBACK=1 and point XDG_RUNTIME_DIR at a private rig");
        return;
    }
    // Replaying earlier dumps (`SONA_TWOWAY_DUMP`) plays nothing.
    let from_dump = std::env::var_os("SONA_TWOWAY_FROM").is_some();
    if !from_dump {
        match private_rig() {
            Ok(server) => eprintln!("private sound server: {server}"),
            Err(why) => panic!("refusing to play anything: {why}"),
        }
    }
    let secs: f32 = std::env::var("SONA_TWOWAY_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(75.0);
    let bypass = std::env::var("SONA_AEC_BYPASS").is_ok();
    let wanted = std::env::var("SONA_TWOWAY").unwrap_or_else(|_| "oneway,twoway".into());
    let mut rows = Vec::new();
    for name in wanted.split(',') {
        let Some(scene) = SCENES.iter().find(|s| s.name == name.trim()) else {
            panic!("no scene {name:?}");
        };
        let replayed = bypass || from_dump;
        eprintln!(
            "\n=== {} ({} s, {}) ===",
            scene.name,
            secs,
            if replayed { "replayed" } else { "live" }
        );
        let take = if from_dump {
            load(scene.name).expect("no dump of this scene")
        } else {
            record(scene, secs).expect("the scene did not run")
        };
        if !from_dump && std::env::var_os("SONA_TWOWAY_DUMP").is_some() {
            dump(&take, scene.name);
        }
        let row = if replayed {
            measure_replay(&take)
        } else {
            measure_live(&take)
        };
        rows.push((
            scene.name,
            row.expect("my programme could not be found in the capture"),
        ));
    }
    eprintln!(
        "\n{:<7} {:>6} {:>6} {:>6} {:>4} {:>4} | {:>6} {:>6} {:>4} {:>6} {:>6} | {:>6} {:>6} {:>6} {:>6} {:>6}",
        "scene", "lock%", "right%", "1st s", "lost", "jump", "duck0%", "duck%", "eps", "max ms", "lvl dB",
        "in/me", "ERLEc", "ERLEs", "back", "worst"
    );
    for (name, r) in rows {
        eprintln!(
            "{:<7} {:>6.1} {:>6.1} {:>6.2} {:>4} {:>4} | {:>6.1} {:>6.1} {:>4} {:>6.0} {:>6.2} | {:>6.1} {:>6.1} {:>6.1} {:>6.1} {:>6.1}",
            name, r.locked, r.aligned, r.first_lock, r.losses, r.jumps, r.ducked_start, r.ducked, r.episodes,
            r.longest, r.level, r.echo_vs_mine, r.erle_canceller, r.erle_sent, r.back_vs_mine,
            r.back_worst
        );
    }
}
