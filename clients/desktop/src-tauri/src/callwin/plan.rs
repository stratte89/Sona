//! Which window shows the call, decided without touching a window.
//!
//! A call is shown in the main window unless the user popped it out into a window of its
//! own (`call-<n>`). Everything that moves it — the pop-out button, the pop-out's own
//! "back" button or its close box, its web process dying, the call ending, a lock — is an
//! [`Input`]; what has to happen to the windows and pages is the list of [`Act`]s that
//! [`Plan::step`] answers with. The glue in `super` carries the acts out. Keeping the
//! decisions here is what lets every edge be tested without a display.
//!
//! The invariants:
//! - exactly one window owns the stage at any moment (frames, rooms and acknowledgements
//!   are taken from it alone — [`Act::Owner`] comes first in every list that moves it);
//! - closing the pop-out is never a hang-up: the call goes back to the main window;
//! - a pop-out never outlives its call, a lock, or a page that never started;
//! - a second pop-out request focuses the one there is; a stale window (an earlier
//!   generation) is closed, never adopted.

/// The main window's label (Tauri's default, and the one the capabilities name).
pub(crate) const MAIN: &str = "main";
/// Pop-outs are `call-1`, `call-2`, …: a fresh label each time, so a window still being
/// torn down can never be confused with the next one.
pub(crate) const OUT_PREFIX: &str = "call-";

/// How long a pop-out has to bind the frame channel before it is taken for dead and the
/// call goes back to the main window.
pub(crate) const BIND_DEADLINE_MS: u64 = 15_000;

/// The longest window title taken from the page, in characters.
pub(crate) const TITLE_MAX: usize = 60;
/// The longest stage pick (a tile key) kept for the other window, in bytes.
pub(crate) const PICK_MAX: usize = 128;

pub(crate) fn out_label(gen: u64) -> String {
    format!("{OUT_PREFIX}{gen}")
}

/// The generation of a pop-out's label; `None` for anything else (the main window too).
pub(crate) fn out_gen(label: &str) -> Option<u64> {
    let gen: u64 = label.strip_prefix(OUT_PREFIX)?.parse().ok()?;
    (gen > 0 && out_label(gen) == label).then_some(gen)
}

/// The pop-out, while there is one.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Out {
    pub(crate) gen: u64,
    pub(crate) title: String,
    /// When the call's timer started, as the main page had it (unix ms): the pop-out's
    /// timer goes on from there instead of from zero.
    pub(crate) since_ms: Option<f64>,
    /// The tile that has the stage, as the window showing the call last said.
    pub(crate) pick: Option<String>,
    pub(crate) opened_ms: u64,
    /// The pop-out's page has bound the frame channel.
    pub(crate) bound: bool,
}

impl Out {
    pub(crate) fn label(&self) -> String {
        out_label(self.gen)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Input {
    /// The pop-out button. `in_call`: a call is up that can be shown elsewhere.
    PopOut {
        in_call: bool,
        title: String,
        since_ms: Option<f64>,
        pick: Option<String>,
        now_ms: u64,
    },
    /// "Back to the main window", from the page in window `from`.
    PopIn { from: String, pick: Option<String> },
    /// Window `gen` is gone: its close box, Alt-F4, the window manager, or our own close.
    Closed { gen: u64 },
    /// Window `gen`'s web process died, or its page never started.
    Crashed { gen: u64 },
    /// The page in window `label` bound the frame channel.
    Bound { label: String },
    /// The page in window `label` says which tile has the stage.
    Note { label: String, pick: Option<String> },
    /// The call is over (or the vault locked, which ends it): nothing is left to show.
    CallOver,
    /// Time passes (the watchdog's tick).
    Tick { now_ms: u64 },
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Act {
    /// The stage belongs to this window from now on: frames go to its channel only, and
    /// rooms and acknowledgements count from it only.
    Owner(String),
    Open {
        label: String,
        title: String,
    },
    Focus(String),
    Close(String),
    /// Tell every page where the call is now. `ended`: because the call is over — the
    /// main page closes its call screen instead of taking the stage back.
    Tell {
        at: String,
        ended: bool,
        pick: Option<String>,
    },
    /// Bring the main window up (the call has come back to it).
    RaiseMain,
}

#[derive(Debug, Default)]
pub(crate) struct Plan {
    out: Option<Out>,
    last_gen: u64,
}

impl Plan {
    /// The window that shows the call's stage now.
    pub(crate) fn owner(&self) -> String {
        self.out
            .as_ref()
            .map_or_else(|| MAIN.to_string(), Out::label)
    }

    pub(crate) fn out(&self) -> Option<&Out> {
        self.out.as_ref()
    }

    pub(crate) fn step(&mut self, input: Input) -> Result<Vec<Act>, &'static str> {
        Ok(match input {
            Input::PopOut {
                in_call,
                title,
                since_ms,
                pick,
                now_ms,
            } => {
                if let Some(out) = &self.out {
                    return Ok(vec![Act::Focus(out.label())]);
                }
                if !in_call {
                    return Err("no call to pop out");
                }
                self.last_gen += 1;
                let out = Out {
                    gen: self.last_gen,
                    title: title.clone(),
                    since_ms,
                    pick: pick.clone(),
                    opened_ms: now_ms,
                    bound: false,
                };
                let label = out.label();
                self.out = Some(out);
                vec![
                    Act::Owner(label.clone()),
                    Act::Open {
                        label: label.clone(),
                        title,
                    },
                    Act::Tell {
                        at: label,
                        ended: false,
                        pick,
                    },
                ]
            }
            Input::PopIn { from, pick } => match &self.out {
                Some(out) if out.label() == from || from == MAIN => {
                    let pick = pick.or_else(|| out.pick.clone());
                    let label = out.label();
                    self.out = None;
                    back_home(Some(label), pick, true)
                }
                // A window of an earlier generation asking: it should not exist at all.
                _ if out_gen(&from).is_some() => vec![Act::Close(from)],
                _ => Vec::new(),
            },
            Input::Closed { gen } => match &self.out {
                Some(out) if out.gen == gen => {
                    let pick = out.pick.clone();
                    self.out = None;
                    back_home(None, pick, true)
                }
                _ => Vec::new(),
            },
            Input::Crashed { gen } => match &self.out {
                Some(out) if out.gen == gen => {
                    let (label, pick) = (out.label(), out.pick.clone());
                    self.out = None;
                    back_home(Some(label), pick, true)
                }
                _ => vec![Act::Close(out_label(gen))],
            },
            Input::Bound { label } => {
                if let Some(out) = self.out.as_mut().filter(|o| o.label() == label) {
                    out.bound = true;
                }
                Vec::new()
            }
            Input::Note { label, pick } => {
                if let Some(out) = self.out.as_mut().filter(|o| o.label() == label) {
                    out.pick = pick;
                }
                Vec::new()
            }
            Input::CallOver => match self.out.take() {
                Some(out) => {
                    let mut acts = back_home(Some(out.label()), None, false);
                    if let Some(Act::Tell { ended, .. }) =
                        acts.iter_mut().find(|a| matches!(a, Act::Tell { .. }))
                    {
                        *ended = true;
                    }
                    acts
                }
                None => Vec::new(),
            },
            Input::Tick { now_ms } => match &self.out {
                Some(out)
                    if !out.bound && now_ms.saturating_sub(out.opened_ms) >= BIND_DEADLINE_MS =>
                {
                    let gen = out.gen;
                    return self.step(Input::Crashed { gen });
                }
                _ => Vec::new(),
            },
        })
    }
}

/// The call back in the main window: the stage first, then the pop-out closed (when it is
/// not already gone), then every page told — and the main window raised when the user
/// brought the call back (not when the call simply ended).
fn back_home(close: Option<String>, pick: Option<String>, raise: bool) -> Vec<Act> {
    let mut acts = vec![Act::Owner(MAIN.to_string())];
    acts.extend(close.map(Act::Close));
    acts.push(Act::Tell {
        at: MAIN.to_string(),
        ended: false,
        pick,
    });
    if raise {
        acts.push(Act::RaiseMain);
    }
    acts
}

/// A window title from what the page shows for the call: control characters out, at most
/// [`TITLE_MAX`] characters. `generic` (notifications set to reveal nothing) names nobody:
/// a window title is read by task bars, window switchers and screen-share pickers.
pub(crate) fn window_title(name: Option<&str>, generic: bool) -> String {
    let name: String = name
        .unwrap_or("")
        .chars()
        .map(|c| if c.is_whitespace() { ' ' } else { c })
        .filter(|c| !c.is_control())
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let name: String = name.chars().take(TITLE_MAX).collect();
    if generic || name.is_empty() {
        "Call — Sona".to_string()
    } else {
        format!("{name} — Sona")
    }
}

/// A stage pick from a page, kept only when it looks like a tile key.
pub(crate) fn clean_pick(pick: Option<String>) -> Option<String> {
    pick.filter(|p| !p.is_empty() && p.len() <= PICK_MAX && !p.chars().any(char::is_control))
}

/// When the call's timer started, from a page: only a time in the last week and not in
/// the future (a minute's slack), else the pop-out counts from when it opened.
pub(crate) fn clean_since(since_ms: Option<f64>, now_ms: u64) -> Option<f64> {
    let now = now_ms as f64;
    since_ms.filter(|s| s.is_finite() && *s <= now + 60_000.0 && *s >= now - 7.0 * 86_400_000.0)
}

// ── Where the pop-out goes ────────────────────────────────────────────────────────────

/// A rectangle in physical pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct Rect {
    pub(crate) x: i32,
    pub(crate) y: i32,
    pub(crate) w: u32,
    pub(crate) h: u32,
}

impl Rect {
    fn overlap(&self, o: &Rect) -> (i64, i64) {
        let w = (i64::from(self.x) + i64::from(self.w)).min(i64::from(o.x) + i64::from(o.w))
            - i64::from(self.x).max(i64::from(o.x));
        let h = (i64::from(self.y) + i64::from(self.h)).min(i64::from(o.y) + i64::from(o.h))
            - i64::from(self.y).max(i64::from(o.y));
        (w.max(0), h.max(0))
    }
}

/// A monitor's work area (the screen less the panels and task bars), and its scale.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Screen {
    pub(crate) area: Rect,
    pub(crate) scale: f64,
}

/// Where the pop-out last was: its frame's top-left and its content's size, physical.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct Saved {
    pub(crate) rect: Rect,
    pub(crate) maximized: bool,
}

/// The size a first pop-out opens at, in logical pixels: a 16:10 window that shows a 16:9
/// share with room for the controls.
pub(crate) const DEFAULT_SIZE: (f64, f64) = (960.0, 600.0);
/// The smallest a pop-out can be made, logical.
pub(crate) const MIN_SIZE: (f64, f64) = (480.0, 270.0);
/// Room above a window's content for its title bar, logical: what has to be on a screen for
/// the window to be grabbed and moved.
const TITLE_BAND: f64 = 40.0;
/// How much of that band, logical, must be on one screen for a remembered place to count.
const GRAB_WIDTH: f64 = 120.0;

/// Gap between the main window and a first pop-out opened beside it, logical.
const BESIDE_GAP: f64 = 12.0;
/// The narrowest a first pop-out is made to fit beside the main window rather than over it,
/// logical: the narrowest it can be (at the default's 16:10).
const BESIDE_MIN_W: f64 = MIN_SIZE.0;

/// Where the pop-out opens: where it last was if that is still on a screen that exists
/// (made to fit it); else on the main window's screen (`anchor`, an index into `screens`),
/// beside the main window (`main`, its frame) when that screen has room for it there, so
/// the chat the pop-out just freed stays in view — otherwise centred on that screen at the
/// default size. `None` when nothing is known about the screens — the window manager
/// places it.
pub(crate) fn place(
    saved: Option<Saved>,
    screens: &[Screen],
    anchor: Option<usize>,
    main: Option<Rect>,
) -> Option<Saved> {
    if screens.is_empty() {
        return None;
    }
    if let Some(s) = saved {
        // The screen that holds most of the remembered title band.
        let best = screens
            .iter()
            .map(|scr| {
                let band = Rect {
                    x: s.rect.x,
                    y: s.rect.y,
                    w: s.rect.w,
                    h: (TITLE_BAND * scr.scale).round() as u32,
                };
                (band.overlap(&scr.area), scr)
            })
            .filter(|((w, h), scr)| *w as f64 >= GRAB_WIDTH * scr.scale && *h > 0)
            .max_by_key(|((w, h), _)| w * h);
        if let Some((_, scr)) = best {
            return Some(Saved {
                rect: fit(s.rect, scr),
                maximized: s.maximized,
            });
        }
    }
    let scr = screens[anchor.filter(|i| *i < screens.len()).unwrap_or(0)];
    if let Some(r) = main.and_then(|m| beside(m, &scr)) {
        return Some(Saved {
            rect: r,
            maximized: false,
        });
    }
    let w = (DEFAULT_SIZE.0 * scr.scale).round() as u32;
    let h = (DEFAULT_SIZE.1 * scr.scale).round() as u32;
    let rect = Rect {
        x: scr.area.x + (i64::from(scr.area.w) - i64::from(w)).max(0) as i32 / 2,
        y: scr.area.y + (i64::from(scr.area.h) - i64::from(h)).max(0) as i32 / 2,
        w,
        h,
    };
    Some(Saved {
        rect: fit(rect, &scr),
        maximized: false,
    })
}

/// A first pop-out beside the main window (`main`, its frame) on its screen: on the side
/// with more room, its top level with the main window's, at the default size or — down to
/// the narrowest a pop-out can be — as large as that side allows; `None` when neither side has that much room
/// (the main window maximised, or wide on a small screen), or the main window is not on
/// this screen. The whole window, title bar included, never overlaps the main one.
fn beside(main: Rect, scr: &Screen) -> Option<Rect> {
    let a = scr.area;
    let (ax0, ax1) = (i64::from(a.x), i64::from(a.x) + i64::from(a.w));
    let (mx0, mx1) = (i64::from(main.x), i64::from(main.x) + i64::from(main.w));
    // Mostly on this screen, or it is not this screen's room that matters.
    let (ow, oh) = main.overlap(&a);
    if ow * oh * 2 < i64::from(main.w) * i64::from(main.h) {
        return None;
    }
    let gap = (BESIDE_GAP * scr.scale).round() as i64;
    let band = (TITLE_BAND * scr.scale).round() as i64;
    let right = ax1 - mx1 - gap;
    let left = mx0 - ax0 - gap;
    let room_w = right.max(left);
    let room_h = i64::from(a.h) - band;
    // The largest default-shaped size up to the default that fits the room.
    let k = (room_w as f64 / (DEFAULT_SIZE.0 * scr.scale))
        .min(room_h as f64 / (DEFAULT_SIZE.1 * scr.scale))
        .min(1.0);
    if k * DEFAULT_SIZE.0 < BESIDE_MIN_W - 0.5 {
        return None;
    }
    let w = ((DEFAULT_SIZE.0 * scr.scale * k).floor() as i64).min(room_w);
    let h = ((DEFAULT_SIZE.1 * scr.scale * k).floor() as i64).min(room_h);
    let x = if right >= left {
        mx1 + gap
    } else {
        mx0 - gap - w
    };
    // Level with the main window's top, kept on the screen with its title bar.
    let y = i64::from(main.y).clamp(
        i64::from(a.y),
        (i64::from(a.y) + room_h - h).max(i64::from(a.y)),
    );
    let r = Rect {
        x: x as i32,
        y: y as i32,
        w: w as u32,
        h: h as u32,
    };
    Some(fit(r, scr))
}

/// The rectangle made to fit on the screen: no larger than its work area (less the title
/// band), no smaller than the minimum, and moved fully onto it.
fn fit(r: Rect, scr: &Screen) -> Rect {
    let band = (TITLE_BAND * scr.scale).round() as u32;
    let max_w = scr.area.w.max(1);
    let max_h = scr.area.h.saturating_sub(band).max(1);
    let min_w = ((MIN_SIZE.0 * scr.scale).round() as u32).min(max_w);
    let min_h = ((MIN_SIZE.1 * scr.scale).round() as u32).min(max_h);
    let w = r.w.clamp(min_w, max_w);
    let h = r.h.clamp(min_h, max_h);
    let x_hi = i64::from(scr.area.x) + i64::from(scr.area.w) - i64::from(w);
    let y_hi = i64::from(scr.area.y) + i64::from(scr.area.h) - i64::from(h) - i64::from(band);
    Rect {
        x: i64::from(r.x).clamp(i64::from(scr.area.x), x_hi.max(i64::from(scr.area.x))) as i32,
        y: i64::from(r.y).clamp(i64::from(scr.area.y), y_hi.max(i64::from(scr.area.y))) as i32,
        w,
        h,
    }
}
