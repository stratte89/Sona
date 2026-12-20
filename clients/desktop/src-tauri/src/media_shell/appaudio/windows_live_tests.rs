//! Live: real tones through a real output device, and what the capture code makes of
//! them.
//!
//! Every test plays tones of its own and measures, in what was actually *captured*, how
//! much of each is there:
//!
//! | tone | played by |
//! |---|---|
//! | 440 Hz | an application being shared |
//! | 700 Hz | another application — or, where a test says so, a child of this process |
//! | 900 Hz | a grandchild of this process, as the webview's audio process is |
//! | 1100 Hz | this process: what the call's own playout is to a share |
//!
//! The players are this test binary started again with an environment variable that
//! makes it a player ([`tone_player`]), so nothing needs building beyond the tests. A
//! player that must not count as ours is started as this process's *sibling* — its
//! parent set to this process's own parent — which is how an application the user
//! started looks: nothing leads from it back to this process. (Starting it through a
//! launcher that exits is not enough: the launcher's process id is free again at once,
//! and the next child of this process may be given it.)
//!
//! They need an output device. Without one they print `NOT RUN` and pass — unless
//! `SONA_REQUIRE_AUDIO=1`, which the Windows workflow sets, makes that a failure: a
//! device install that silently broke must not read as green.
//!
//! Levels are judged with a Hann-windowed Goertzel over a second or more, with two
//! margins:
//!
//! * **present**: at least a tenth (−20 dB) of the amplitude the tone was played at.
//!   Nothing on the way should lower it at all; a tenth leaves room for a device volume
//!   that is not at full.
//! * **absent**: under a hundredth (−40 dB) of a tone that is present. Over a window
//!   this long, tones 260 Hz or more apart leak into each other's bins by far less than
//!   that (a Hann window's sidelobes are down well over 100 dB there; it is a bare 20 ms
//!   rectangular window that leaks ~3 % at 2f), so anything above it is that tone,
//!   captured. A leak of our own playout reads near 0 dB; even one the engine had turned
//!   down by 20 dB would fail.

use std::os::windows::ffi::OsStrExt;
use std::process::{Command, Stdio};

use client_core::media::SCREEN_AUDIO_SAMPLES;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Thread32First, Thread32Next, TH32CS_SNAPTHREAD, THREADENTRY32,
};
use windows::Win32::System::Threading::{
    CreateProcessW, DeleteProcThreadAttributeList, GetCurrentProcess, GetExitCodeProcess,
    GetProcessHandleCount, InitializeProcThreadAttributeList, OpenProcess, TerminateProcess,
    UpdateProcThreadAttribute, WaitForSingleObject, CREATE_NEW_PROCESS_GROUP,
    CREATE_UNICODE_ENVIRONMENT, DETACHED_PROCESS, EXTENDED_STARTUPINFO_PRESENT,
    LPPROC_THREAD_ATTRIBUTE_LIST, PROCESS_CREATE_PROCESS, PROCESS_INFORMATION,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
    PROC_THREAD_ATTRIBUTE_PARENT_PROCESS, STARTUPINFOEXW,
};

use super::*;

const SHARED_HZ: f64 = 440.0;
const OTHER_HZ: f64 = 700.0;
const OURS_HZ: f64 = 1100.0;
const GRANDCHILD_HZ: f64 = 900.0;
/// Every tone, on every channel: −12 dBFS.
const AMPLITUDE: f64 = 0.25;
/// See the module's comment for both margins.
const PRESENT: f64 = 0.1;
const ABSENT: f64 = 0.01;
/// How long a player plays before it stops on its own: longer than any test here, short
/// enough that one orphaned by a crashed test does not outlive the job by much.
const PLAYER_SECS: u64 = 60;
const RATE: f64 = client_core::call::SAMPLE_RATE as f64;

// ── Players ─────────────────────────────────────────────────────────────────────────

/// Makes this test binary a player: `<hz>:<seconds>`. 0 Hz plays digital silence — a
/// stream, and so an audio session, with nothing in it; a negative frequency opens no
/// stream at all: a process with no audio that simply runs.
const PLAY: &str = "SONA_TEST_PLAY";
/// Makes it a parent instead: start a player as above as its own child, say the player's
/// process id, and stay alive — the player is then this process's grandchild, as the
/// webview's audio process is.
const SPAWN: &str = "SONA_TEST_SPAWN";
/// Makes it the head of a family: `<hz>,<hz>,...:<seconds>` plays the first frequency and
/// starts a child given the rest, which does the same — a process, its child, its
/// grandchild, each with a tone of its own.
const CHAIN: &str = "SONA_TEST_CHAIN";
const PID_IS: &str = "player pid: ";

/// What this binary is told to run when it is started as a player.
fn helper_args() -> Vec<String> {
    let here = module_path!().split_once("::").map_or("", |(_, rest)| rest);
    vec![
        format!("{here}::tone_player"),
        "--exact".into(),
        "--nocapture".into(),
        "--test-threads=1".into(),
    ]
}

/// Not a test: what this binary does when started as a player. Run as part of the suite
/// it returns at once.
#[test]
fn tone_player() {
    if let Ok(spec) = std::env::var(comm::COMM) {
        let (hz, secs) = spec.split_once(':').expect("<hz>:<seconds>");
        if let Err(e) = comm::play(hz.parse().expect("hz"), secs.parse().expect("seconds")) {
            eprintln!("player: {e}");
            std::process::exit(2);
        }
        std::process::exit(0);
    }
    if let Ok(spec) = std::env::var(CHAIN) {
        let (list, secs) = spec.split_once(':').expect("<hz>,...:<seconds>");
        let (first, rest) = list.split_once(',').unwrap_or((list, ""));
        let _next = (!rest.is_empty()).then(|| {
            use std::os::windows::process::CommandExt;
            // No console of its own: a console host would be one more child, and the
            // tests look for the player by its parent.
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            Command::new(std::env::current_exe().expect("own path"))
                .creation_flags(CREATE_NO_WINDOW)
                .args(helper_args())
                .env(CHAIN, format!("{rest}:{secs}"))
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("the next player did not start")
        });
        let _stream = tone(first.parse().expect("hz")).expect("player could not play");
        std::thread::sleep(Duration::from_secs(secs.parse().expect("seconds")));
        std::process::exit(0);
    }
    if let Ok(spec) = std::env::var(SPAWN) {
        let player = Command::new(std::env::current_exe().expect("own path"))
            .args(helper_args())
            .env_remove(SPAWN)
            .env(PLAY, spec)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("the player did not start");
        println!("{PID_IS}{}", player.id());
        let _ = std::io::Write::flush(&mut std::io::stdout());
        std::thread::sleep(Duration::from_secs(PLAYER_SECS));
        std::process::exit(0);
    }
    let Ok(spec) = std::env::var(PLAY) else {
        return;
    };
    let (hz, secs) = spec
        .split_once(':')
        .and_then(|(h, s)| Some((h.parse::<f64>().ok()?, s.parse::<u64>().ok()?)))
        .expect("<hz>:<seconds>");
    let _stream = if hz >= 0.0 {
        match tone(hz) {
            Ok((stream, _)) => Some(stream),
            Err(e) => {
                eprintln!("player: {e}");
                std::process::exit(2);
            }
        }
    } else {
        None
    };
    std::thread::sleep(Duration::from_secs(secs));
    std::process::exit(0);
}

/// `hz` on the default output device until dropped, at [`AMPLITUDE`] on every channel,
/// and a description of the stream it opened.
fn tone(hz: f64) -> Result<(cpal::Stream, String), String> {
    let device = cpal::default_host()
        .default_output_device()
        .ok_or("no output device")?;
    let supported = device
        .default_output_config()
        .map_err(|e| format!("output config: {e}"))?;
    let format = supported.sample_format();
    let cfg = supported.config();
    let (ch, rate) = (cfg.channels as usize, cfg.sample_rate as f64);
    let about = format!(
        "{:?}: {} Hz, {} ch, {format:?}",
        device.description().map(|d| d.name().to_string()),
        cfg.sample_rate,
        cfg.channels
    );
    let mut n = 0u64;
    let mut next = move || {
        let v = AMPLITUDE * (std::f64::consts::TAU * hz * n as f64 / rate).sin();
        n += 1;
        v
    };
    let fail = move |e: cpal::Error| eprintln!("tone {hz} Hz: {e}");
    let stream = match format {
        cpal::SampleFormat::F32 => device.build_output_stream(
            cfg,
            move |data: &mut [f32], _| {
                for frame in data.chunks_mut(ch) {
                    frame.fill(next() as f32);
                }
            },
            fail,
            None,
        ),
        cpal::SampleFormat::I16 => device.build_output_stream(
            cfg,
            move |data: &mut [i16], _| {
                for frame in data.chunks_mut(ch) {
                    frame.fill((next() * 32767.0) as i16);
                }
            },
            fail,
            None,
        ),
        cpal::SampleFormat::I32 => device.build_output_stream(
            cfg,
            move |data: &mut [i32], _| {
                for frame in data.chunks_mut(ch) {
                    frame.fill((next() * 2_147_483_647.0) as i32);
                }
            },
            fail,
            None,
        ),
        other => return Err(format!("the output device wants {other:?}")),
    }
    .map_err(|e| format!("output stream: {e}"))?;
    stream.play().map_err(|e| format!("play: {e}"))?;
    Ok((stream, about))
}

/// A process playing a tone. Ended when dropped.
struct Player {
    pid: u32,
    /// Held from the moment the id is known, so the id cannot pass to another process
    /// while this lives.
    handle: HANDLE,
    /// The process that started it, where that is one of ours kept alive on purpose.
    parent: Option<std::process::Child>,
}

impl Player {
    /// A player descended from nothing here: this process's sibling, started with this
    /// process's parent as its own.
    fn elsewhere(hz: f64) -> Player {
        Player::sibling(PLAY, &format!("{hz}:{PLAYER_SECS}"))
    }

    /// The head of a family of players (see [`CHAIN`]), itself this process's sibling.
    fn family(tones: &[f64]) -> Player {
        let list: Vec<String> = tones.iter().map(|t| t.to_string()).collect();
        Player::sibling(CHAIN, &format!("{}:{PLAYER_SECS}", list.join(",")))
    }

    /// This binary started with `var=value`, as this process's sibling.
    fn sibling(var: &str, value: &str) -> Player {
        let procs = processes();
        let parent = procs
            .get(&std::process::id())
            .map(|p| p.parent)
            .expect("this process has no parent to share");
        let exe = std::env::current_exe().expect("own path");
        let mut line: Vec<u16> = format!("\"{}\" {}", exe.display(), helper_args().join(" "))
            .encode_utf16()
            .chain([0])
            .collect();
        // This process's environment, sorted as CreateProcess asks, with the player's
        // orders added.
        let mut vars: Vec<(std::ffi::OsString, std::ffi::OsString)> = std::env::vars_os()
            .filter(|(k, _)| k != var)
            .chain([(var.into(), value.into())])
            .collect();
        vars.sort_by_key(|(k, _)| k.to_string_lossy().to_uppercase());
        let mut env: Vec<u16> = Vec::new();
        for (k, v) in &vars {
            env.extend(k.encode_wide());
            env.push(b'=' as u16);
            env.extend(v.encode_wide());
            env.push(0);
        }
        env.push(0);
        // SAFETY: the attribute list lives in `list_buf`, sized as Windows asked, and is
        // deleted before it goes; the parent handle outlives `CreateProcessW`; every
        // buffer handed over is NUL-terminated and alive for the call.
        let (pid, handle) = unsafe {
            let parent = OpenProcess(PROCESS_CREATE_PROCESS, false, parent)
                .unwrap_or_else(|e| panic!("cannot start a process under {parent}: {e}"));
            let mut size = 0usize;
            let _ = InitializeProcThreadAttributeList(None, 1, None, &mut size);
            let mut list_buf = vec![0u8; size];
            let list = LPPROC_THREAD_ATTRIBUTE_LIST(list_buf.as_mut_ptr().cast());
            InitializeProcThreadAttributeList(Some(list), 1, None, &mut size)
                .expect("attribute list");
            UpdateProcThreadAttribute(
                list,
                0,
                PROC_THREAD_ATTRIBUTE_PARENT_PROCESS as usize,
                Some((&parent as *const HANDLE).cast()),
                std::mem::size_of::<HANDLE>(),
                None,
                None,
            )
            .expect("parent attribute");
            let mut startup = STARTUPINFOEXW::default();
            startup.StartupInfo.cb = std::mem::size_of::<STARTUPINFOEXW>() as u32;
            startup.lpAttributeList = list;
            let mut info = PROCESS_INFORMATION::default();
            let started = CreateProcessW(
                None,
                Some(windows::core::PWSTR(line.as_mut_ptr())),
                None,
                None,
                false,
                EXTENDED_STARTUPINFO_PRESENT
                    | CREATE_UNICODE_ENVIRONMENT
                    | DETACHED_PROCESS
                    | CREATE_NEW_PROCESS_GROUP,
                Some(env.as_ptr().cast()),
                None,
                &startup.StartupInfo,
                &mut info,
            );
            DeleteProcThreadAttributeList(list);
            let _ = CloseHandle(parent);
            started.expect("the player did not start");
            let _ = CloseHandle(info.hThread);
            (info.dwProcessId, info.hProcess)
        };
        Player {
            pid,
            handle,
            parent: None,
        }
    }

    /// A child of this process. As far as the list of applications is concerned, its
    /// audio is ours — as the webview's helper processes are.
    fn child(hz: f64) -> Player {
        let child = Command::new(std::env::current_exe().expect("own path"))
            .args(helper_args())
            .env(PLAY, format!("{hz}:{PLAYER_SECS}"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("the player did not start");
        Player::adopt(child.id())
    }

    /// A grandchild of this process, its parent kept alive: where WebView2's audio is
    /// played from (app → msedgewebview2 → its audio utility process).
    fn grandchild(hz: f64) -> Player {
        use std::io::BufRead;
        let mut parent = Command::new(std::env::current_exe().expect("own path"))
            .args(helper_args())
            .env(SPAWN, format!("{hz}:{PLAYER_SECS}"))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("the player's parent did not start");
        let out = std::io::BufReader::new(parent.stdout.take().expect("piped"));
        // libtest prints the test's name before its output, on the same line.
        let pid = out
            .lines()
            .map_while(Result::ok)
            .find_map(|l| l.split(PID_IS).nth(1)?.trim().parse().ok())
            .expect("the player's parent never said who it started");
        let mut player = Player::adopt(pid);
        player.parent = Some(parent);
        player
    }

    fn adopt(pid: u32) -> Player {
        let access = PROCESS_TERMINATE | PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION;
        // SAFETY: a handle request; the handle is closed in `Drop`.
        let handle = unsafe { OpenProcess(access, false, pid) }
            .unwrap_or_else(|e| panic!("player {pid} is already gone: {e}"));
        Player {
            pid,
            handle,
            parent: None,
        }
    }

    /// Its exit code, if it has exited.
    fn exited(&self) -> Option<u32> {
        // SAFETY: `handle` is open for as long as `self` is.
        unsafe {
            if WaitForSingleObject(self.handle, 0) != WAIT_OBJECT_0 {
                return None;
            }
            let mut code = 0u32;
            let _ = GetExitCodeProcess(self.handle, &mut code);
            Some(code)
        }
    }

    fn kill(&mut self) {
        // SAFETY: as above.
        unsafe {
            let _ = TerminateProcess(self.handle, 1);
            WaitForSingleObject(self.handle, 2000);
        }
        if let Some(mut parent) = self.parent.take() {
            let _ = parent.kill();
            let _ = parent.wait();
        }
    }

    /// Wait until it owns an audio session, as the list of applications sees them, and
    /// then a little longer so that what is measured is a stream under way.
    fn wait_until_playing(&self) {
        wait_for_session(self.pid, || self.exited());
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        self.kill();
        // SAFETY: opened in `adopt`, closed once.
        unsafe {
            let _ = CloseHandle(self.handle);
        }
    }
}

fn wait_for_session(pid: u32, exited: impl Fn() -> Option<u32>) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if sessions().unwrap_or_default().iter().any(|s| s.pid == pid) {
            break;
        }
        if let Some(code) = exited() {
            panic!("process {pid} exited (code {code}) before it played anything");
        }
        assert!(
            Instant::now() < deadline,
            "process {pid} never opened an audio session"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    std::thread::sleep(Duration::from_millis(300));
}

// ── Listening ───────────────────────────────────────────────────────────────────────

/// Is there an output device to play into? Without one, the test is `NOT RUN` — or a
/// failure, under `SONA_REQUIRE_AUDIO=1`.
fn have_output(test: &str) -> bool {
    let device = cpal::default_host().default_output_device();
    let required = std::env::var("SONA_REQUIRE_AUDIO").is_ok_and(|v| v == "1");
    match device {
        Some(d) => {
            eprintln!(
                "{test}: output device {:?}",
                d.description().map(|d| d.name().to_string())
            );
            true
        }
        None if required => {
            panic!("{test}: there is no output device, and SONA_REQUIRE_AUDIO=1 says there must be")
        }
        None => {
            eprintln!("{test}: NOT RUN — no output device on this machine");
            false
        }
    }
}

/// Run `want` through the real capture side for `span`, as the engine does: `reconcile`
/// every 250 ms, the mix read every 20 ms. Returns what was mixed (frames the mix had
/// nothing for are left out), how many reads there were, and whatever `reconcile`
/// reported along the way.
fn listen(
    captures: &mut Captures,
    mixer: &Mixer,
    want: &Want,
    span: Duration,
) -> (Vec<i16>, usize, Vec<String>) {
    let (mut pcm, mut reads, mut notes) = (Vec::new(), 0, Vec::new());
    let started = Instant::now();
    let mut next_look = started;
    while started.elapsed() < span {
        if Instant::now() >= next_look {
            let out = captures.reconcile(want);
            if !out.gone.is_empty()
                || !out.failed.is_empty()
                || out.everything_else_failed.is_some()
                || out.everything_else_unavailable.is_some()
            {
                notes.push(format!("{out:?}"));
            }
            next_look += Duration::from_millis(250);
        }
        let mut frame = [0i16; SCREEN_AUDIO_SAMPLES];
        if mixer.mix(&mut frame) {
            pcm.extend_from_slice(&frame);
        }
        reads += 1;
        let due = started + Duration::from_millis(20) * reads as u32;
        std::thread::sleep(due.saturating_duration_since(Instant::now()));
    }
    (pcm, reads, notes)
}

/// The mix alone, read at the engine's cadence.
fn read_mix(mixer: &Mixer, span: Duration) -> Vec<i16> {
    let (mut pcm, mut reads) = (Vec::new(), 0u32);
    let started = Instant::now();
    while started.elapsed() < span {
        let mut frame = [0i16; SCREEN_AUDIO_SAMPLES];
        if mixer.mix(&mut frame) {
            pcm.extend_from_slice(&frame);
        }
        reads += 1;
        let due = started + Duration::from_millis(20) * reads;
        std::thread::sleep(due.saturating_duration_since(Instant::now()));
    }
    pcm
}

/// Amplitude of `freq` in `samples` (full scale 1.0): a Hann-windowed Goertzel.
fn level(samples: &[f64], rate: f64, freq: f64) -> f64 {
    let n = samples.len();
    if n == 0 {
        return 0.0;
    }
    let (mut re, mut im, mut gain) = (0.0, 0.0, 0.0);
    for (i, v) in samples.iter().enumerate() {
        let w = 0.5 - 0.5 * (std::f64::consts::TAU * i as f64 / n as f64).cos();
        let a = std::f64::consts::TAU * freq * i as f64 / rate;
        re += w * v * a.cos();
        im += w * v * a.sin();
        gain += w;
    }
    2.0 * (re * re + im * im).sqrt() / gain
}

/// One channel of the mix's interleaved stereo, full scale 1.0, without its first half
/// second — the cushion filling and the fade-in are not what is being measured.
fn channel(pcm: &[i16], ch: usize) -> Vec<f64> {
    pcm.chunks_exact(2)
        .skip(RATE as usize / 2)
        .map(|p| p[ch] as f64 / 32768.0)
        .collect()
}

fn db(x: f64) -> f64 {
    20.0 * x.max(1e-9).log10()
}

// ── What is shared ──────────────────────────────────────────────────────────────────

/// A ticked application, through `reconcile` and the mix exactly as a share takes it:
/// it is there, at the level it plays at, on both channels — and another application
/// and this process are not.
#[test]
fn a_ticked_application_is_shared_and_nothing_else_is() {
    let _engine = engine();
    // Multithreaded, as the capture side's own thread is; cpal, asked first, would make
    // this thread single-threaded.
    let _com = Com::enter();
    if !have_output("include") {
        return;
    }
    let shared = Player::elsewhere(SHARED_HZ);
    let other = Player::elsewhere(OTHER_HZ);
    let (_ours, about) = tone(OURS_HZ).expect("this process cannot play");
    eprintln!("include: this process plays into {about}");
    shared.wait_until_playing();
    other.wait_until_playing();

    let mixer = Arc::new(Mixer::default());
    let mut captures = Captures::new(mixer.clone());
    let want = Want {
        everything_else: false,
        by_app: false,
        apps: vec![id_of(shared.pid)],
    };
    let (pcm, reads, notes) = listen(&mut captures, &mixer, &want, Duration::from_secs(3));
    drop(captures);
    let (left, right) = (channel(&pcm, 0), channel(&pcm, 1));
    let [s, o, u] = [SHARED_HZ, OTHER_HZ, OURS_HZ].map(|f| level(&left, RATE, f));
    let s_right = level(&right, RATE, SHARED_HZ);
    eprintln!(
        "include: {} of {reads} reads had audio; shared {:.1} dBFS (right {:.1}), other app {:.1}, this process {:.1}",
        pcm.len() / SCREEN_AUDIO_SAMPLES,
        db(s),
        db(s_right),
        db(o),
        db(u)
    );
    assert!(notes.is_empty(), "reconcile reported: {notes:?}");
    assert!(
        left.len() as f64 >= RATE,
        "under a second of audio came out of three"
    );
    assert!(
        s >= PRESENT * AMPLITUDE && s_right >= PRESENT * AMPLITUDE,
        "the shared application is barely there: {:.1} / {:.1} dBFS",
        db(s),
        db(s_right)
    );
    assert!(
        o < ABSENT * s,
        "an application that was not ticked is in the share: {:.1} dB under the shared one",
        db(o / s)
    );
    assert!(
        u < ABSENT * s,
        "this process is in a share of another application: {:.1} dB under it",
        db(u / s)
    );
}

/// "Everything except this app": another application is in it; this process is not, and
/// nor is a child of it. This is the far end not hearing themselves: the call's playout
/// is rendered by this process.
///
/// A *grandchild* is measured and printed, not asserted: Windows leaves it in (−12 dBFS,
/// the level it plays at, on builds 20348 and 26100 alike) — "process tree" means the
/// process and its children. WebView2 renders the page's audio from a grandchild
/// (app → msedgewebview2 → its audio process), so on this path the app's own web audio
/// is shared; the call is not, being rendered here.
///
/// And the control: the same process loopback, *including* this process, does hear this
/// process — so a leak would have shown above.
#[test]
fn everything_but_this_process_leaves_this_process_and_its_descendants_out() {
    let _engine = engine();
    // Multithreaded, as the capture side's own thread is; cpal, asked first, would make
    // this thread single-threaded.
    let _com = Com::enter();
    if !have_output("exclude") {
        return;
    }
    let other = Player::elsewhere(SHARED_HZ);
    let child = Player::child(OTHER_HZ);
    let grandchild = Player::grandchild(GRANDCHILD_HZ);
    let (_ours, _) = tone(OURS_HZ).expect("this process cannot play");
    other.wait_until_playing();
    child.wait_until_playing();
    grandchild.wait_until_playing();
    wait_for_session(std::process::id(), || None);

    let mixer = Arc::new(Mixer::default());
    let mut captures = Captures::new(mixer.clone());
    let want = Want {
        everything_else: true,
        by_app: false,
        apps: Vec::new(),
    };
    // Longer than the self-check needs to call a capture deaf (`DEAF_CHECKS` seconds),
    // so a capture that would be abandoned in a real share is abandoned here too.
    let (pcm, reads, notes) = listen(&mut captures, &mixer, &want, Duration::from_secs(6));
    drop(captures);
    let left = channel(&pcm, 0);
    let [s, c, g, u] = [SHARED_HZ, OTHER_HZ, GRANDCHILD_HZ, OURS_HZ].map(|f| level(&left, RATE, f));
    eprintln!(
        "exclude on build {} (a share would {}use this path here): {} of {reads} reads had audio; other app {:.1} dBFS, child of this process {:.1}, grandchild {:.1}, this process {:.1}",
        os_build(),
        if exclude_self() { "" } else { "not " },
        pcm.len() / SCREEN_AUDIO_SAMPLES,
        db(s),
        db(c),
        db(g),
        db(u)
    );
    assert!(notes.is_empty(), "reconcile reported: {notes:?}");
    assert!(
        s >= PRESENT * AMPLITUDE,
        "another application is barely there: {:.1} dBFS",
        db(s)
    );
    assert!(
        u < ABSENT * s,
        "this process's own playout is in \"everything except this app\": {:.1} dB under the other application",
        db(u / s)
    );
    assert!(
        c < ABSENT * s,
        "a child of this process is in \"everything except this app\": {:.1} dB under the other application",
        db(c / s)
    );
    if g >= ABSENT * s {
        eprintln!(
            "exclude: a grandchild of this process IS in \"everything except this app\" ({:.1} dB under the other application)",
            db(g / s)
        );
    }

    let mixer = Arc::new(Mixer::default());
    let us = ProcTap::open(std::process::id(), Mode::Include, &mixer)
        .expect("capture of this process did not open");
    let pcm = read_mix(&mixer, Duration::from_secs(2));
    drop(us);
    let left = channel(&pcm, 0);
    let [u, s] = [OURS_HZ, SHARED_HZ].map(|f| level(&left, RATE, f));
    eprintln!(
        "exclude control: this process alone: this process {:.1} dBFS, other app {:.1}",
        db(u),
        db(s)
    );
    assert!(
        u >= PRESENT * AMPLITUDE && s < ABSENT * u,
        "a capture of this process alone does not hear this process ({:.1} dBFS), or hears another ({:.1}): the measurement above proves nothing",
        db(u),
        db(s)
    );
}

/// The list offers an application that is playing, and never this process or anything
/// descended from it — and asking for one of those anyway (the id comes from a webview)
/// is refused, not captured.
#[test]
fn the_list_offers_other_applications_and_never_this_process_or_its_children() {
    let _engine = engine();
    // Multithreaded, as the capture side's own thread is; cpal, asked first, would make
    // this thread single-threaded.
    let _com = Com::enter();
    if !have_output("list") {
        return;
    }
    let elsewhere = Player::elsewhere(SHARED_HZ);
    let child = Player::child(OTHER_HZ);
    let grandchild = Player::grandchild(GRANDCHILD_HZ);
    let (_ours, _) = tone(OURS_HZ).expect("this process cannot play");
    elsewhere.wait_until_playing();
    child.wait_until_playing();
    grandchild.wait_until_playing();
    let me = std::process::id();
    wait_for_session(me, || None);

    let rows = candidates().expect("no list of applications");
    let procs = processes();
    eprintln!(
        "list: this process {me}, its child {}, grandchild {}, the other player {}; offered {rows:?}",
        child.pid, grandchild.pid, elsewhere.pid
    );
    assert!(
        descends_from_us(&procs, child.pid) && descends_from_us(&procs, grandchild.pid),
        "a descendant of this process is not recognised as one"
    );
    assert!(
        !descends_from_us(&procs, elsewhere.pid),
        "a sibling of this process counts as ours"
    );
    assert!(
        rows.iter().any(|r| r.id == id_of(elsewhere.pid)),
        "an application that is playing was not offered"
    );
    for r in &rows {
        let pid = pid_of(&r.id).expect("a pid: id");
        assert!(
            !descends_from_us(&procs, pid) && !contains_us(&procs, pid),
            "offered something this process belongs to or started: {r:?}"
        );
    }

    let mixer = Arc::new(Mixer::default());
    let mut captures = Captures::new(mixer);
    let asked = vec![id_of(me), id_of(child.pid), id_of(grandchild.pid)];
    let out = captures.reconcile(&Want {
        everything_else: false,
        by_app: false,
        apps: asked.clone(),
    });
    for id in &asked {
        assert!(
            out.failed
                .iter()
                .any(|(f, why)| f == id && why.contains("never shared")),
            "{id} was not refused: {out:?}"
        );
    }
    assert!(captures.taps.is_empty(), "something was captured anyway");
}

// What the audio engine itself delivers — format, cadence, silence, a target that exits,
// many starts and stops — observed with the same players and tools.
#[path = "windows_engine_tests.rs"]
mod engine_behaviour;

// The output device's own loopback, which is what the share captures where process
// loopback is not used.
#[path = "windows_endpoint_tests.rs"]
mod endpoint;

// "Everything except us" built from one capture per application.
#[path = "windows_union_tests.rs"]
mod union;

// Each tier made to fail inside real captures, and what takes over.
#[path = "windows_fallback_tests.rs"]
mod fallback;

// Communications-category streams, and a proven route not given up for them.
#[path = "windows_comm_tests.rs"]
mod comm;

// What an independent review found: switching system audio over a tick, a capture that
// dies late, one that will not stop, a re-creation that fails, a failed snapshot.
#[path = "windows_review_tests.rs"]
mod review;

// Hours of one capture, for the Windows bug that turns them crackly (opt-in).
#[path = "windows_soak_tests.rs"]
mod soak;
