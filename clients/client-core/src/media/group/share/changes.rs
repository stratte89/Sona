//! A log line the moment the share's state changes, beside the account the shell takes every
//! few seconds: the rung, a viewer moved to the preview or back, an opening and its outcome,
//! a viewer's copy dropped, the uplink judged short (the refusal) or starved. The account alone
//! was too coarse to time a state that lasts a second or two.
//!
//! Each line carries its own time — since the share began and the wall clock — because the
//! shell writes the lines it takes in a batch, and the line is the whole account after it,
//! so it reads alone. It only reads the Fan: nothing here steers.

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::media::fan::{Fan, FanDiag, ViewerDiag};

/// How often the state is looked at: fine enough to time a state change, cheap next to
/// the 10 ms step it runs in.
const LOOK_EVERY: Duration = Duration::from_millis(100);

/// What counts as the share's state (not its rates and lateness, which move all the time).
#[derive(Clone, PartialEq)]
struct State {
    rung: usize,
    starved: bool,
    uplink: &'static str,
    viewers: Vec<Viewer>,
}

#[derive(Clone, PartialEq)]
struct Viewer {
    id: u32,
    layer: &'static str,
    opening: bool,
    reopen: bool,
    moved: u32,
    dropped: u32,
}

impl State {
    fn of(d: &FanDiag) -> State {
        State {
            rung: d.rung,
            starved: d.starved,
            uplink: d.uplink,
            viewers: d.viewers.iter().map(Viewer::of).collect(),
        }
    }
}

impl Viewer {
    fn of(v: &ViewerDiag) -> Viewer {
        Viewer {
            id: v.id,
            layer: match (v.layer, v.reduced) {
                (crate::media::fan::Layer::Full, _) => "full",
                (crate::media::fan::Layer::Thumb, true) => "preview (moved)",
                (crate::media::fan::Layer::Thumb, false) => "thumbnail",
                (crate::media::fan::Layer::None, _) => "nothing",
            },
            opening: v.opening,
            reopen: v.reopen,
            moved: v.demoted,
            dropped: v.abandoned,
        }
    }
}

/// What changed from `was` to `now`, in words.
fn what_changed(was: &State, now: &State) -> Vec<String> {
    let mut out = Vec::new();
    if was.rung != now.rung {
        out.push(format!("rung r{} → r{}", was.rung, now.rung));
    }
    if was.starved != now.starved {
        out.push(
            if now.starved {
                "starved"
            } else {
                "no longer starved"
            }
            .into(),
        );
    }
    if was.uplink != now.uplink {
        let say = |s: &str| {
            if s.is_empty() {
                "fine".to_string()
            } else {
                s.to_string()
            }
        };
        out.push(format!("uplink {} → {}", say(was.uplink), say(now.uplink)));
    }
    for v in &now.viewers {
        let Some(w) = was.viewers.iter().find(|w| w.id == v.id) else {
            out.push(format!("viewer {} joined ({})", v.id, v.layer));
            continue;
        };
        if w.layer != v.layer {
            out.push(format!("viewer {}: {} → {}", v.id, w.layer, v.layer));
        }
        if w.opening != v.opening {
            let s = if v.opening { "opening" } else { "opening over" };
            out.push(format!("viewer {}: {s}", v.id));
        }
        if w.reopen != v.reopen {
            let s = if v.reopen {
                "waiting to open again"
            } else {
                "no longer waiting to open"
            };
            out.push(format!("viewer {}: {s}", v.id));
        }
        if v.moved > w.moved {
            out.push(format!("viewer {}: moved off the full stream", v.id));
        }
        if v.dropped > w.dropped {
            out.push(format!("viewer {}: its copy dropped", v.id));
        }
    }
    for w in &was.viewers {
        if !now.viewers.iter().any(|v| v.id == w.id) {
            out.push(format!("viewer {} gone", w.id));
        }
    }
    out
}

/// The last state seen, for the next look.
#[derive(Default)]
pub(super) struct Changes {
    last: Option<State>,
    looked: Option<Instant>,
}

impl Changes {
    /// The share is over: the next one starts from nothing.
    pub(super) fn reset(&mut self) {
        *self = Changes::default();
    }

    /// The line to log, when the state changed since the last look.
    pub(super) fn look(&mut self, fan: &Fan, opened: Instant, now: Instant) -> Option<String> {
        if self
            .looked
            .is_some_and(|at| now.saturating_duration_since(at) < LOOK_EVERY)
        {
            return None;
        }
        self.looked = Some(now);
        let diag = fan.diag(now);
        let state = State::of(&diag);
        let what = match &self.last {
            Some(was) if *was == state => return None,
            Some(was) => what_changed(was, &state).join(", "),
            None => "share opened".to_string(),
        };
        self.last = Some(state);
        Some(format!(
            "group share state at {} ms ({} UTC): {what} — {}",
            now.saturating_duration_since(opened).as_millis(),
            clock(SystemTime::now()),
            account(&diag),
        ))
    }
}

/// The account as of the change, in its own words: the once-a-second account line's tokens
/// (`fan r…`, `STARVED`, `counted […]`, "thrown away") are what the share's tests and the
/// rig's scripts count, and these lines must not add to their counts.
fn account(d: &FanDiag) -> String {
    let mut out = format!(
        "at r{} ({}k@{} w{}), fair {}, binding {}, uplink {}{}",
        d.rung,
        d.bitrate / 1000,
        d.fps,
        d.width,
        d.fair.map_or("-".into(), |r| format!("r{r}")),
        d.binding.map_or("-".into(), |b| b.to_string()),
        d.uplink_kbps
            .map_or("unmeasured".into(), |k| format!("{k}k/copy")),
        if d.uplink.is_empty() {
            String::new()
        } else {
            format!(" ({})", d.uplink)
        },
    );
    if d.starved {
        out += ", starved";
    }
    for v in &d.viewers {
        out += &format!(" | {v}");
    }
    out
}

/// `HH:MM:SS.mmm`, UTC.
fn clock(t: SystemTime) -> String {
    let d = t.duration_since(UNIX_EPOCH).unwrap_or_default();
    let s = d.as_secs() % 86_400;
    format!(
        "{:02}:{:02}:{:02}.{:03}",
        s / 3600,
        s / 60 % 60,
        s % 60,
        d.subsec_millis()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn viewer(id: u32, layer: &'static str) -> Viewer {
        Viewer {
            id,
            layer,
            opening: false,
            reopen: false,
            moved: 0,
            dropped: 0,
        }
    }

    #[test]
    fn a_change_is_said_in_words() {
        let was = State {
            rung: 2,
            starved: false,
            uplink: "",
            viewers: vec![viewer(1, "full"), viewer(2, "full")],
        };
        let mut now = was.clone();
        assert!(what_changed(&was, &now).is_empty());
        now.rung = 1;
        now.uplink = "trying the floor";
        now.viewers[1].layer = "preview (moved)";
        now.viewers[1].moved = 1;
        assert_eq!(
            what_changed(&was, &now),
            [
                "rung r2 → r1",
                "uplink fine → trying the floor",
                "viewer 2: full → preview (moved)",
                "viewer 2: moved off the full stream",
            ]
        );
    }

    /// What the share's gates and the rig count in the once-a-second account must not
    /// appear in these lines.
    #[test]
    fn the_line_does_not_read_as_an_account() {
        let mut fan = Fan::new(crate::media::fan::Rules::default());
        let now = Instant::now();
        fan.open(
            vec![(
                1,
                crate::media::uplink::Path::new(),
                crate::groupshare::api::Layer::Full,
            )],
            now,
        );
        let line = Changes::default()
            .look(&fan, now, now)
            .expect("the first look says the share opened");
        for token in ["fan r", "STARVED", "counted [", "thrown away"] {
            assert!(!line.contains(token), "{token:?} in {line}");
        }
        let was = State {
            rung: 1,
            starved: false,
            uplink: "",
            viewers: vec![viewer(1, "full")],
        };
        let mut now_state = was.clone();
        now_state.starved = true;
        now_state.viewers[0].dropped = 1;
        for change in what_changed(&was, &now_state) {
            for token in ["STARVED", "thrown away"] {
                assert!(!change.contains(token), "{token:?} in {change}");
            }
        }
    }

    #[test]
    fn the_clock_is_utc_time_of_day() {
        let t = UNIX_EPOCH + Duration::from_millis(86_400_000 + 3_723_045);
        assert_eq!(clock(t), "01:02:03.045");
    }
}
