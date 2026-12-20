//! Windows: WASAPI *process loopback*.
//!
//! `ActivateAudioInterfaceAsync` on the virtual device `VAD\Process_Loopback` hands back
//! an `IAudioClient` that captures the audio of one process tree — or of everything
//! *except* one process tree. Both are used:
//!
//! * **Everything except us** ([`Mode::Exclude`] on this process) is the system-audio
//!   path where it is available. The call's own playout is rendered by this process, so
//!   it is not in the capture, and the echo canceller that the endpoint loopback needs
//!   has nothing to do. The "tree" is this process and its *children*: measured on
//!   builds 20348 and 26100, a child's audio is left out and a grandchild's is not.
//!   WebView2 plays the page's audio from a grandchild (app → msedgewebview2 → its
//!   audio process), so the app's own web audio is in the share on this path; the call
//!   is not, being rendered here.
//! * **One application** ([`Mode::Include`] on its root process) is a row in the
//!   tick-list. No injection into the other process, no driver: the audio engine does
//!   the routing, which is also why elevation and anti-cheat are not obstacles here the
//!   way they are for a hook.
//!
//! ## Which Windows
//!
//! Microsoft documents the API from build 20348, which for a desktop means Windows 11.
//! It is present and works on Windows 10 from version 2004 (build 19041) — OBS has
//! shipped its per-application capture on exactly that floor since OBS 28 — so the
//! tick-list is offered from 19041 and "everything except us" from Windows 11, where it
//! is documented. Neither is trusted on the strength of a version number: activation
//! that fails is reported, and a system capture that stays silent while other
//! applications are audibly playing is abandoned for the endpoint loopback (see
//! [`Captures::reconcile`]). A share with an echo canceller behind it is a working
//! share; a silent one is not.

use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::Arc;
#[cfg(test)]
use std::time::Duration;
use std::time::Instant;

use windows::core::Interface;
use windows::Win32::Foundation::{RPC_E_CHANGED_MODE, S_OK};
use windows::Win32::Media::Audio::Endpoints::IAudioMeterInformation;
use windows::Win32::Media::Audio::{
    eRender, AudioSessionStateExpired, IAudioSessionControl2, IAudioSessionManager2,
    IMMDeviceEnumerator, MMDeviceEnumerator, DEVICE_STATE_ACTIVE,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_ALL, COINIT_MULTITHREADED,
};

use super::mix::Mixer;
use super::{Candidate, Everything, Outcome, Want};

// One capture: activation, the stream, and the thread that pumps it.
#[path = "windows_capture.rs"]
mod capture;
use capture::{Mode, ProcTap};
// The process table, and who is whose.
#[path = "windows_procs.rs"]
mod procs;
#[cfg(test)]
use procs::processes;
use procs::{root_of, Procs};
// "Everything except us", one capture per application.
#[path = "windows_union.rs"]
mod union;

// Against the real audio engine; only ever run by the Windows workflow.
#[cfg(test)]
#[path = "windows_tests.rs"]
mod tests;

/// Windows 10 version 2004: where process loopback first works.
const BUILD_PER_APP: u32 = 19_041;
/// Windows 11: where it is documented, and where the system path relies on it.
const BUILD_EXCLUDE_SELF: u32 = 22_000;

/// The real OS build number. `GetVersionEx` reports whatever the manifest claims
/// compatibility with; `RtlGetVersion` does not lie.
/// Set by tests: the build to behave as, so that every tier's logic runs on any runner.
#[cfg(test)]
pub(super) static BUILD_FOR_TESTS: std::sync::atomic::AtomicU32 =
    std::sync::atomic::AtomicU32::new(0);

fn os_build() -> u32 {
    #[cfg(test)]
    {
        let pretend = BUILD_FOR_TESTS.load(Ordering::Relaxed);
        if pretend != 0 {
            return pretend;
        }
    }
    #[repr(C)]
    struct OsVersionInfo {
        size: u32,
        major: u32,
        minor: u32,
        build: u32,
        platform: u32,
        csd: [u16; 128],
    }
    #[link(name = "ntdll")]
    extern "system" {
        fn RtlGetVersion(info: *mut OsVersionInfo) -> i32;
    }
    static BUILD: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *BUILD.get_or_init(|| {
        let mut info = OsVersionInfo {
            size: std::mem::size_of::<OsVersionInfo>() as u32,
            major: 0,
            minor: 0,
            build: 0,
            platform: 0,
            csd: [0; 128],
        };
        // SAFETY: `info` is a correctly sized, writable OSVERSIONINFOW, and the
        // function writes nothing beyond `size` bytes.
        if unsafe { RtlGetVersion(&mut info) } == 0 {
            info.build
        } else {
            0
        }
    })
}

pub(super) fn unsupported() -> Option<String> {
    (os_build() < BUILD_PER_APP)
        .then(|| "Sharing a single app's audio needs Windows 10 version 2004 or newer.".to_string())
}

pub(super) fn exclude_self() -> bool {
    os_build() >= BUILD_EXCLUDE_SELF
}

/// How system audio is taken as "everything except us", by build:
///
/// | build | in order |
/// |---|---|
/// | 22000 and up (Windows 11) | one exclude-self capture → app by app → output device |
/// | 19041 – 21999 (Windows 10 2004+) | app by app → output device |
/// | older | output device |
///
/// Exclude mode below Windows 11 is not trusted by anyone shipping it (Chromium gates all
/// process loopback on Windows 11); include mode has years of use from 19041 (OBS), so
/// on Windows 10 "everything except us" is built from include-mode captures, the way
/// Linux builds it from per-stream ones. `SONA_SHARE_AUDIO` can force either way.
pub(super) fn everything(
    exclude_usable: bool,
    forced: Option<super::Forced>,
) -> Option<Everything> {
    use super::Forced;
    if os_build() < BUILD_PER_APP {
        return None;
    }
    match forced {
        Some(Forced::Endpoint) => None,
        Some(Forced::ByApp) => Some(Everything::ByApp),
        // Forced, it is tried below Windows 11 too — and its failure goes straight to
        // the output device, so that the forced way is the way that ran.
        Some(Forced::Exclude) => exclude_usable.then_some(Everything::Exclude),
        None if exclude_self() && exclude_usable => Some(Everything::Exclude),
        None => Some(Everything::ByApp),
    }
}

/// Why app by app rather than one capture, when it is not because that one failed.
pub(super) fn why_not_exclude(forced: Option<super::Forced>) -> Option<String> {
    if forced == Some(super::Forced::ByApp) {
        Some("SONA_SHARE_AUDIO=byapp".into())
    } else if !exclude_self() {
        Some(format!(
            "build {} is below Windows 11, where one capture of everything is not relied on",
            os_build()
        ))
    } else {
        None
    }
}

/// Why the output device, when nothing failed to put it there.
pub(super) fn why_endpoint() -> Option<String> {
    (os_build() < BUILD_PER_APP).then(|| {
        format!(
            "build {} is older than Windows 10 2004, which has no per-application capture",
            os_build()
        )
    })
}

/// Only Linux ever waits on finding its own playout (see `routing`); nothing to look at.
pub(super) fn playout_visible() -> Option<bool> {
    None
}

/// COM for the current thread, released when dropped.
struct Com(bool);

impl Com {
    fn enter() -> Com {
        // SAFETY: plain COM initialisation; paired with `CoUninitialize` in `Drop` only
        // when this call is the one that succeeded.
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        // A thread someone else already made single-threaded still has COM; it is just
        // not ours to release.
        Com(hr.is_ok() && hr != RPC_E_CHANGED_MODE)
    }
}

impl Drop for Com {
    fn drop(&mut self) {
        if self.0 {
            // SAFETY: balances the successful `CoInitializeEx` in `enter`.
            unsafe { CoUninitialize() };
        }
    }
}

/// Is `pid` this process or descended from it at any depth (WebView2's helpers)?
fn descends_from_us(procs: &Procs, pid: u32) -> bool {
    procs::descends_from(procs, pid, std::process::id())
}

/// Would a capture of the tree rooted at `root` contain this process?
fn contains_us(procs: &Procs, root: u32) -> bool {
    procs::contains(procs, root, std::process::id())
}

fn display_name(exe: &str) -> String {
    let stem = exe
        .rsplit_once('.')
        .filter(|(_, ext)| ext.eq_ignore_ascii_case("exe"))
        .map_or(exe, |(stem, _)| stem);
    if stem.is_empty() {
        "Unknown application".into()
    } else {
        stem.to_string()
    }
}

/// One audio session on a render endpoint: who owns it, and how loud it is right now.
struct Session {
    pid: u32,
    peak: f32,
}

/// Every live audio session on every active output device.
///
/// SAFETY (for the whole body): COM calls on interfaces obtained in this function and
/// released when they go out of scope; the caller holds a [`Com`] guard for the thread.
fn sessions() -> Result<Vec<Session>, String> {
    let mut found = Vec::new();
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).map_err(|e| e.to_string())?;
        let devices = enumerator
            .EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)
            .map_err(|e| e.to_string())?;
        for d in 0..devices.GetCount().unwrap_or(0) {
            // One endpoint that will not answer must not empty the whole list.
            let Ok(device) = devices.Item(d) else {
                continue;
            };
            let Ok(manager) = device.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) else {
                continue;
            };
            let Ok(list) = manager.GetSessionEnumerator() else {
                continue;
            };
            for i in 0..list.GetCount().unwrap_or(0) {
                let Ok(control) = list.GetSession(i) else {
                    continue;
                };
                if control
                    .GetState()
                    .is_ok_and(|s| s == AudioSessionStateExpired)
                {
                    continue;
                }
                let Ok(control2) = control.cast::<IAudioSessionControl2>() else {
                    continue;
                };
                // The "system sounds" session belongs to no application.
                if control2.IsSystemSoundsSession() == S_OK {
                    continue;
                }
                let pid = control2.GetProcessId().unwrap_or(0);
                if pid == 0 {
                    continue;
                }
                let peak = control
                    .cast::<IAudioMeterInformation>()
                    .and_then(|m| m.GetPeakValue())
                    .unwrap_or(0.0);
                found.push(Session { pid, peak });
            }
        }
    }
    Ok(found)
}

fn id_of(root: u32) -> String {
    format!("pid:{root}")
}

fn pid_of(id: &str) -> Option<u32> {
    id.strip_prefix("pid:")?.parse().ok()
}

pub(super) fn candidates() -> Result<Vec<Candidate>, String> {
    let _com = Com::enter();
    // Without the process table nothing can be told apart from this process's own sound.
    let procs = procs::snapshot().ok_or("the list of processes could not be read")?;
    let mut rows: Vec<Candidate> = Vec::new();
    for s in sessions()? {
        if descends_from_us(&procs, s.pid) {
            continue; // never our own audio: that is the echo
        }
        let root = root_of(&procs, s.pid);
        if contains_us(&procs, root) {
            continue; // whatever launched us: its tree includes us
        }
        let id = id_of(root);
        if rows.iter().any(|r| r.id == id) {
            continue;
        }
        let name = procs
            .get(&root)
            .map(|p| display_name(&p.exe))
            .unwrap_or_else(|| format!("Process {root}"));
        rows.push(Candidate {
            id,
            name,
            detail: String::new(),
        });
    }
    // Two instances of one program are two rows with one name; say which is which.
    let names: Vec<String> = rows.iter().map(|r| r.name.clone()).collect();
    for r in rows.iter_mut() {
        if names.iter().filter(|n| **n == r.name).count() > 1 {
            r.detail = format!("process {}", pid_of(&r.id).unwrap_or(0));
        }
    }
    Ok(rows)
}

// ── Capture side ────────────────────────────────────────────────────────────────────

/// Another application this loud is audibly playing (about −34 dBFS peak).
const OTHERS_AUDIBLE: f32 = 0.02;
/// Consecutive one-second checks in which other applications were audible and the
/// system capture heard nothing, before it is declared not to be working.
const DEAF_CHECKS: u32 = 4;

pub(super) struct Captures {
    mixer: Arc<Mixer>,
    _com: Com,
    /// Everything except this process, in one capture.
    everything: Option<ProcTap>,
    /// Everything except this process, one capture per application.
    union: union::Union,
    /// One per ticked application, with the executable it was when ticked.
    taps: HashMap<String, (ProcTap, String)>,
    /// The system capture's self-check: when it last ran, what the capture had heard
    /// by then, and how many checks in a row came up deaf.
    deafness: union::DeafCheck,
}

impl Captures {
    pub(super) fn new(mixer: Arc<Mixer>) -> Captures {
        Captures {
            mixer,
            _com: Com::enter(),
            everything: None,
            union: union::Union::default(),
            taps: HashMap::new(),
            deafness: union::DeafCheck::default(),
        }
    }

    pub(super) fn reconcile(&mut self, want: &Want) -> Outcome {
        let mut out = Outcome::default();

        // What is no longer wanted goes first, so that nothing is opened while a capture
        // of the same tree is still running: a build that refuses a second capture of one
        // tree (20348 does) would refuse the new one, and an application would be lost
        // for the session when system audio is switched on or off over its tick.
        if !want.everything_else || want.by_app {
            self.everything = None;
            self.deafness = union::DeafCheck::default();
        }
        if !want.everything_else || !want.by_app {
            self.union.clear();
        }
        self.taps.retain(|id, _| want.apps.contains(id));

        // ── Everything except us ──
        if !want.everything_else {
            // Nothing of the kind wanted.
        } else if want.by_app {
            // A failed snapshot is no information this pass, not every application gone.
            if let Some(procs) = procs::snapshot() {
                match sessions() {
                    Ok(sessions) => {
                        if let Err(why) = self.union.reconcile(&self.mixer, &procs, &sessions) {
                            out.everything_else_failed = Some(why);
                        }
                    }
                    Err(e) if self.union.is_empty() => out.everything_else_failed = Some(e),
                    Err(_) => {}
                }
            }
        } else if self.everything.is_none() {
            match ProcTap::open(std::process::id(), Mode::Exclude, &self.mixer) {
                Ok(tap) => {
                    crate::diag!(
                        "[media] share-audio: capturing everything except this app (process loopback) — the call's own playout is not in it, so there is no echo to cancel"
                    );
                    self.everything = Some(tap);
                    self.deafness = union::DeafCheck::default();
                }
                Err(e) => out.exclude_failed = Some(e),
            }
        } else if let Some(tap) = &mut self.everything {
            if tap.ended() {
                out.exclude_failed = Some(tap.error());
                self.everything = None;
            } else if tap.refresh_due() && tap.refresh(&self.mixer).is_err() {
                // A re-creation is something done to a working capture: its failing costs
                // one fresh start on the next pass, not the route.
                self.everything = None;
            } else {
                // Is it actually hearing anything? A capture that opened and delivers
                // nothing looks, from here, exactly like a quiet machine — unless
                // something else on the machine is demonstrably making sound, and the
                // capture has never heard anything at all (see `union::DeafCheck`).
                let heard = tap.tally.heard.load(Ordering::Relaxed);
                let playing = || {
                    let Some(procs) = procs::snapshot() else {
                        return false;
                    };
                    sessions()
                        .unwrap_or_default()
                        .into_iter()
                        .any(|s| s.peak >= OTHERS_AUDIBLE && !descends_from_us(&procs, s.pid))
                };
                if self.deafness.deaf(heard, playing, Instant::now()) {
                    out.exclude_failed = Some(
                        "it captured silence while other applications were audibly playing".into(),
                    );
                    self.everything = None;
                }
            }
        }

        // ── Ticked applications ──
        if want.apps.is_empty() {
            return out;
        }
        let Some(procs) = procs::snapshot() else {
            return out;
        };
        // Two ticked rows where one's tree holds the other — a launcher and its game —
        // are one capture: the other row's sound is already in it.
        let ticked: Vec<u32> = want.apps.iter().filter_map(|id| pid_of(id)).collect();
        let held = procs::capture_targets(&procs, &ticked, std::process::id());
        for id in &want.apps {
            let Some(pid) = pid_of(id) else {
                out.failed.push((id.clone(), "not an application".into()));
                continue;
            };
            if descends_from_us(&procs, pid) || contains_us(&procs, pid) {
                out.failed
                    .push((id.clone(), "this app's own audio is never shared".into()));
                continue;
            }
            let exe_now = procs.get(&pid).map(|p| p.exe.clone());
            if exe_now.is_some() && !held.contains(&pid) {
                self.taps.remove(id);
                continue;
            }
            match self.taps.get_mut(id) {
                Some((tap, exe)) => {
                    // Exited — or exited and had its process id handed to something
                    // else, which must not inherit the tick.
                    if exe_now.as_deref() != Some(exe.as_str()) {
                        self.taps.remove(id);
                        out.gone.push(id.clone());
                    } else if tap.ended() {
                        let why = tap.error();
                        self.taps.remove(id);
                        out.failed.push((id.clone(), why));
                    } else if tap.refresh_due() && tap.refresh(&self.mixer).is_err() {
                        // One fresh start on the next pass before it is called
                        // uncapturable (see above).
                        self.taps.remove(id);
                    }
                }
                None => {
                    let Some(exe) = exe_now else {
                        out.gone.push(id.clone());
                        continue;
                    };
                    match ProcTap::open(pid, Mode::Include, &self.mixer) {
                        Ok(tap) => {
                            crate::diag!(
                                "[media] share-audio: capturing {} (process {pid})",
                                display_name(&exe)
                            );
                            self.taps.insert(id.clone(), (tap, exe));
                        }
                        Err(e) => out.failed.push((id.clone(), e)),
                    }
                }
            }
        }
        out
    }
}
