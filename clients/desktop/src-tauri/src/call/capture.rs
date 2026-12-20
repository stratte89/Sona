//! Turning a call's own streams on and off: the camera and share buttons, and a capture
//! that stops by itself.
//!
//! A capture can end without anyone pressing anything: the camera cannot be opened (busy in
//! another application, unplugged, refused), the screen capture fails, the shared window is
//! closed. The switch used to stay on regardless — the button lit, the tile saying
//! "starting…" or holding a frozen picture, and on the desktop the engine respawning the
//! failed capture thread at every poll, for as long as the call lasted. Now the switch goes
//! off exactly as the user's own button turns it off ([`switch_camera`], [`switch_screen`]:
//! the share's audio and its chosen applications with it), and the page is told why.

use crate::*;

/// Start/stop the camera track. Capture starts only after this is set (the engine
/// polls the source only while on, and the capture thread releases the device — and
/// the camera LED — shortly after it's turned off). Unlike mute, a track toggle is
/// visible to the relay as a bandwidth change; see the media module's threat notes.
#[tauri::command]
pub async fn call_set_camera(state: tauri::State<'_, AppState>, on: bool) -> Result<(), String> {
    let s = state.inner.lock().await;
    switch_camera(super::group_share::camera_switches(&s)?, on);
    Ok(())
}

/// Start/stop the screen-share track.
///
/// `source` names what to share — `{"kind": "screen"|"window", "id": <platform id>}`
/// from [`screen_sources`]. Absent (and always on Android, where the MediaProjection
/// covers the whole device) means the primary monitor. Set *before* the toggle so the
/// capture thread's first frame is already of the right thing: starting on the primary
/// monitor and switching a frame later would flash whatever is on it to the peer.
#[tauri::command]
pub async fn call_set_screen(
    state: tauri::State<'_, AppState>,
    on: bool,
    source: Option<ScreenSourcePick>,
) -> Result<(), String> {
    let s = state.inner.lock().await;
    // The 1:1 call's switches — or a group call's, with group sharing on.
    let media = super::group_share::share_switches(&s)?;
    // Both ends may share at once. Each direction's Screen track has its own key,
    // sequence, encoder and uplink budget (see `client_core::media`), and the stage
    // shows every stream as a tile the viewer picks from — so whether the peer is
    // sharing has no say in whether we may. (There used to be a refusal here.)
    if on {
        media_shell::set_screen_target(match source {
            Some(p) if p.kind == "screen" => media_shell::ScreenTarget::Screen(p.id),
            Some(p) if p.kind == "window" => media_shell::ScreenTarget::Window(p.id),
            _ => media_shell::ScreenTarget::Primary,
        });
    }
    switch_screen(media, on);
    Ok(())
}

/// What the camera button does to a call's switches.
pub(crate) fn switch_camera(media: &crate::call::switches::CallMedia, on: bool) {
    media
        .toggles
        .camera_on
        .store(on, std::sync::atomic::Ordering::Relaxed);
    #[cfg(target_os = "android")]
    android_media::set_camera_capture(on);
}

/// What the share button does to a call's switches (starting a share also points the
/// capture at its source first; see [`call_set_screen`]).
pub(crate) fn switch_screen(media: &crate::call::switches::CallMedia, on: bool) {
    media
        .toggles
        .screen_on
        .store(on, std::sync::atomic::Ordering::Relaxed);
    // The UI applies its share-system-audio preference via `call_set_screen_audio`
    // right after enabling the share; here only the stop side is owned — sharing
    // system audio without a screen share is not a thing.
    if !on {
        media
            .toggles
            .screen_audio_on
            .store(false, std::sync::atomic::Ordering::Relaxed);
        // And nothing stays ticked for the next share to start sending unasked. (Not from
        // the unit tests: the share's applications are process-wide state another test
        // drives.)
        #[cfg(not(target_os = "android"))]
        if !cfg!(test) {
            media_shell::appaudio::stopped();
        }
    }
    #[cfg(target_os = "android")]
    {
        // Reset the bridge's audio intent with the projection so a stale "wanted"
        // can't attach AudioPlaybackCapture to the next share uninvited.
        if !on {
            android_media::set_screen_audio_capture(false);
        }
        android_media::set_screen_capture(on);
    }
}

/// Which of our own captures stopped by itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Lost {
    Camera,
    Screen,
}

/// A capture of ours stopped by itself, for `reason` (`"failed"`, `"declined"`; `None` for
/// a shared window that was closed, which the page words on its own). Its switch on the
/// call in progress goes off as the user's button would turn it off, and the page is told
/// (`camera_lost` / `share_lost`), so neither claims any longer that it is on.
///
/// Called from capture threads: the session is taken on the engine's runtime.
pub(crate) fn capture_lost(what: Lost, reason: Option<&'static str>) {
    eng().spawn(async move {
        let event = lose_capture(&*eng().session.lock().await, what, reason);
        eng().emit("call", event);
    });
}

/// The switch-off itself, and the event that says so.
fn lose_capture(s: &Session, what: Lost, reason: Option<&str>) -> serde_json::Value {
    // With no call in progress (it ended while the capture was failing) there is no
    // switch left to turn off; the page is told all the same, and finds nothing on.
    if let Some(media) = super::group_share::capture_switches(s) {
        match what {
            Lost::Camera => switch_camera(media, false),
            Lost::Screen => switch_screen(media, false),
        }
    }
    let kind = match what {
        Lost::Camera => "camera_lost",
        Lost::Screen => "share_lost",
    };
    match reason {
        Some(reason) => serde_json::json!({ "kind": kind, "reason": reason }),
        None => serde_json::json!({ "kind": kind }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::call::system::tests::a_call;
    use std::sync::atomic::Ordering::Relaxed;

    #[test]
    fn a_capture_that_stops_by_itself_turns_its_switch_off_and_says_so() {
        let mut s = Session::default();
        let call = a_call("ring", "room");
        let t = call.media.toggles.clone();
        t.camera_on.store(true, Relaxed);
        t.screen_on.store(true, Relaxed);
        t.screen_audio_on.store(true, Relaxed);
        s.call = Some(call);
        // The camera could not be opened: the camera is off, the share untouched.
        let ev = lose_capture(&s, Lost::Camera, Some("failed"));
        assert_eq!(
            ev,
            serde_json::json!({ "kind": "camera_lost", "reason": "failed" })
        );
        assert!(!t.camera_on.load(Relaxed));
        assert!(t.screen_on.load(Relaxed));
        // The screen capture failed: the share is off, and its audio with it — as the
        // share button turns them off.
        let ev = lose_capture(&s, Lost::Screen, Some("failed"));
        assert_eq!(
            ev,
            serde_json::json!({ "kind": "share_lost", "reason": "failed" })
        );
        assert!(!t.screen_on.load(Relaxed) && !t.screen_audio_on.load(Relaxed));
        // The shared window was closed: the event the page has always had.
        t.screen_on.store(true, Relaxed);
        let ev = lose_capture(&s, Lost::Screen, None);
        assert_eq!(ev, serde_json::json!({ "kind": "share_lost" }));
        assert!(!t.screen_on.load(Relaxed));
        // While the call reconnects, the same switches.
        let call = s.call.take().unwrap();
        s.reconnect = Some(PendingReconnect::of(&call));
        t.camera_on.store(true, Relaxed);
        lose_capture(&s, Lost::Camera, Some("failed"));
        assert!(!t.camera_on.load(Relaxed));
        // No call at all: nothing to turn off, and the page told anyway.
        let ev = lose_capture(&Session::default(), Lost::Camera, Some("failed"));
        assert_eq!(ev["kind"], "camera_lost");
    }
}
