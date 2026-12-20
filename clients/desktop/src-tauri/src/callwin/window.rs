//! The windows themselves (desktop): opening, focusing and closing the pop-out, where it
//! goes, what its webview may do, its window events, system fullscreen, and the watchdog
//! that closes whatever a call left behind.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Duration;

use tauri::Manager;

use super::now_ms;
use super::plan::{self, Act, Input, Out, Plan, Saved, Screen};

/// If the pop-out's page has not asked to be shown by then, it is shown anyway: a window
/// that never appeared would leave the call nowhere the user can see it.
const SHOW_FALLBACK: Duration = Duration::from_millis(1500);
/// How often the watchdog looks.
const WATCH_EVERY: Duration = Duration::from_secs(1);
/// Looks in a row that found no call before what it left behind is closed: a call that
/// ends and another that starts in the same second never close a window under it.
const WATCH_MISSES: u32 = 2;
/// Where the pop-out's place is kept between runs, in the app's data directory. Not
/// secret: a rectangle and a flag.
const SAVED_FILE: &str = "call-window.json";

fn plan() -> MutexGuard<'static, Plan> {
    static PLAN: OnceLock<Mutex<Plan>> = OnceLock::new();
    PLAN.get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

/// Windows we put into system fullscreen, and whether they have been seen in it since —
/// what tells the window manager taking one out (a key of its own, a workspace switch)
/// from the moment before it has put it in.
fn full() -> MutexGuard<'static, HashMap<String, bool>> {
    static FULL: OnceLock<Mutex<HashMap<String, bool>>> = OnceLock::new();
    FULL.get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

/// Where the pop-out last was (`None` until it has been somewhere), loaded once.
fn saved() -> MutexGuard<'static, (bool, Option<Saved>)> {
    static SAVED: OnceLock<Mutex<(bool, Option<Saved>)>> = OnceLock::new();
    SAVED
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

fn app() -> Option<tauri::AppHandle> {
    crate::eng().ui_handle()
}

/// Feed the plan and carry out what it answers.
pub(super) fn input(input: Input) {
    let acts = super::step(&mut plan(), input).unwrap_or_default();
    if let Some(app) = app() {
        let _ = run(&app, acts);
    }
}

/// [`input`] later, off the caller's stack: for a webview's own signal handlers, which
/// must not destroy that webview from inside themselves.
fn input_soon(i: Input) {
    crate::eng().spawn(async move { input(i) });
}

/// The pop-out button: like [`input`], with the refusal said to the page.
pub(super) fn pop_out(app: &tauri::AppHandle, input: Input) -> Result<(), String> {
    let acts = super::step(&mut plan(), input).map_err(|e| e.to_string())?;
    run(app, acts)
}

pub(super) fn snapshot() -> (String, Option<Out>) {
    let p = plan();
    (p.owner(), p.out().cloned())
}

fn run(app: &tauri::AppHandle, acts: Vec<Act>) -> Result<(), String> {
    for act in acts {
        match act {
            Act::Owner(label) => give_stage(&label),
            Act::Open { label, title } => {
                if let Err(e) = open(app, &label, &title) {
                    crate::diag!("[callwin] the call's window could not be opened: {e}");
                    // It never came: the call stays in the main window.
                    let gen = plan::out_gen(&label).unwrap_or(0);
                    let back = super::step(&mut plan(), Input::Crashed { gen }).unwrap_or_default();
                    let _ = run(app, back);
                    return Err("The call's window could not be opened".into());
                }
            }
            Act::Focus(label) => {
                if let Some(w) = app.get_webview_window(&label) {
                    let _ = w.show();
                    let _ = w.unminimize();
                    let _ = w.set_focus();
                }
            }
            Act::Close(label) => {
                full().remove(&label);
                if let Some(w) = app.get_webview_window(&label) {
                    let _ = w.destroy();
                }
            }
            Act::Tell { at, ended, pick } => {
                crate::eng().emit(
                    "call_window",
                    serde_json::json!({ "at": at, "ended": ended, "pick": pick }),
                );
            }
            Act::RaiseMain => show_main(app),
        }
    }
    watch();
    Ok(())
}

/// The stage is the window `label`'s now. The channel the other one bound is let go —
/// nothing more is sent into it — and the display path forgets what that page owed it;
/// the new owner's page binds its own channel when it is ready (until then frames are
/// decoded as always and simply not displayed anywhere).
fn give_stage(label: &str) {
    // Whose the frames are was settled with the plan's step (`super::step`), under its
    // lock: two hand-overs carried out on two threads leave the plan's last word.
    let _ = label;
    if let Ok(mut ch) = crate::eng().media_ui.lock() {
        *ch = None;
    }
    crate::media_shell::frames::reset();
}

/// The main window up and in front: the tray's "Open Sona", a second launch, and the call
/// coming back from its own window.
pub(crate) fn show_main(app: &tauri::AppHandle) {
    if let Some(w) = app.get_webview_window(plan::MAIN) {
        let _ = w.show();
        let _ = w.unminimize();
        let _ = w.set_focus();
    }
}

// ── The pop-out ────────────────────────────────────────────────────────────────────────

fn open(app: &tauri::AppHandle, label: &str, title: &str) -> tauri::Result<()> {
    let place = placement(app);
    let w =
        tauri::WebviewWindowBuilder::new(app, label, tauri::WebviewUrl::App("index.html".into()))
            .title(title)
            .inner_size(plan::DEFAULT_SIZE.0, plan::DEFAULT_SIZE.1)
            .min_inner_size(plan::MIN_SIZE.0, plan::MIN_SIZE.1)
            .resizable(true)
            // Same as the main window: a screen capture of this one shows nothing of the call.
            .content_protected(true)
            // Shown once its page has laid the call out (`ready`): never a half-built page.
            .visible(false)
            .background_color(tauri::window::Color(0, 0, 0, 255))
            // Nothing is dropped onto a call.
            .disable_drag_drop_handler()
            .build()?;
    if let Some(p) = place {
        let _ = w.set_size(tauri::PhysicalSize::new(p.rect.w, p.rect.h));
        let _ = w.set_position(tauri::PhysicalPosition::new(p.rect.x, p.rect.y));
        if p.maximized {
            let _ = w.maximize();
        }
        let mut s = saved();
        s.1 = Some(p);
    }
    harden(&w);
    let label = label.to_string();
    crate::eng().spawn(async move {
        tokio::time::sleep(SHOW_FALLBACK).await;
        // Not if the call is over (or back) meanwhile: that window is closing, not showing.
        if !is_current(&label) {
            return;
        }
        if let Some(w) = self::app().and_then(|a| a.get_webview_window(&label)) {
            if !w.is_visible().unwrap_or(true) {
                crate::diag!("[callwin] its page did not say it was ready: shown anyway");
                let _ = w.show();
                let _ = w.set_focus();
            }
        }
    });
    Ok(())
}

pub(super) fn ready(label: &str) {
    if !is_current(label) {
        return;
    }
    if let Some(w) = app().and_then(|a| a.get_webview_window(label)) {
        if !w.is_visible().unwrap_or(true) {
            let _ = w.show();
            let _ = w.set_focus();
        }
    }
}

/// Is `label` the pop-out the plan has now (not one of an earlier call, nor one given up)?
fn is_current(label: &str) -> bool {
    plan().out().is_some_and(|o| o.label() == label)
}

/// Where the pop-out opens: where it last was, on a screen that still exists, else
/// centred on the main window's screen.
fn placement(app: &tauri::AppHandle) -> Option<Saved> {
    let main = app.get_webview_window(plan::MAIN)?;
    let monitors = main.available_monitors().ok()?;
    let screens: Vec<Screen> = monitors
        .iter()
        .map(|m| {
            let a = m.work_area();
            Screen {
                area: plan::Rect {
                    x: a.position.x,
                    y: a.position.y,
                    w: a.size.width,
                    h: a.size.height,
                },
                scale: m.scale_factor(),
            }
        })
        .collect();
    let here = main.current_monitor().ok().flatten();
    let anchor = here.and_then(|h| {
        monitors
            .iter()
            .position(|m| m.position() == h.position() && m.size() == h.size())
    });
    let remembered = {
        let mut s = saved();
        if !s.0 {
            s.0 = true;
            s.1 = load_saved(app);
        }
        s.1
    };
    // The main window's frame, for a first pop-out to open beside rather than over it — not
    // when it is out of sight (in the tray, minimised): there is nothing to keep in view.
    let shown = main.is_visible().unwrap_or(false) && !main.is_minimized().unwrap_or(false);
    let frame = match (shown, main.outer_position(), main.outer_size()) {
        (true, Ok(p), Ok(s)) if s.width > 0 && s.height > 0 => Some(plan::Rect {
            x: p.x,
            y: p.y,
            w: s.width,
            h: s.height,
        }),
        _ => None,
    };
    plan::place(remembered, &screens, anchor, frame)
}

fn saved_path(app: &tauri::AppHandle) -> Option<std::path::PathBuf> {
    app.path().app_data_dir().ok().map(|d| d.join(SAVED_FILE))
}

fn load_saved(app: &tauri::AppHandle) -> Option<Saved> {
    let bytes = std::fs::read(saved_path(app)?).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn store_saved(app: &tauri::AppHandle) {
    let Some(s) = saved().1 else { return };
    if let (Some(path), Ok(json)) = (saved_path(app), serde_json::to_vec(&s)) {
        let _ = std::fs::write(path, json);
    }
}

/// Where the pop-out is now, as the place to open the next one — not while it is
/// fullscreen or minimised (that is not where it lives), and only the flag while it is
/// maximised (the rectangle is the one it goes back to).
fn remember(window: &tauri::Window) {
    if full().contains_key(window.label())
        || shown_fullscreen(window)
        || window.is_minimized().unwrap_or(false)
        || !window.is_visible().unwrap_or(false)
    {
        return;
    }
    let maximized = window.is_maximized().unwrap_or(false);
    let mut s = saved();
    if maximized {
        if let Some(prev) = s.1.as_mut() {
            prev.maximized = true;
        }
        return;
    }
    if let (Ok(pos), Ok(size)) = (window.outer_position(), window.inner_size()) {
        s.1 = Some(Saved {
            rect: plan::Rect {
                x: pos.x,
                y: pos.y,
                w: size.width,
                h: size.height,
            },
            maximized: false,
        });
    }
}

/// What the pop-out's webview may do beyond showing its page: nothing. It asks for no
/// microphone or camera (capture belongs to the app, not to a page), so every permission
/// request is refused — on Windows explicitly, so WebView2 never puts its own prompt up —
/// and a web process that dies takes the call back to the main window instead of leaving
/// a blank one.
fn harden(w: &tauri::WebviewWindow) {
    let gen = plan::out_gen(w.label()).unwrap_or(0);
    #[cfg(target_os = "linux")]
    let _ = w.with_webview(move |pw| {
        use webkit2gtk::{PermissionRequestExt as _, WebViewExt as _};
        let wv = pw.inner();
        wv.connect_permission_request(|_, request| {
            request.deny();
            true
        });
        wv.connect_web_process_terminated(move |_, reason| {
            crate::diag!("[callwin] the call window's web process ended ({reason:?})");
            input_soon(Input::Crashed { gen });
        });
    });
    #[cfg(target_os = "windows")]
    let _ = w.with_webview(move |pw| {
        use webview2_com::Microsoft::Web::WebView2::Win32::COREWEBVIEW2_PERMISSION_STATE_DENY;
        use webview2_com::{PermissionRequestedEventHandler, ProcessFailedEventHandler};
        unsafe {
            let Ok(webview) = pw.controller().CoreWebView2() else {
                return;
            };
            let mut token = 0i64;
            let _ = webview.add_PermissionRequested(
                &PermissionRequestedEventHandler::create(Box::new(|_, args| {
                    if let Some(args) = args {
                        args.SetState(COREWEBVIEW2_PERMISSION_STATE_DENY)?;
                    }
                    Ok(())
                })),
                &mut token,
            );
            let _ = webview.add_ProcessFailed(
                &ProcessFailedEventHandler::create(Box::new(move |_, args| {
                    use webview2_com::Microsoft::Web::WebView2::Win32::{
                        COREWEBVIEW2_PROCESS_FAILED_KIND,
                        COREWEBVIEW2_PROCESS_FAILED_KIND_BROWSER_PROCESS_EXITED,
                        COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_EXITED,
                    };
                    let mut kind = COREWEBVIEW2_PROCESS_FAILED_KIND::default();
                    if let Some(args) = args {
                        args.ProcessFailedKind(&mut kind)?;
                    }
                    // The page is gone only when its renderer (or the browser) is: a GPU
                    // process reset or an unresponsive page recovers by itself.
                    if kind == COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_EXITED
                        || kind == COREWEBVIEW2_PROCESS_FAILED_KIND_BROWSER_PROCESS_EXITED
                    {
                        crate::diag!("[callwin] the call window's web process failed");
                        input_soon(Input::Crashed { gen });
                    }
                    Ok(())
                })),
                &mut token,
            );
        }
    });
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    let _ = (w, gen);
}

// ── Window events ──────────────────────────────────────────────────────────────────────

/// Called first for every window event. `true`: the event was a pop-out's and is fully
/// handled here — the main window's own handling (hide to the tray on close, the app's
/// focus, file drops) is not for it.
pub(crate) fn on_window_event(window: &tauri::Window, event: &tauri::WindowEvent) -> bool {
    use tauri::WindowEvent as E;
    let label = window.label();
    if label == plan::MAIN {
        match event {
            // Hidden to the tray: never left fullscreen with no way out of it, and the
            // page told it is not fullscreen any more.
            E::CloseRequested { .. } => leave_fullscreen(window),
            E::Resized(_) => fullscreen_check(window),
            _ => {}
        }
        return false;
    }
    let Some(gen) = plan::out_gen(label) else {
        return false;
    };
    match event {
        E::Moved(_) => remember(window),
        E::Resized(_) => {
            fullscreen_check(window);
            remember(window);
        }
        E::Destroyed => {
            full().remove(label);
            store_saved(window.app_handle());
            input(Input::Closed { gen });
            // The app's own focus follows the main window. Leaving a pop-out that had it
            // starts the idle countdown again from now, as switching away from the app
            // would — not from whenever the main window last lost it.
            let main_focused = window
                .app_handle()
                .get_webview_window(plan::MAIN)
                .and_then(|m| m.is_focused().ok())
                .unwrap_or(false);
            if !main_focused {
                crate::eng().set_focused(false);
            }
        }
        // Its close box, Alt-F4, the window manager: the window goes (nothing prevents
        // it), and `Destroyed` brings the call back to the main window.
        _ => {}
    }
    true
}

// ── System fullscreen ──────────────────────────────────────────────────────────────────

/// Fullscreen on or off for a page that asked. Off only undoes a fullscreen a page asked
/// for: one the user gave the window themselves (the window manager's own key) is theirs.
pub(super) fn set_fullscreen(window: &tauri::Window, on: bool) {
    let label = window.label().to_string();
    let ours = {
        let mut f = full();
        if on {
            f.entry(label).or_insert(false);
            true
        } else {
            f.remove(&label).is_some()
        }
    };
    if ours {
        let _ = window.set_fullscreen(on);
    }
    if on {
        watch();
    }
}

fn leave_fullscreen(window: &tauri::Window) {
    if full().remove(window.label()).is_none() {
        return;
    }
    let _ = window.set_fullscreen(false);
    tell_not_full(window.label());
}

fn tell_not_full(label: &str) {
    crate::eng().emit(
        "call_fullscreen",
        serde_json::json!({ "label": label, "on": false }),
    );
}

/// A window we put into fullscreen that the window manager has taken out of it (its own
/// key, a workspace switch): its page is told, so the stage does not go on covering a
/// window that is not fullscreen any more. Looked at on every resize and by the watchdog
/// every second: the resize alone is not enough — on X11 the window's own resize is
/// reported before its fullscreen state is, so the first one sees "not yet".
fn fullscreen_check(window: &tauri::Window) {
    observe_fullscreen(window.label(), shown_fullscreen(window));
}

/// The window is fullscreen now, whoever put it there. Main thread only.
fn shown_fullscreen(window: &tauri::Window) -> bool {
    #[cfg(target_os = "linux")]
    let now = gtk_fullscreen(window.gtk_window());
    #[cfg(not(target_os = "linux"))]
    let now = window.is_fullscreen().ok();
    now.unwrap_or(false)
}

/// The watchdog's look at every window we put into fullscreen (on the main thread: GTK
/// is asked there only).
fn poll_fullscreen() {
    let labels: Vec<String> = full().keys().cloned().collect();
    let Some(app) = app() else { return };
    for label in labels {
        match app.get_webview_window(&label) {
            Some(w) => {
                let win = w.clone();
                let _ = w.run_on_main_thread(move || {
                    #[cfg(target_os = "linux")]
                    let now = gtk_fullscreen(win.gtk_window());
                    #[cfg(not(target_os = "linux"))]
                    let now = win.is_fullscreen().ok();
                    observe_fullscreen(win.label(), now.unwrap_or(false));
                });
            }
            None => {
                full().remove(&label);
            }
        }
    }
}

/// Is the window fullscreen as the window manager has it? tao's own answer on Linux is
/// only what the app last asked for. Main thread only.
#[cfg(target_os = "linux")]
fn gtk_fullscreen(gw: tauri::Result<gtk::ApplicationWindow>) -> Option<bool> {
    use gtk::prelude::WidgetExt as _;
    let gdk = gw.ok()?.window()?;
    Some(gdk.state().contains(gtk::gdk::WindowState::FULLSCREEN))
}

fn observe_fullscreen(label: &str, now: bool) {
    let left = {
        let mut f = full();
        match f.get_mut(label) {
            Some(seen) if now => {
                *seen = true;
                false
            }
            Some(seen) if *seen => {
                f.remove(label);
                true
            }
            _ => false,
        }
    };
    if left {
        tell_not_full(label);
    }
}

/// The call is over: every window out of fullscreen and the pop-out closed.
pub(super) fn call_over() {
    leave_every_fullscreen();
    input(Input::CallOver);
}

/// [`call_over`] as a page says it (a synchronous command, run inside that page's own
/// request): every window out of fullscreen at once, in the order the page asked, but the
/// pop-out closed only after the command has returned — the page asking may be the
/// pop-out's own, and a webview must not be destroyed from inside its own request handler
/// (WebView2 closing its controller there).
pub(super) fn call_over_said() {
    leave_every_fullscreen();
    input_soon(Input::CallOver);
}

fn leave_every_fullscreen() {
    let labels: Vec<String> = full().drain().map(|(l, _)| l).collect();
    if let Some(app) = app() {
        for label in labels {
            if let Some(w) = app.get_webview_window(&label) {
                let _ = w.set_fullscreen(false);
            }
            tell_not_full(&label);
        }
    }
}

// ── The watchdog ───────────────────────────────────────────────────────────────────────

/// While there is a pop-out or a fullscreen window, look every second whether a call is
/// still there (and the vault still open) and close what is left when it is not — the
/// pages say so too, but a page can be wedged, crashed or in the middle of reloading. It
/// also gives up on a pop-out whose page never started.
fn watch() {
    static RUNNING: AtomicBool = AtomicBool::new(false);
    if !needs_watching() || RUNNING.swap(true, Relaxed) {
        return;
    }
    crate::eng().spawn(async move {
        let mut misses = 0;
        loop {
            tokio::time::sleep(WATCH_EVERY).await;
            if !needs_watching() {
                break;
            }
            poll_fullscreen();
            input(Input::Tick { now_ms: now_ms() });
            // Busy (an unlock's relay steps, a long command): ask again next time.
            let Ok(s) = crate::eng().session.try_lock() else {
                continue;
            };
            // Any state of a call (joining, answering, reconnecting…) counts: only none at all
            // closes what a call left.
            let live = s.account.is_some() && !crate::call_slot_free(&s);
            drop(s);
            misses = if live { 0 } else { misses + 1 };
            if misses >= WATCH_MISSES {
                crate::diag!("[callwin] no call any more: closing what it left");
                call_over();
                misses = 0;
            }
        }
        RUNNING.store(false, Relaxed);
        // Something to watch again may have come in the moment this stopped.
        watch();
    });
}

fn needs_watching() -> bool {
    let out = plan().out().is_some();
    out || !full().is_empty()
}
