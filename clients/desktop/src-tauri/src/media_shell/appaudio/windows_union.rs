//! "Everything except us", built from one include-mode capture per application.
//!
//! Where the single exclude-self capture is not trusted (below Windows 11) or has
//! failed, system audio is every application with an audio session that is not ours,
//! each captured on its own and summed in the [`Mixer`] — the way Linux builds it from
//! per-stream captures. What it rests on:
//!
//! * **Never ours.** Nothing descended from this process at any depth is captured, nor
//!   anything whose tree would contain this process ([`procs::capture_targets`]). The
//!   single exclude capture cannot promise that: it leaves this process's grandchildren
//!   in, WebView2's audio process among them.
//! * **Each application once.** A capture of a process's tree holds its children, so a
//!   launcher that plays and its game that plays are one capture, not two.
//! * **Who plays changes.** Each pass (every [`super::super::LOOK_EVERY`]) looks at the
//!   sessions again: an application that starts playing is captured within a pass, one
//!   that exits is let go, and one that merely pauses keeps its capture for as long as
//!   its process lives — a paused player's session may come and go, and tearing the
//!   capture down and up again with it would be a gap each time.
//! * **One application is not the route.** One that cannot be captured is skipped, said
//!   once, and not tried again while it is the same program. The route as a whole is
//!   given up only when it is demonstrably not working: others audibly playing, by
//!   their session meters, while every capture together heard nothing.
//!
//! Not in it, unlike the output device: the Windows system sounds (they have no process
//! of their own to capture).

use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::capture::{Mode, ProcTap};
use super::procs::{self, Procs};
use super::{descends_from_us, display_name, Session, DEAF_CHECKS, OTHERS_AUDIBLE};
use crate::media_shell::appaudio::mix::Mixer;

/// How long an application whose capture was refused is left out before it is tried
/// again. Long enough that a refusal that persists costs one failed open (about 1 ms) per
/// application every ten seconds; short enough that a passing one is over unnoticed.
const RETRY: Duration = Duration::from_secs(10);

/// Refusals so far, for the tests that must see none.
#[cfg(test)]
pub(super) static REFUSALS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

#[derive(Default)]
pub(super) struct Union {
    /// One capture per chosen process, with the executable it was when chosen.
    taps: HashMap<u32, (ProcTap, String)>,
    /// Processes that could not be captured, with the executable they were and when: not
    /// tried again for [`RETRY`] while that holds — a refusal may have been passing (a
    /// capture of the same tree still closing), so it is not for ever.
    refused: HashMap<u32, (String, Instant)>,
    deafness: DeafCheck,
}

/// Is a route that should be hearing something hearing nothing — demonstrably, not
/// merely because what is playing is something it cannot hear?
///
/// A route is given up for silence only if it has **never** delivered anything audible
/// in this session while what it covers was audibly playing for [`DEAF_CHECKS`] checks in
/// a row, a second apart: the "activates fine, then delivers nothing" failure reported
/// on unpatched Windows 10 2004/20H2. Once it has delivered audible sound it is proven,
/// and silence alone never demotes it again — only an error does (a capture that ends,
/// or cannot be re-created).
///
/// Before the latch, any non-ours session with a loud meter while the capture heard
/// nothing new counted against it — which is also what a healthy capture looks like
/// whenever the only thing playing is something process loopback cannot hear: another
/// voice app's call (Communications-category streams are reported silent to it on
/// recent Windows 11), or, app by app, an application whose capture failed to open. That
/// demoted a working route to the output device, the one tier where the far end can hear
/// themselves.
///
/// Left over, and accepted: a share whose very first sound is one the route cannot hear,
/// playing alone for the whole window, still demotes it.
#[derive(Default)]
pub(super) struct DeafCheck {
    /// Has delivered audible sound this session.
    proven: bool,
    /// Consecutive checks with something it covers audibly playing and nothing heard.
    quiet: u32,
    last: Option<Instant>,
}

impl DeafCheck {
    /// One look; acts at most once a second. `heard`: audible packets the route has
    /// delivered so far; `playing`: something it covers is audibly playing now. True:
    /// give the route up.
    pub(super) fn deaf(
        &mut self,
        heard: u64,
        playing: impl FnOnce() -> bool,
        now: Instant,
    ) -> bool {
        if heard > 0 {
            self.proven = true;
        }
        if self.proven {
            return false;
        }
        let last = *self.last.get_or_insert(now);
        if now.duration_since(last) < Duration::from_secs(1) {
            return false;
        }
        self.last = Some(now);
        self.quiet = if playing() { self.quiet + 1 } else { 0 };
        self.quiet >= DEAF_CHECKS
    }
}

impl Union {
    pub(super) fn is_empty(&self) -> bool {
        self.taps.is_empty()
    }

    /// Stop everything.
    pub(super) fn clear(&mut self) {
        self.taps.clear();
        self.refused.clear();
        self.deafness = DeafCheck::default();
    }

    /// The processes being captured.
    #[cfg(test)]
    pub(super) fn pids(&self) -> Vec<u32> {
        self.taps.keys().copied().collect()
    }

    /// One pass. `Err` when the route as a whole does not work.
    pub(super) fn reconcile(
        &mut self,
        mixer: &Arc<Mixer>,
        procs: &Procs,
        sessions: &[Session],
    ) -> Result<(), String> {
        let me = std::process::id();
        // Captures whose process is gone, or is another program now, or whose stream
        // ended, are let go first: what is chosen next starts from what is really there.
        self.taps.retain(|pid, (tap, exe)| {
            let alive = procs.get(pid).is_some_and(|p| p.exe == *exe);
            if alive && tap.ended() {
                crate::diag!(
                    "[media] share-audio: the capture of {} (process {pid}) stopped ({}) — left out",
                    display_name(exe),
                    tap.error()
                );
            }
            alive && !tap.ended()
        });
        self.refused
            .retain(|pid, (exe, _)| procs.get(pid).is_some_and(|p| p.exe == *exe));

        let mut wanted: Vec<u32> = sessions.iter().map(|s| s.pid).collect();
        wanted.extend(self.taps.keys());
        wanted.retain(|pid| {
            !self
                .refused
                .get(pid)
                .is_some_and(|(_, at)| at.elapsed() < RETRY)
        });
        let chosen = procs::capture_targets(procs, &wanted, me);
        // A capture whose process is now held by another capture — its parent started
        // playing too — goes, or its sound would be sent twice.
        self.taps.retain(|pid, _| chosen.contains(pid));
        for pid in chosen {
            if self.taps.contains_key(&pid) {
                continue;
            }
            let exe = procs.get(&pid).map(|p| p.exe.clone()).unwrap_or_default();
            match ProcTap::open(pid, Mode::Include, mixer) {
                Ok(tap) => {
                    crate::diag!(
                        "[media] share-audio: everything except this app now includes {} (process {pid})",
                        display_name(&exe)
                    );
                    self.taps.insert(pid, (tap, exe));
                }
                Err(e) => {
                    #[cfg(test)]
                    REFUSALS.fetch_add(1, Ordering::Relaxed);
                    // Said the first time; a retry that fails again is quiet.
                    if !self.refused.contains_key(&pid) {
                        crate::diag!(
                            "[media] share-audio: {} (process {pid}) cannot be captured ({e}) — left out of everything except this app, tried again every {} s",
                            display_name(&exe),
                            RETRY.as_secs()
                        );
                    }
                    self.refused.insert(pid, (exe, Instant::now()));
                }
            }
        }
        for (tap, _) in self.taps.values_mut() {
            if tap.refresh_due() {
                let _ = tap.refresh(mixer);
            }
        }
        self.deafness(procs, sessions)
    }

    /// Is the route hearing anything, while others are demonstrably playing?
    ///
    /// What counts as playing is only what a capture covers — a target, or a process
    /// within its reach — since an application that could not be opened, being loud,
    /// says nothing about whether the captures work. With no capture at all, any other
    /// application playing counts: a route that captures nothing is not working.
    fn deafness(&mut self, procs: &Procs, sessions: &[Session]) -> Result<(), String> {
        let heard: u64 = self
            .taps
            .values()
            .map(|(tap, _)| tap.tally.heard.load(Ordering::Relaxed))
            .sum();
        let covered = |mut pid: u32| {
            for _ in 0..=procs::INCLUDE_REACH {
                if self.taps.contains_key(&pid) {
                    return true;
                }
                match procs::parent_of(procs, pid) {
                    Some(parent) => pid = parent,
                    None => return false,
                }
            }
            false
        };
        let playing = || {
            sessions.iter().any(|s| {
                s.peak >= OTHERS_AUDIBLE
                    && !descends_from_us(procs, s.pid)
                    && (self.taps.is_empty() || covered(s.pid))
            })
        };
        if self.deafness.deaf(heard, playing, Instant::now()) {
            self.clear();
            return Err("it captured silence while other applications were audibly playing".into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Checks a second apart from `t0`.
    fn at(t0: Instant, s: u64) -> Instant {
        t0 + Duration::from_secs(s)
    }

    #[test]
    fn a_route_that_never_hears_anything_while_its_applications_play_is_given_up() {
        let (mut d, t0) = (DeafCheck::default(), Instant::now());
        let verdicts: Vec<bool> = (0..=DEAF_CHECKS as u64)
            .map(|s| d.deaf(0, || true, at(t0, s)))
            .collect();
        assert!(!verdicts[..DEAF_CHECKS as usize].contains(&true));
        assert!(verdicts[DEAF_CHECKS as usize], "{verdicts:?}");
    }

    #[test]
    fn a_route_that_has_heard_something_is_never_given_up_for_silence() {
        let (mut d, t0) = (DeafCheck::default(), Instant::now());
        assert!(!d.deaf(3, || true, at(t0, 0)));
        // From now on nothing new is heard, and something it covers plays loudly.
        assert!((1..60).all(|s| !d.deaf(3, || true, at(t0, s))));
    }

    #[test]
    fn quiet_moments_reset_the_count_and_checks_come_a_second_apart() {
        let (mut d, t0) = (DeafCheck::default(), Instant::now());
        // The first look only starts the clock; then three loud seconds, a quiet one,
        // and three loud again — no four in a row.
        let playing = [true, true, true, true, false, true, true, true];
        for (s, p) in playing.iter().enumerate() {
            assert!(!d.deaf(0, || *p, at(t0, s as u64)));
        }
        // Looks less than a second after the last counted one do not count.
        let half = Duration::from_millis(500);
        assert!(!d.deaf(0, || true, at(t0, 7) + half));
        assert!(!d.deaf(0, || true, at(t0, 7) + half + half / 2));
        assert!(
            d.deaf(0, || true, at(t0, 8)),
            "the fourth loud second in a row"
        );
    }

    #[test]
    fn nothing_playing_is_never_deafness() {
        let (mut d, t0) = (DeafCheck::default(), Instant::now());
        assert!((0..60).all(|s| !d.deaf(0, || false, at(t0, s))));
    }
}
