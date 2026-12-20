//! Process loopback on a real Windows machine.
//!
//! Nothing here can run where the rest of the crate is developed: these tests exist for
//! the Windows workflow (`.github/workflows/windows.yml`), which runs them on GitHub's
//! Windows Server images. They hold the backend to what it does against the real audio
//! engine, not to what the documentation says it should do.

use std::sync::Mutex;

use windows::Win32::Media::Audio::IAudioClient;

use super::capture::{activate, bare_stream, Tally};
use super::*;

/// One at a time: every test here talks to the same audio engine, and later ones play
/// tones that would land in each other's captures.
static ENGINE: Mutex<()> = Mutex::new(());

fn engine() -> std::sync::MutexGuard<'static, ()> {
    ENGINE.lock().unwrap_or_else(|p| p.into_inner())
}

/// What became of each activation, by the way it left [`activate`].
#[derive(Debug, Default)]
struct Paths {
    /// Completed, and Windows handed over an audio client.
    ok: u32,
    /// Completed, with an error from Windows.
    refused: u32,
    /// `ActivateAudioInterfaceAsync` itself failed.
    unavailable: u32,
    /// Never completed while we waited.
    timed_out: u32,
    /// The first message of each kind, for the log.
    seen: Vec<String>,
}

impl Paths {
    fn count(&mut self, outcome: Result<IAudioClient, String>) {
        let e = match outcome {
            Ok(_) => {
                self.ok += 1;
                return;
            }
            Err(e) => e,
        };
        if e.starts_with("Windows did not finish") {
            self.timed_out += 1;
        } else if e.starts_with("process loopback is not available") {
            self.unavailable += 1;
        } else {
            self.refused += 1;
        }
        if !self.seen.contains(&e) {
            self.seen.push(e);
        }
    }

    /// Activations that went all the way through `activate`, including the part that
    /// releases what was handed to Windows.
    fn finished(&self) -> u32 {
        self.ok + self.refused + self.unavailable
    }
}

/// Allocate and free a spread of small blocks, so that a heap whose free lists have been
/// damaged is walked while the test is still running rather than at some later exit.
fn churn_the_heap() {
    let blocks: Vec<Vec<u8>> = (0..256).map(|i| vec![i as u8; 8 + i % 64]).collect();
    drop(blocks);
}

/// Every share with an application ticked activates process loopback, and on Windows 11
/// so does every share of system audio. Activating it — and letting go of what the
/// activation was given — must not corrupt this process, however often it is done and
/// whether Windows says yes or no.
#[test]
fn activating_process_loopback_over_and_over_leaves_the_heap_intact() {
    let _engine = engine();
    let _com = Com::enter();
    let me = std::process::id();
    let mut paths = Paths::default();
    for _ in 0..25 {
        for mode in [Mode::Include, Mode::Exclude] {
            // SAFETY: COM is initialised on this thread (`_com`).
            paths.count(unsafe { activate(me, mode) });
            churn_the_heap();
        }
        // A machine that never answers would make this a two-minute test of nothing.
        if paths.timed_out >= 2 {
            break;
        }
    }
    eprintln!(
        "process loopback on build {}: {} handed over a client, {} refused, {} unavailable, {} timed out; {:?}",
        os_build(),
        paths.ok,
        paths.refused,
        paths.unavailable,
        paths.timed_out,
        paths.seen
    );
    assert!(
        paths.finished() > 0,
        "every activation timed out, so the code that releases the request never ran: {:?}",
        paths.seen
    );
}

/// The same through the whole capture: open, start, stop, in both directions, again and
/// again — what a share does every time an application is ticked and unticked.
#[test]
fn capturing_this_process_can_be_started_and_stopped_over_and_over() {
    let _engine = engine();
    let mixer = Arc::new(Mixer::default());
    let me = std::process::id();
    let (mut opened, mut failed) = (0, Vec::<String>::new());
    for _ in 0..10 {
        for mode in [Mode::Include, Mode::Exclude] {
            match ProcTap::open(me, mode, &mixer) {
                Ok(tap) => {
                    opened += 1;
                    std::thread::sleep(Duration::from_millis(30));
                    drop(tap);
                }
                Err(e) => {
                    if !failed.contains(&e) {
                        failed.push(e);
                    }
                }
            }
            churn_the_heap();
        }
    }
    eprintln!("captures of this process: {opened} opened; failures seen: {failed:?}");
}

// Real tones through a real output device.
#[path = "windows_live_tests.rs"]
mod live;
