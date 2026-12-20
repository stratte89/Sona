//! Which audio a screen share carries: the commands behind the "share system audio"
//! switch and the list of apps to share sound from instead.
//!
//! The decisions live in [`media_shell::appaudio`]; these are the webview's way in.

use crate::*;

/// Toggle system-audio alongside an active screen share. No-ops (returns an error the
/// UI shows) when this platform has no loopback/monitor source.
#[tauri::command]
pub async fn call_set_screen_audio(
    state: tauri::State<'_, AppState>,
    on: bool,
) -> Result<(), String> {
    let s = state.inner.lock().await;
    // Under the session lock to the end: the same one a lost share takes to switch its
    // sound off (`capture::lose_capture`).
    switch_screen_audio(super::group_share::share_switches(&s)?, on)
}

/// What the "share system audio" switch does to a call.
///
/// The machine's sound rides a screen share; on its own it is not a thing — the rule
/// `call_set_share_apps` already kept, and the page's own order (share on, *then* its
/// sound) obeys. Only the page enforced it here, and the page can be overtaken: a share
/// lost between the two steps (the chosen window gone, the capture failing at once)
/// switched the sound off first and this switched it back on after, sending the
/// machine's sound with no share on screen and the share button showing off. Asked
/// first, before anything that talks to a sound server.
fn switch_screen_audio(media: &crate::call::switches::CallMedia, on: bool) -> Result<(), String> {
    if on
        && !media
            .toggles
            .screen_on
            .load(std::sync::atomic::Ordering::Relaxed)
    {
        return Err("Start sharing your screen first".into());
    }
    if on && !media_shell::screen_audio_available() {
        return Err("system audio capture is not available on this platform".into());
    }
    // Desktop: the audio track follows the selection as a whole — system audio, or
    // whichever applications are ticked — so switching system audio off with an
    // application ticked keeps the track up and changes what is on it.
    #[cfg(not(target_os = "android"))]
    {
        let _ = media;
        media_shell::appaudio::set_system(on);
    }
    #[cfg(target_os = "android")]
    {
        media
            .toggles
            .screen_audio_on
            .store(on, std::sync::atomic::Ordering::Relaxed);
        android_media::set_screen_audio_capture(on);
    }
    Ok(())
}

/// The applications whose audio can be shared on their own, and which are ticked.
///
/// Meaningful while "share system audio" is off: then the share carries exactly the
/// ticked applications and nothing else. `supported: false` comes with the reason, for
/// the UI to show in place of the list.
#[tauri::command]
pub async fn call_share_apps() -> Result<media_shell::ShareApps, String> {
    #[cfg(target_os = "android")]
    {
        Ok(media_shell::ShareApps {
            supported: false,
            reason: Some("Sharing a single app's audio is not available on Android.".into()),
            apps: Vec::new(),
        })
    }
    // Asking the sound server is a blocking exchange with a timeout on it.
    #[cfg(not(target_os = "android"))]
    eng()
        .spawn_blocking(media_shell::appaudio::list)
        .await
        .map_err(|e| e.to_string())
}

/// Tick exactly these applications. Takes effect at once, mid-share included: a newly
/// ticked application is being sent within a frame or two of this returning.
#[tauri::command]
pub async fn call_set_share_apps(
    state: tauri::State<'_, AppState>,
    ids: Vec<String>,
) -> Result<media_shell::ShareApps, String> {
    {
        let s = state.inner.lock().await;
        // An app's sound rides a screen share; on its own it is not a thing, and a
        // tick must not be able to start sending audio with no share on screen.
        if !super::group_share::share_switches(&s)?
            .toggles
            .screen_on
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            return Err("Start sharing your screen first".into());
        }
    }
    #[cfg(target_os = "android")]
    {
        let _ = ids;
        Err("Sharing a single app's audio is not available on Android.".into())
    }
    #[cfg(not(target_os = "android"))]
    eng()
        .spawn_blocking(move || media_shell::appaudio::set_apps(ids))
        .await
        .map_err(|e| e.to_string())?
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::Ordering::Relaxed;

    /// The page starts a share and then switches its sound on; the share is lost in
    /// between. The sound must not come on after it.
    #[test]
    fn sound_switched_on_after_the_share_was_lost_is_refused() {
        let media = crate::call::switches::CallMedia::new();
        crate::call::capture::switch_screen(&media, true);
        // Lost: what `lose_capture` does to the switches.
        crate::call::capture::switch_screen(&media, false);
        assert!(switch_screen_audio(&media, true).is_err());
        assert!(
            !media.toggles.screen_audio_on.load(Relaxed) && !media.toggles.screen_on.load(Relaxed),
            "nothing is sent"
        );
    }
}
