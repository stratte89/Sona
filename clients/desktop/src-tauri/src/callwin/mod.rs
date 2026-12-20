//! The call in a window of its own, and a stage's fullscreen that is the screen's.
//!
//! Two things the call screen asks of the windows themselves rather than of its page:
//!
//! - **Pop-out.** The call's stage — tiles, controls, menus — moves into a second window
//!   (`call-<n>`) that loads the same page in its call-only mode, while the main window goes
//!   back to being the chat. Which window shows the call is decided in [`plan`]; this file
//!   carries the decisions out. The call itself never moves: capture, the engine and the
//!   frame path stay where they are, and only the frame channel is handed to the window
//!   that now shows the stage. Exactly one window owns it ([`shows_call`]); frames, rooms
//!   and acknowledgements from the other are ignored.
//! - **Fullscreen.** A stage expanded to fullscreen puts its window into the system's own
//!   fullscreen (no title bar, no panel), and every way out — the page leaving it, the
//!   window hidden to the tray, the call over — takes the window out of it again.
//!
//! Desktop only; on Android the commands answer without doing anything and the main
//! window is the stage's only home.

pub(crate) mod plan;
#[cfg(test)]
mod tests;
#[cfg(desktop)]
mod window;

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use serde::Serialize;

#[cfg(desktop)]
pub(crate) use window::{on_window_event, show_main};

/// The pop-out generation that shows the stage now, 0 for the main window. Read on every
/// frame acknowledgement, so it is an atomic rather than behind the plan's lock.
static OWNER: AtomicU64 = AtomicU64::new(0);

/// One step of the plan, with [`OWNER`] made to say the plan's owner before the plan's lock
/// (held by the caller through `plan`) is let go: two hand-overs on two threads (a pop-out,
/// and the main page's "the call is over" at the same moment) can never leave the frame
/// channel's owner and the plan disagreeing — which would show no video anywhere.
pub(crate) fn step(
    plan: &mut plan::Plan,
    input: plan::Input,
) -> Result<Vec<plan::Act>, &'static str> {
    let acts = plan.step(input);
    OWNER.store(plan::out_gen(&plan.owner()).unwrap_or(0), Relaxed);
    acts
}

/// May the page in this webview bind the frame channel, say how much room its tiles have
/// and acknowledge frames? Only the one showing the call's stage.
pub(crate) fn shows_call(label: &str) -> bool {
    match OWNER.load(Relaxed) {
        0 => label == plan::MAIN,
        gen => plan::out_gen(label) == Some(gen),
    }
}

/// The page in `label` has bound the frame channel.
pub(crate) fn bound(label: &str) {
    #[cfg(desktop)]
    window::input(plan::Input::Bound {
        label: label.to_string(),
    });
    #[cfg(not(desktop))]
    let _ = label;
}

/// The microphone was muted or unmuted from one of the call's windows: both show it (the
/// main window keeps a mute button while the call is in its own).
pub(crate) fn muted(muted: bool) {
    crate::eng().emit("call_muted", serde_json::json!({ "muted": muted }));
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// What a page needs to know about the call's window when it starts (or comes back).
#[derive(Serialize)]
pub(crate) struct CallWindowView {
    /// The window that shows the call's stage now.
    at: String,
    /// The window this page is in.
    me: String,
    /// When the call's timer started, as the main page had it (unix ms).
    since: Option<f64>,
    /// The tile the stage had when the call moved here.
    pick: Option<String>,
}

/// Open the call in its own window, or bring the one there is to the front. `title` is
/// the name the page shows for the call, `since` when its timer started, `pick` the tile
/// on its stage.
#[tauri::command]
pub async fn call_popout(
    app: tauri::AppHandle,
    state: tauri::State<'_, crate::AppState>,
    title: Option<String>,
    since: Option<f64>,
    pick: Option<String>,
) -> Result<(), String> {
    #[cfg(desktop)]
    {
        let (in_call, generic) = {
            let s = state.inner.lock().await;
            let in_call = s.call.is_some()
                || s.group_call.is_some()
                || s.reconnect.is_some()
                || s.resuming.is_some();
            (in_call, s.prefs.notif_level == "generic")
        };
        let now = now_ms();
        window::pop_out(
            &app,
            plan::Input::PopOut {
                in_call,
                title: plan::window_title(title.as_deref(), generic),
                since_ms: plan::clean_since(since, now),
                pick: plan::clean_pick(pick),
                now_ms: now,
            },
        )
    }
    #[cfg(not(desktop))]
    {
        let _ = (app, state, title, since, pick);
        Err("Not available on this device".into())
    }
}

/// Bring the call back into the main window: the pop-out's own button, or the main
/// window's "bring back". Never ends the call.
#[tauri::command]
pub async fn call_popin(webview: tauri::Webview, pick: Option<String>) -> Result<(), String> {
    #[cfg(desktop)]
    window::input(plan::Input::PopIn {
        from: webview.label().to_string(),
        pick: plan::clean_pick(pick),
    });
    #[cfg(not(desktop))]
    let _ = (webview, pick);
    Ok(())
}

/// Where the call is shown, and what the page that now shows it should start from.
#[tauri::command]
pub fn call_window_state(webview: tauri::Webview) -> CallWindowView {
    #[cfg(desktop)]
    {
        let (at, out) = window::snapshot();
        let me = webview.label().to_string();
        let out = out.filter(|o| o.label() == me);
        CallWindowView {
            at,
            me,
            since: out.as_ref().and_then(|o| o.since_ms),
            pick: out.and_then(|o| o.pick),
        }
    }
    #[cfg(not(desktop))]
    CallWindowView {
        at: plan::MAIN.into(),
        me: webview.label().to_string(),
        since: None,
        pick: None,
    }
}

/// The window showing the call says which tile has its stage, so the other one can take
/// over with the same.
#[tauri::command]
pub fn call_window_note(webview: tauri::Webview, pick: Option<String>) {
    #[cfg(desktop)]
    window::input(plan::Input::Note {
        label: webview.label().to_string(),
        pick: plan::clean_pick(pick),
    });
    #[cfg(not(desktop))]
    let _ = (webview, pick);
}

/// The pop-out's page has laid the call out: show its window (it opens hidden, so no
/// half-built page is ever on screen).
#[tauri::command]
pub async fn call_window_ready(webview: tauri::Webview) {
    #[cfg(desktop)]
    window::ready(webview.label());
    #[cfg(not(desktop))]
    let _ = webview;
}

/// Put the calling window into the system's fullscreen, or take it out. Synchronous on
/// purpose: it runs on the main thread in the order the page asked (on, then off at once,
/// must never end fullscreen).
#[tauri::command]
pub fn call_window_fullscreen(window: tauri::Window, on: bool) -> Result<(), String> {
    #[cfg(desktop)]
    {
        window::set_fullscreen(&window, on);
        Ok(())
    }
    #[cfg(not(desktop))]
    {
        let _ = (window, on);
        Ok(())
    }
}

/// The call screen went away (the call ended, was hung up here, or moved to another
/// device): no window stays fullscreen, the pop-out closes, and the main page hears that
/// the call is over even when it was the pop-out that ended it.
#[tauri::command]
pub fn call_window_reset() {
    #[cfg(desktop)]
    window::call_over_said();
}
