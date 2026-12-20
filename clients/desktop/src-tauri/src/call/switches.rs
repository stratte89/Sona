//! What the user has switched on or off in a call — mute, camera, screen, the share's
//! audio — kept for the whole of the call rather than for one media session of it, and
//! the capture outside the engine that has to end with the call.
//!
//! **A dropped 1:1 call is resumed in a fresh media session** ([`super::reconnect`]), and
//! each session used to be built with brand-new switches: all off, *mute included*. The
//! page shows none of that — it keeps its buttons through "reconnecting…" and does not
//! send them again — so a user who had muted themselves came back from a network drop
//! with a muted button and a live microphone, and one who was sharing came back with a
//! "sharing" button and nothing sent. The switches now belong to the call: the session
//! that resumes it is handed the same ones before it starts, so its first captured frame
//! is already read against the user's mute.
//!
//! **The capture has to end with the call, not with a session.** On the desktop every
//! capture is lazy — it stops itself a moment after the engine stops asking — but on
//! Android the camera, the MediaProjection (with its notification) and the playback
//! capture are started and stopped by explicit calls into the Kotlin bridge, and only the
//! user's own button ever made the stop call. A call that ended any other way — hung up
//! with the camera on, the peer hanging up, the network giving up — left the camera open
//! and the screen being captured after it. [`CallMedia`] carries a guard that makes the
//! stop calls when the last thing holding the call's switches lets go of them: that is
//! the call being over, by whichever path, and not a session ending inside a resume.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex, PoisonError};

use client_core::media::MediaToggles;

/// The microphone mute the engine reads, made of two reasons to be silent: the user's own
/// button, and another call holding the audio (Core-Telecom's "inactive"). Either one
/// silences; lifting one leaves the other. They used to share the engine's one flag, so a
/// cellular call ending — "active" — unmuted a user who had muted themselves before it.
#[derive(Clone)]
pub(crate) struct Mute {
    /// The flag the engine reads.
    engine: Arc<AtomicBool>,
    /// (the user's button, held by another call). Behind one lock so two writers cannot
    /// interleave their read of one with the write of the other.
    why: Arc<Mutex<(bool, bool)>>,
}

impl Mute {
    /// Over the engine's flag, which starts as whatever it is (a new call's: off).
    pub(crate) fn new(engine: Arc<AtomicBool>) -> Mute {
        let user = engine.load(Relaxed);
        crate::audio::probe::set_mic_muted(user);
        Mute {
            engine,
            why: Arc::new(Mutex::new((user, false))),
        }
    }

    fn update(&self, f: impl FnOnce(&mut (bool, bool))) {
        let mut why = self.why.lock().unwrap_or_else(PoisonError::into_inner);
        f(&mut why);
        self.engine.store(why.0 || why.1, Relaxed);
        // The voice report's reading of the capture ring (`probe::set_mic_muted`).
        crate::audio::probe::set_mic_muted(why.0 || why.1);
    }

    /// The user pressed mute (or unmute).
    pub(crate) fn set_user(&self, on: bool) {
        self.update(|why| why.0 = on);
    }

    /// Another call took the audio (`true`) or gave it back.
    pub(crate) fn set_held(&self, on: bool) {
        self.update(|why| why.1 = on);
    }

    /// What the user's button says — what the page shows.
    pub(crate) fn user(&self) -> bool {
        self.why.lock().unwrap_or_else(PoisonError::into_inner).0
    }

    /// The flag itself, for an engine started before these switches reach the call they
    /// belong to (a group call being joined: `PendingGroupClaim::won`).
    pub(crate) fn engine_flag(&self) -> Arc<AtomicBool> {
        self.engine.clone()
    }
}

/// What was being captured when a call ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Capturing {
    pub(crate) camera: bool,
    pub(crate) screen: bool,
    pub(crate) screen_audio: bool,
}

/// Ends the call's capture when dropped. One per call, shared by everything that holds
/// the call's switches, so it is dropped exactly when the call is over.
///
/// **It can never stop a newer call's capture**, which matters because the capture it
/// stops on Android is process-wide (one camera, one MediaProjection). Everything that
/// holds a call's switches lives in the session — `call`, `reconnect`, `resuming`, and a
/// group call's in `group_call` — and the account's one-call slot
/// (`call::route::call_slot_free`) is busy while any of them is there; a new call's own
/// switches are made only once it has the slot. So the last of
/// a call's switches is let go under the session lock, in the step that frees the slot,
/// before any newer call can exist — and nothing that could turn a capture on is held
/// outside the session: a resuming session is handed toggles, never the guard. [`GUARDS`]
/// watches that this stays true.
struct CaptureGuard {
    toggles: MediaToggles,
    stop: fn(Capturing),
    /// Ended ahead of the drop ([`CallMedia::end_capture`]): the drop stops nothing again.
    ended: AtomicBool,
}

impl CaptureGuard {
    /// What the call was capturing, switched off — from here on everything finds it off.
    fn take(&self) -> Capturing {
        let t = &self.toggles;
        Capturing {
            camera: t.camera_on.swap(false, Relaxed),
            screen: t.screen_on.swap(false, Relaxed),
            screen_audio: t.screen_audio_on.swap(false, Relaxed),
        }
    }
}

/// How many calls' capture guards exist. A new call's being made while another's still
/// exists means the reasoning on [`CaptureGuard`] no longer holds somewhere, and the older
/// one's stop could land on the newer call's camera: said in the log, where a field report
/// can find it.
static GUARDS: AtomicUsize = AtomicUsize::new(0);

impl Drop for CaptureGuard {
    fn drop(&mut self) {
        GUARDS.fetch_sub(1, Relaxed);
        let was = self.take();
        // Whatever of the call is still winding down sends silence and nothing else.
        self.toggles.muted.store(true, Relaxed);
        if !self.ended.load(Relaxed) {
            (self.stop)(was);
        }
    }
}

/// The platform's side of ending a call's capture.
fn stop_platform_capture(was: Capturing) {
    #[cfg(target_os = "android")]
    {
        if was.screen || was.screen_audio {
            crate::android_media::set_screen_audio_capture(false);
        }
        if was.screen {
            // The MediaProjection, its virtual display and its foreground service (the
            // "sharing your screen" notification) all go with this.
            crate::android_media::set_screen_capture(false);
        }
        if was.camera {
            crate::android_media::set_camera_capture(false);
        }
    }
    // The desktop's capture threads stop by themselves once the engine stops asking for
    // frames (`media_shell::CAPTURE_LINGER`); the switches cleared above are what stop it
    // asking, if anything of the session is still running. What does not stop by itself is
    // the share's choice of audio: the app-audio side stays bound to this call's switch,
    // and its capture thread, lingering, re-applies the choice — which would set the switch
    // straight back on. Cleared here, for a call that was sharing (one that never was has
    // nothing in it to clear, and must not touch a later call's).
    #[cfg(not(target_os = "android"))]
    if was.screen || was.screen_audio {
        crate::media_shell::appaudio::stopped();
    }
}

/// A call's switches, kept for the whole call: the toggles the engine reads, the two
/// halves of the mute, and the guard that ends the call's capture. A 1:1 call's, carried
/// across its resumes; a group call's, for as long as `Session::group_call` holds it.
#[derive(Clone)]
pub(crate) struct CallMedia {
    /// What the engine reads — the live session's, and the same flags for the session
    /// that resumes this call.
    pub(crate) toggles: MediaToggles,
    pub(crate) mute: Mute,
    _capture: Arc<CaptureGuard>,
}

impl CallMedia {
    /// A new call's: everything off.
    pub(crate) fn new() -> CallMedia {
        CallMedia::with_stop(stop_platform_capture)
    }

    /// End the call's capture now rather than when the last holder lets go — for a call
    /// that is over and about to tell the platform so. Once: the guard's own drop then
    /// stops nothing again (it still leaves the microphone silent).
    ///
    /// Why it cannot wait for the drop: Android 16 stops a MediaProjection itself when the
    /// call it was started in ends (`STOP_REASON_CALL_END`), and when the app's own stop
    /// came half a second after that, SystemUI left a "Stop sharing screen?" dialog on the
    /// screen with nothing being shared (seen on every hang-up of a group call while
    /// sharing: the hang-up seals and posts its terminals to every member before the call
    /// is dropped). Stopped first, the system has no share to ask about.
    pub(crate) fn end_capture(&self) {
        let guard = &self._capture;
        if !guard.ended.swap(true, Relaxed) {
            (guard.stop)(guard.take());
        }
    }

    /// For tests that build calls: ending them stops nothing of the process's.
    #[cfg(test)]
    pub(crate) fn inert() -> CallMedia {
        CallMedia::with_stop(|_| {})
    }

    /// For tests that watch what a call's end stops.
    #[cfg(test)]
    pub(crate) fn stopping_with(stop: fn(Capturing)) -> CallMedia {
        CallMedia::with_stop(stop)
    }

    /// A group call's: over the microphone mute it has held since before it was installed
    /// (its start's, or its won claim's: `group_join::starting_mute`), so a mute pressed or
    /// a hold taken meanwhile is what its engine reads; everything else off.
    pub(crate) fn over_mute(mute: Mute) -> CallMedia {
        CallMedia::with_stop_over(Some(mute), stop_platform_capture)
    }

    /// [`CallMedia::over_mute`] for tests that build calls: ending them stops nothing.
    #[cfg(test)]
    pub(crate) fn inert_over_mute(mute: Mute) -> CallMedia {
        CallMedia::with_stop_over(Some(mute), |_| {})
    }

    fn with_stop(stop: fn(Capturing)) -> CallMedia {
        CallMedia::with_stop_over(None, stop)
    }

    fn with_stop_over(mute: Option<Mute>, stop: fn(Capturing)) -> CallMedia {
        let others = GUARDS.fetch_add(1, Relaxed);
        // (Tests make many side by side; a running app makes one per call.)
        if others > 0 && !cfg!(test) {
            crate::diag!(
                "[call] a new call's media switches were made while {others} older call(s)'                  still exist — the older one's end could stop this call's capture"
            );
        }
        // Outbound video adapts to the link always: `video_adaptive` is left at its
        // default (on) and there is no user switch for it.
        let toggles = match &mute {
            Some(mute) => MediaToggles {
                muted: mute.engine_flag(),
                ..MediaToggles::default()
            },
            None => MediaToggles::default(),
        };
        CallMedia {
            mute: mute.unwrap_or_else(|| Mute::new(toggles.muted.clone())),
            _capture: Arc::new(CaptureGuard {
                toggles: toggles.clone(),
                stop,
                ended: AtomicBool::new(false),
            }),
            toggles,
        }
    }

    /// The toggles for a media session that resumes this call: the very same mute,
    /// camera, screen and share-audio flags — set before that session reads a single frame,
    /// and still these flags if a button is pressed while it comes up — and a fresh capture
    /// request, which is the new session's encoder's to make.
    ///
    /// Only the toggles: what holds the call's capture stays where the call is (see
    /// `state::Resuming`), so nothing outside the session's state ever holds the last of
    /// it.
    pub(crate) fn resumed_toggles(&self) -> MediaToggles {
        MediaToggles {
            screen_width: MediaToggles::default().screen_width,
            ..self.toggles.clone()
        }
    }

    /// This call's switches with the resumed session's toggles (from
    /// [`CallMedia::resumed_toggles`]): the session that is running is the one they describe.
    pub(crate) fn with_toggles(self, toggles: MediaToggles) -> CallMedia {
        CallMedia { toggles, ..self }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    thread_local! {
        static STOPPED: RefCell<Vec<Capturing>> = const { RefCell::new(Vec::new()) };
    }

    fn record(was: Capturing) {
        STOPPED.with(|s| s.borrow_mut().push(was));
    }

    fn stopped() -> Vec<Capturing> {
        STOPPED.with(|s| s.borrow_mut().drain(..).collect())
    }

    #[test]
    fn a_resumed_session_starts_with_the_users_switches() {
        // Muted, sharing the screen with its audio, camera on — then the network drops.
        let call = CallMedia::with_stop(record);
        call.mute.set_user(true);
        call.toggles.camera_on.store(true, Relaxed);
        call.toggles.screen_on.store(true, Relaxed);
        call.toggles.screen_audio_on.store(true, Relaxed);
        call.toggles.screen_width.store(960, Relaxed);
        let held_for_the_resume = call.clone();
        drop(call);

        let session = held_for_the_resume.resumed_toggles();
        // Before the resumed session has run at all: the microphone is muted.
        assert!(session.muted.load(Relaxed), "came back unmuted");
        assert!(session.camera_on.load(Relaxed));
        assert!(session.screen_on.load(Relaxed));
        assert!(session.screen_audio_on.load(Relaxed));
        // The capture request is the new encoder's to make.
        assert_ne!(session.screen_width.load(Relaxed), 960);
        let resumed = held_for_the_resume.with_toggles(session);
        assert!(resumed.mute.user());
        // And a new call starts with everything off.
        let fresh = CallMedia::with_stop(record);
        assert!(!fresh.toggles.muted.load(Relaxed) && !fresh.toggles.screen_on.load(Relaxed));
        drop((fresh, resumed));
        stopped();
    }

    #[test]
    fn a_mute_pressed_while_the_resume_comes_up_reaches_the_session_running() {
        // The resumed session is handed its toggles and starts; the call's switches wait
        // where the call is. Mute pressed now, through them, is what that session reads.
        let call = CallMedia::with_stop(record);
        let session = call.resumed_toggles();
        call.mute.set_user(true);
        assert!(session.muted.load(Relaxed));
        let resumed = call.with_toggles(session);
        resumed.mute.set_user(false);
        assert!(!resumed.toggles.muted.load(Relaxed));
        drop(resumed);
        stopped();
    }

    #[test]
    fn a_cellular_call_ending_does_not_unmute_the_user() {
        let call = CallMedia::with_stop(record);
        call.mute.set_user(true);
        call.mute.set_held(true);
        call.mute.set_held(false);
        assert!(
            call.toggles.muted.load(Relaxed),
            "unmuted by the hold ending"
        );
        // Unmuting during the hold does not open the microphone while it is held.
        call.mute.set_held(true);
        call.mute.set_user(false);
        assert!(call.toggles.muted.load(Relaxed));
        assert!(!call.mute.user());
        call.mute.set_held(false);
        assert!(!call.toggles.muted.load(Relaxed));
        drop(call);
        stopped();
    }

    #[test]
    fn the_capture_ends_with_the_call_and_not_with_a_session() {
        let call = CallMedia::with_stop(record);
        call.toggles.camera_on.store(true, Relaxed);
        call.toggles.screen_on.store(true, Relaxed);
        // The session drops: the call's switches go into the pending reconnect.
        let pending = call.clone();
        drop(call);
        assert!(
            stopped().is_empty(),
            "stopped while the call was being resumed"
        );
        // The resume comes up: the new session holds them.
        let session = pending.resumed_toggles();
        let resumed = pending.with_toggles(session);
        assert!(stopped().is_empty());
        // The call ends (any way at all): everything that was on is stopped, once, and
        // the switches are left off and the microphone silent.
        let toggles = resumed.toggles.clone();
        drop(resumed);
        assert_eq!(
            stopped(),
            vec![Capturing {
                camera: true,
                screen: true,
                screen_audio: false
            }]
        );
        assert!(!toggles.camera_on.load(Relaxed) && !toggles.screen_on.load(Relaxed));
        assert!(toggles.muted.load(Relaxed));
    }

    #[test]
    fn a_resume_that_never_comes_up_ends_the_capture_at_once() {
        // Sharing, the leg drops, and the resume is abandoned — while waiting for it (the
        // window), while joining it (the window, or a failed join). Each time the capture
        // stops *at the give-up itself*: the switches are held by the session's state and
        // nowhere else, and a resuming session is handed toggles, which hold nothing.
        // (They used to be cloned into the owner's resume task too, and held across a relay
        // post with no timeout: after "call ended", the camera and the projection ran on.)
        use crate::call::system::tests::a_call;
        use crate::{begin_resume, give_up_reconnect, give_up_resume, PendingReconnect, Session};
        for how in ["waiting, window", "joining, window", "joining, join failed"] {
            let mut s = Session::default();
            let mut call = a_call("ring", "old-room");
            call.media = CallMedia::with_stop(record);
            call.media.toggles.screen_on.store(true, Relaxed);
            call.media.toggles.screen_audio_on.store(true, Relaxed);
            s.reconnect = Some(PendingReconnect::of(&call));
            drop(call);
            let mut session = None;
            if how.starts_with("joining") {
                let rc = s.reconnect.take().unwrap();
                session = Some(begin_resume(&mut s, rc, "new-room"));
            }
            assert!(stopped().is_empty(), "{how}: stopped before the give-up");
            if how.ends_with("join failed") {
                assert!(give_up_resume(&mut s, "new-room", 0).is_some());
            } else {
                assert!(give_up_reconnect(&mut s, "old-room", 0));
            }
            let want = Capturing {
                camera: false,
                screen: true,
                screen_audio: true,
            };
            assert_eq!(stopped(), vec![want], "{how}");
            // A session that came up meanwhile is left reading switches that are off.
            if let Some(session) = session {
                assert!(!session.screen_on.load(Relaxed) && session.muted.load(Relaxed));
            }
        }
    }
}
